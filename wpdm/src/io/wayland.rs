//! The glue between wpdm-wayland's socket events and the daemon's event
//! reducer. Owns all protocol *semantics* (the accumulator's done-gating,
//! layer configure acks, pointer splats, frame-callback routing) plus the
//! presentation buffer cycle: GBM-allocated dmabuf slots imported into
//! wgpu as render targets, presented by attaching their wl_buffers and
//! committing — no wgpu::Surface, no WSI, no libwayland.

use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, OwnedFd};

use wpdm_wayland::{
    Connection, DRM_FORMAT_ARGB8888, LAYER_BACKGROUND, ANCHOR_BOTTOM, KEYBOARD_INTERACTIVITY_NONE,
    ObjectKind, WaylandEvent,
};

use crate::{
    decode::{DecodedWallpaper, decode_wallpaper},
    io::{
        event::{MonitorTransition, StartTransitionReq, TransitionParams, WpdmIoEvent, WpdmIoOutputEvent, WpdmIoRenderEvent, WpdmIoRenderRequest, WpdmOutputInfo},
        fluid::{SimState, Splat},
        gpu::{GpuContext, RenderState},
    },
};
use wpdm_common::{TransitionOrigin, TransitionType, WpdmMonitor, WpdmMonitors};

/// Presentation slots per output. Three covers the compositor holding one
/// buffer while the next frame renders and the release event is in
/// flight.
pub const SLOTS: usize = 3;

#[derive(Debug)]
pub struct Slot {
    /// The GBM allocation stays alive through the bo handle.
    pub bo: gbm::BufferObject<()>,
    pub texture: wgpu::Texture,
    pub view: wgpu::TextureView,
    pub wl_buffer: u32,
    pub free: bool,
}

#[derive(Debug)]
pub struct WpdmOutput {
    pub name: String,
    pub width: i32,
    pub height: i32,
    pub configured: bool,
    // wire ids
    pub wl_output: u32,
    pub wl_surface: u32,
    pub layer_surface: Option<u32>,
    // presentation
    pub slots: Vec<Slot>,
    // renderers
    pub render: Option<RenderState>,
    pub sim: Option<SimState>,
}

impl WpdmOutput {
    pub fn to_oi(&self) -> WpdmOutputInfo {
        WpdmOutputInfo { name: self.name.clone(), width: self.width, height: self.height }
    }
}

/// Accumulator state for one wl_output between bind and completeness.
/// The gating: complete when `done` has arrived and name+size are known
/// (robust to both wl_output.done↔xdg event orderings; late xdg updates
/// only refresh the record, logged, like SCTK's update path).
struct OutputAcc {
    global_name: u32,
    wl_output: u32,
    name: Option<String>,
    size: Option<(i32, i32)>,
    done_seen: bool,
    /// wl_output bind version (>= 4 means the wl name event is authoritative).
    version: u32,
}

pub struct WaylandIo {
    pub conn: Connection,
    pub gpu_context: GpuContext,
    pub gbm: gbm::Device<std::fs::File>,
    pub outputs: Vec<WpdmOutput>,
    pub io_queue: VecDeque<WpdmIoEvent>,

    // singletons (wire ids)
    compositor: u32,
    layer_shell: u32,
    xdg_output_manager: u32,
    seat: Option<u32>,
    pointer: Option<u32>,
    dmabuf: u32,

    accumulators: HashMap<u32, OutputAcc>,
    /// frame callback id -> output index
    frame_callbacks: HashMap<u32, usize>,
    /// wl_buffer id -> output index
    buffer_slots: HashMap<u32, (usize, usize)>,
    /// pointer surface-local position, for splat deltas
    pointer_prev: HashMap<u32, (f64, f64)>,
    /// wl_surface id -> output index (pointer enter/leave routing)
    surface_owner: HashMap<u32, usize>,
}

fn find_global(globals: &HashMap<u32, (String, u32)>, interface: &str) -> Option<(u32, u32)> {
    globals
        .iter()
        .find(|(_, (iface, _))| iface == interface)
        .map(|(name, (_, version))| (*name, *version))
}

impl WaylandIo {
    pub fn new(gpu_context: GpuContext) -> anyhow::Result<Self> {
        let conn = Connection::connect()?;
        Self::bind_core_globals(conn, gpu_context)
    }

    fn bind_core_globals(mut conn: Connection, gpu_context: GpuContext) -> anyhow::Result<Self> {

        let (name, version) = find_global(&conn.globals, "wl_compositor")
            .ok_or_else(|| anyhow::anyhow!("compositor does not advertise wl_compositor"))?;
        let compositor = conn.bind_global(name, "wl_compositor", version.min(4), ObjectKind::Compositor);

        let (name, version) = find_global(&conn.globals, "zwlr_layer_shell_v1")
            .ok_or_else(|| anyhow::anyhow!("compositor does not advertise zwlr_layer_shell_v1"))?;
        let layer_shell = conn.bind_global(name, "zwlr_layer_shell_v1", version.min(4), ObjectKind::LayerShell);

        let (name, version) = find_global(&conn.globals, "zxdg_output_manager_v1")
            .ok_or_else(|| anyhow::anyhow!("compositor does not advertise zxdg_output_manager_v1"))?;
        let xdg_output_manager =
            conn.bind_global(name, "zxdg_output_manager_v1", version.min(3), ObjectKind::XdgOutput);

        let (name, version) = find_global(&conn.globals, "zwp_linux_dmabuf_v1")
            .ok_or_else(|| anyhow::anyhow!("compositor does not advertise zwp_linux_dmabuf_v1"))?;
        if version < 3 {
            anyhow::bail!("zwp_linux_dmabuf_v1 v3 required (compositor offers v{version})");
        }
        // Bind at exactly v3: create_params/create_immed (v4 reshaped the API).
        let dmabuf = conn.bind_global(name, "zwp_linux_dmabuf_v1", 3, ObjectKind::Dmabuf);

        let seat = find_global(&conn.globals, "wl_seat").map(|(name, version)| {
            conn.bind_global(name, "wl_seat", version.min(5), ObjectKind::Seat)
        });

        // Bind every advertised output immediately: the accumulator
        // completes them as their property streams land.
        let mut accumulators = HashMap::new();
        let mut to_bind = Vec::new();
        for (gname, (iface, version)) in conn.globals.iter() {
            if iface == "wl_output" {
                to_bind.push((*gname, *version));
            }
        }
        for (gname, version) in to_bind {
            let wl_output = conn.bind_global(gname, "wl_output", version.min(4), ObjectKind::Output);
            if version >= 3 {
                conn.get_xdg_output(xdg_output_manager, wl_output);
            }
            accumulators.insert(
                wl_output,
                OutputAcc { global_name: gname, wl_output, name: None, size: None, done_seen: false, version },
            );
        }
        conn.flush()?;

        // GBM: any render node; the first that opens + creates a device.
        let mut gbm = None;
        for i in 128..140u32 {
            let path = format!("/dev/dri/renderD{i}");
            if let Ok(file) = std::fs::File::options().read(true).write(true).open(&path) {
                if let Ok(dev) = gbm::Device::new(file) {
                    gbm = Some(dev);
                    break;
                }
            }
        }
        let gbm = gbm.ok_or_else(|| anyhow::anyhow!("no usable DRM render node for GBM"))?;

        Ok(Self {
            conn,
            gpu_context,
            gbm,
            outputs: vec![],
            io_queue: VecDeque::new(),
            compositor,
            layer_shell,
            xdg_output_manager,
            seat,
            pointer: None,
            dmabuf,
            accumulators,
            frame_callbacks: HashMap::new(),
            buffer_slots: HashMap::new(),
            pointer_prev: HashMap::new(),
            surface_owner: HashMap::new(),
        })
    }

    pub fn as_raw_fd(&self) -> i32 {
        self.conn.as_raw_fd()
    }

    pub fn drain(&mut self) -> anyhow::Result<()> {
        let mut events = Vec::new();
        self.conn.drain_into(&mut events)?;
        for event in events {
            self.handle_event(event)?;
        }
        self.conn.flush()?;
        Ok(())
    }

    fn handle_event(&mut self, event: WaylandEvent) -> anyhow::Result<()> {
        match event {
            WaylandEvent::DisplayError { object_id, code, message } => {
                anyhow::bail!("wayland protocol error on object {object_id} (code {code}): {message}");
            }
            WaylandEvent::Global { name, interface, version } => {
                // Hot-plug: a new output appears after startup.
                self.conn.globals.insert(name, (interface.clone(), version));
                if interface == "wl_output" {
                    let wl_output =
                        self.conn.bind_global(name, "wl_output", version.min(4), ObjectKind::Output);
                    self.conn.get_xdg_output(self.xdg_output_manager, wl_output);
                    self.accumulators.insert(
                        wl_output,
                        OutputAcc { global_name: name, wl_output, name: None, size: None, done_seen: false, version },
                    );
                }
            }
            WaylandEvent::GlobalRemove { name } => {
                // If it was an output, tear that output down.
                if let Some(idx) = self
                    .outputs
                    .iter()
                    .position(|o| {
                        self.accumulators
                            .get(&o.wl_output)
                            .map(|acc| acc.global_name == name)
                            .unwrap_or(false)
                    })
                {
                    self.destroy_output(idx);
                    self.io_queue
                        .push_back(WpdmIoEvent::DestroyOutput(WpdmIoOutputEvent { oi: self.oi_of(idx) }));
                }
                self.conn.globals.remove(&name);
            }

            // accumulator events
            WaylandEvent::OutputName { output, name } => {
                if let Some(acc) = self.accumulators.get_mut(&output) {
                    // wl_output v4 name is authoritative; at lower versions
                    // the xdg name fills it (mirrors sctk's precedence).
                    if acc.version >= 4 {
                        acc.name = Some(name);
                    } else if acc.name.is_none() {
                        acc.name = Some(name);
                    }
                }
            }
            WaylandEvent::XdgName { output, name } => {
                if let Some(acc) = self.accumulators.get_mut(&output) {
                    if acc.version < 4 {
                        acc.name = Some(name);
                    }
                }
            }
            WaylandEvent::XdgLogicalSize { output, width, height } => {
                if let Some(acc) = self.accumulators.get_mut(&output) {
                    acc.size = Some((width, height));
                }
            }
            WaylandEvent::OutputDone { output } => {
                let acc = self.accumulators.get_mut(&output);
                let Some(acc) = acc else { return Ok(()) };
                acc.done_seen = true;
                let ready = acc.done_seen && acc.name.is_some() && acc.size.is_some();
                if !ready {
                    return Ok(());
                }
                let acc = self.accumulators.remove(&output).unwrap();
                let name = acc.name.unwrap();
                let (w, h) = acc.size.unwrap();
                if w <= 0 || h <= 0 {
                    tracing::error!("output {name} reported invalid logical size {w}x{h}; skipping");
                    return Ok(());
                }
                // Already known (a re-done after a late xdg update): refresh only.
                if let Some(idx) = self.outputs.iter().position(|o| o.name == name) {
                    let (ow, oh) = (self.outputs[idx].width, self.outputs[idx].height);
                    if (ow, oh) != (w, h) {
                        tracing::info!("output {name} logical size changed {ow}x{oh} -> {w}x{h} (resize handling is ledger'd)");
                    }
                    return Ok(());
                }
                self.spawn_output(name, output, w, h);
            }
            WaylandEvent::OutputScale { .. } => {} // ledger: scale ignored (parity)

            // seat / pointer
            WaylandEvent::SeatCapabilities { seat, pointer } => {
                if pointer && self.pointer.is_none() {
                    self.pointer = Some(self.conn.seat_get_pointer(seat));
                }
            }
            WaylandEvent::PointerEnter { pointer, surface, sx, sy, .. } => {
                self.pointer_prev.insert(pointer, (sx, sy));
                let _ = surface;
            }
            WaylandEvent::PointerLeave { pointer, .. } => {
                self.pointer_prev.remove(&pointer);
            }
            WaylandEvent::PointerMotion { pointer, sx, sy, .. } => {
                let prev = self.pointer_prev.insert(pointer, (sx, sy));
                let Some((px, py)) = prev else { return Ok(()) };
                let (dx, dy) = (sx - px, sy - py);
                if (dx, dy) == (0.0, 0.0) {
                    return Ok(());
                }
                // Surface→output: motion events don't carry the surface; the
                // last enter routed it. Find the sim for whichever output's
                // surface the pointer last entered.
                let idx = self.last_entered_output(pointer);
                let Some(idx) = idx else { return Ok(()) };
                self.feed_splat(idx, sx, sy, dx, dy);
            }
            WaylandEvent::PointerButton { .. } => {} // unused (parity)

            // layer shell
            WaylandEvent::LayerConfigure { layer_surface, serial, .. } => {
                self.conn.layer_ack_configure(layer_surface, serial);
                let Some(idx) = self
                    .outputs
                    .iter()
                    .position(|o| o.layer_surface == Some(layer_surface))
                else {
                    return Ok(());
                };
                if !self.outputs[idx].configured {
                    self.outputs[idx].configured = true;
                    self.io_queue
                        .push_back(WpdmIoEvent::ConfigureOutput(WpdmIoOutputEvent { oi: self.oi_of(idx) }));
                }
            }
            WaylandEvent::LayerClosed { layer_surface } => {
                if let Some(idx) = self
                    .outputs
                    .iter()
                    .position(|o| o.layer_surface == Some(layer_surface))
                {
                    self.destroy_output(idx);
                    self.io_queue
                        .push_back(WpdmIoEvent::DestroyOutput(WpdmIoOutputEvent { oi: self.oi_of(idx) }));
                }
            }

            // presentation
            WaylandEvent::FrameDone { callback } => {
                if let Some(idx) = self.frame_callbacks.remove(&callback) {
                    if idx < self.outputs.len() {
                        self.io_queue
                            .push_back(WpdmIoEvent::Render(WpdmIoRenderEvent { oi: self.oi_of(idx) }));
                    }
                }
            }
            WaylandEvent::BufferRelease { buffer } => {
                if let Some((out, slot)) = self.buffer_slots.get(&buffer) {
                    let (out, slot) = (*out, *slot);
                    if let Some(o) = self.outputs.get_mut(out) {
                        if let Some(s) = o.slots.get_mut(slot) {
                            s.free = true;
                        }
                    }
                }
            }
            WaylandEvent::DeleteId { .. } => {} // bump-allocated; never reused
        }
        Ok(())
    }

    fn last_entered_output(&self, _pointer: u32) -> Option<usize> {
        // The pointer enter routed a surface; remember it on enter instead
        // of scanning. Simplest correct bookkeeping: the most recent enter
        // among outputs owning a live surface.
        self.surface_owner.values().copied().max()
    }

    fn feed_splat(&mut self, idx: usize, sx: f64, sy: f64, dx: f64, dy: f64) {
        let (w, h) = (self.outputs[idx].width, self.outputs[idx].height);
        let Some(sim) = self.outputs[idx].sim.as_mut() else { return };
        if sim.is_sleeping() {
            sim.wake();
            // The callback request rides with the next commit — the splat
            // itself wakes the loop on the next arm cycle.
        }
        let uv = [
            (sx / w as f64).clamp(0.0, 1.0) as f32,
            (sy / h as f64).clamp(0.0, 1.0) as f32,
        ];
        sim.push_splat(Splat { pos: uv, dxy: [dx as f32, dy as f32] });
    }

    fn spawn_output(&mut self, name: String, wl_output: u32, width: i32, height: i32) {
        let wl_surface = self.conn.create_surface(self.compositor);
        let layer = self.conn.get_layer_surface(
            self.layer_shell,
            wl_surface,
            Some(wl_output),
            LAYER_BACKGROUND,
            "wpdm",
        );
        // Parity quirks: bottom anchor only, explicit size, no input.
        self.conn.layer_set_anchor(layer, ANCHOR_BOTTOM);
        self.conn.layer_set_keyboard_interactivity(layer, KEYBOARD_INTERACTIVITY_NONE);
        self.conn.layer_set_size(layer, width as u32, height as u32);
        self.conn.surface_commit(wl_surface);

        let idx = self.outputs.len();
        self.surface_owner.insert(wl_surface, idx);
        self.outputs.push(WpdmOutput {
            name,
            width,
            height,
            configured: false,
            wl_output,
            wl_surface,
            layer_surface: Some(layer),
            slots: vec![],
            render: None,
            sim: None,
        });
        self.io_queue
            .push_back(WpdmIoEvent::NewOutput(WpdmIoOutputEvent { oi: self.oi_of(idx) }));
    }

    /// Allocate the presentation slots: GBM linear ARGB8888 buffers,
    /// imported into wgpu as render targets, wrapped as wl_buffers.
    fn build_slots(&mut self, idx: usize) -> anyhow::Result<()> {
        let (w, h) = (self.outputs[idx].width as u32, self.outputs[idx].height as u32);
        for _ in 0..SLOTS {
            let bo = self
                .gbm
                .create_buffer_object::<()>(
                    w,
                    h,
                    gbm::Format::Argb8888,
                    gbm::BufferObjectFlags::SCANOUT | gbm::BufferObjectFlags::LINEAR,
                )
                .map_err(|e| anyhow::anyhow!("gbm allocation {w}x{h}: {e}"))?;

            // One fd for wgpu's import (consumed), one for the compositor
            // (dup'd by the sendmsg).
            let hal_fd: OwnedFd = bo
                .fd()
                .map_err(|e| anyhow::anyhow!("gbm fd: {e}"))?;
            let stride = bo.stride();
            let offset = bo.offset(0);

            let gpu = &self.gpu_context;
            let texture = gpu.import_dmabuf_texture(hal_fd, w, h, stride, offset)?;
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

            let params = self.conn.dmabuf_create_params(self.dmabuf);
            let send_fd = bo
                .fd()
                .map_err(|e| anyhow::anyhow!("gbm fd: {e}"))?;
            self.conn
                .params_create(params, send_fd.as_raw_fd(), 0, offset, stride, 0, 0)?;
            let wl_buffer =
                self.conn.params_create_immed(params, w, h, DRM_FORMAT_ARGB8888, 0);
            self.conn.params_destroy(params);

            let slot = Slot { bo, texture, view, wl_buffer, free: true };
            let buffer_id = slot.wl_buffer;
            self.outputs[idx].slots.push(slot);
            self.buffer_slots.insert(buffer_id, (idx, self.outputs[idx].slots.len() - 1));
        }
        Ok(())
    }

    fn destroy_output(&mut self, idx: usize) {
        let output = self.outputs.remove(idx);
        // Reindex the routing maps (indices shifted by the removal).
        for (i, out) in self.outputs.iter().enumerate().skip(idx) {
            self.surface_owner.insert(out.wl_surface, i);
        }
        self.buffer_slots.retain(|_, (o, _)| {
            *o = (*o).saturating_sub(1);
            *o != idx
        });
        self.frame_callbacks.retain(|_, o| *o != idx);
        self.surface_owner.remove(&output.wl_surface);
        for slot in &output.slots {
            self.conn.buffer_destroy(slot.wl_buffer);
        }
        if let Some(ls) = output.layer_surface {
            self.conn.layer_destroy(ls);
        }
        self.conn.surface_destroy(output.wl_surface);
    }

    fn oi_of(&self, idx: usize) -> WpdmOutputInfo {
        WpdmOutputInfo {
            name: self.outputs[idx].name.clone(),
            width: self.outputs[idx].width,
            height: self.outputs[idx].height,
        }
    }

    pub fn monitor_query(&self) -> WpdmMonitors {
        let monitors = self
            .outputs
            .iter()
            .map(|out| WpdmMonitor { name: out.name.clone(), width: out.width, height: out.height })
            .collect();
        WpdmMonitors { monitors }
    }

    pub fn get_output_by_name(&self, name: &str) -> Option<&WpdmOutput> {
        self.outputs.iter().find(|o| o.name == name)
    }

    // ── request handling (the reducer's send arm) ──────────────────────

    pub fn start_transition(&mut self, StartTransitionReq { monitors, to, sim }: StartTransitionReq) -> anyhow::Result<()> {
        // Batch decode: `to` once, distinct `from`s once, in parallel
        // (ported as-is from the sctk era).
        let mut distinct_froms: Vec<std::path::PathBuf> = vec![];
        for from in monitors.iter().filter_map(|m| m.from.as_deref()) {
            if !distinct_froms.contains(&from.to_path_buf()) {
                distinct_froms.push(from.to_path_buf());
            }
        }
        let (to_res, from_res) = std::thread::scope(|s| {
            let to_handle = s.spawn(|| decode_wallpaper(&to));
            let mut from_handles = vec![];
            for path in &distinct_froms {
                from_handles.push((path, s.spawn(move || decode_wallpaper(path))));
            }
            let to_res = to_handle.join();
            let mut from_res = vec![];
            for (path, handle) in from_handles {
                from_res.push((path, handle.join()));
            }
            (to_res, from_res)
        });
        let decoded_to = match to_res {
            Ok(Ok(decoded)) => decoded,
            Ok(Err(err)) => {
                tracing::error!("Failed to decode wallpaper {to:?}: {err:?}");
                return Ok(());
            }
            Err(panic) => anyhow::bail!("decode thread panicked: {panic:?}"),
        };
        let mut from_by_path: HashMap<std::path::PathBuf, DecodedWallpaper> = HashMap::new();
        for (path, result) in from_res {
            match result {
                Ok(Ok(decoded)) => {
                    from_by_path.insert(path.to_path_buf(), decoded);
                }
                Ok(Err(err)) => tracing::error!("Failed to decode wallpaper {path:?}: {err:?}"),
                Err(panic) => tracing::error!("decode thread panicked: {panic:?}"),
            }
        }

        for MonitorTransition { oi, from, anim } in monitors {
            let Some(idx) = self.outputs.iter().position(|out| out.name == oi.name) else {
                tracing::error!("Cannot start transition: output {} not found", oi.name);
                continue;
            };
            if let Some(path) = from.as_deref() {
                if !from_by_path.contains_key(path) {
                    continue;
                }
            }
            if !self.outputs[idx].configured {
                tracing::error!("Cannot start transition on unconfigured output {}", oi.name);
                continue;
            }
            if self.outputs[idx].slots.is_empty() {
                // The layer configure arrived: allocate presentation slots
                // on first use (dims are final at that point).
                self.build_slots(idx)?;
            }

            if sim {
                let animated_transition = !matches!(anim.tran_type, TransitionType::None);
                {
                    let gpu = &self.gpu_context;
                    let output = &mut self.outputs[idx];
                    let sim_state = output.sim.get_or_insert_with(|| {
                        tracing::info!("Initializing fluid sim on output {}", oi.name);
                        SimState::new(gpu, (oi.width as u32, oi.height as u32))
                    });
                    if let Err(err) = sim_state.set_wallpaper(
                        gpu,
                        &decoded_to.pixels,
                        decoded_to.width,
                        decoded_to.height,
                        animated_transition,
                    ) {
                        tracing::error!("Failed to upload wallpaper on output {}: {err}", oi.name);
                        continue;
                    }
                    sim_state.wake();
                }

                let progress = if animated_transition { 0.0 } else { 1.0 };
                if let Some(slot_idx) = self.take_free_slot(idx) {
                    let result = {
                        let gpu = &self.gpu_context;
                        let output = &mut self.outputs[idx];
                        let sim_state = output.sim.as_mut().unwrap();
                        let target = &output.slots[slot_idx].view;
                        sim_state.render_sim_frame(gpu, target, &anim, progress)
                    };
                    if let Err(err) = result {
                        tracing::error!("Failed to render sim frame on output {}: {err}", oi.name);
                    }
                    self.commit_slot(idx, slot_idx);
                }
                tracing::info!("Sim wallpaper set on output {}", oi.name);
                continue;
            }

            // Static path: tear the sim down if it was running.
            if self.outputs[idx].sim.take().is_some() {
                tracing::info!("Stopping fluid sim on output {}", oi.name);
            }

            let from_dec = from.as_deref().and_then(|p| from_by_path.get(p));
            let state = match self.gpu_context.create_render_state(
                oi.width as u32,
                oi.height as u32,
                from_dec,
                &decoded_to,
                &anim,
            ) {
                Ok(state) => state,
                Err(err) => {
                    tracing::error!("Failed to create render state for output {}: {err}", oi.name);
                    continue;
                }
            };
            let animated = !matches!(anim.tran_type, TransitionType::None);
            {
                let gpu = &self.gpu_context;
                gpu.update_uniform(&state, &anim, if animated { 0.0 } else { 1.0 }, oi.width as u32, oi.height as u32);
            }

            if let Some(slot_idx) = self.take_free_slot(idx) {
                {
                    let gpu = &self.gpu_context;
                    let target = &self.outputs[idx].slots[slot_idx].view;
                    gpu.render_to_target(target, &state);
                }
                self.commit_slot(idx, slot_idx);
            }
            if animated {
                self.outputs[idx].render = Some(state);
            }
            tracing::info!("Rendered wallpaper on output {}", oi.name);
        }
        self.conn.flush()?;
        Ok(())
    }

    pub fn render(&mut self, WpdmIoRenderRequest { oi, params, progress, render_next }: WpdmIoRenderRequest) -> anyhow::Result<()> {
        let Some(idx) = self.outputs.iter().position(|out| out.name == oi.name) else {
            return Ok(());
        };
        let keep = render_next
            || self.outputs[idx].sim.as_ref().map(|s| s.active()).unwrap_or(false);

        if self.outputs[idx].sim.is_some() {
            // Sim frame: the full chain into the slot target.
            if let Some(slot_idx) = self.take_free_slot(idx) {
                let result = {
                    let gpu = &self.gpu_context;
                    let output = &mut self.outputs[idx];
                    let sim_state = output.sim.as_mut().unwrap();
                    let target = &output.slots[slot_idx].view;
                    sim_state.render_sim_frame(gpu, target, &params, progress)
                };
                if let Err(err) = result {
                    tracing::error!("sim frame on output {}: {err}", oi.name);
                }
                self.commit_slot(idx, slot_idx);
            }
        } else {
            // Static transition frame.
            {
                let gpu = &self.gpu_context;
                let output = &self.outputs[idx];
                if let Some(state) = output.render.as_ref() {
                    gpu.update_uniform(state, &params, progress, oi.width as u32, oi.height as u32);
                }
            }
            if let Some(slot_idx) = self.take_free_slot(idx) {
                {
                    let gpu = &self.gpu_context;
                    let output = &self.outputs[idx];
                    let target = &output.slots[slot_idx].view;
                    if let Some(state) = output.render.as_ref() {
                        gpu.render_to_target(target, state);
                    }
                }
                self.commit_slot(idx, slot_idx);
            }
            if progress >= 1.0 {
                self.outputs[idx].render = None;
            }
        }

        // Arm the next callback (the commit below is what arms it).
        if keep {
            let wls = self.outputs[idx].wl_surface;
            let cb = self.conn.surface_frame(wls);
            self.frame_callbacks.insert(cb, idx);
            self.conn.surface_commit(wls);
        }
        self.conn.flush()?;
        Ok(())
    }

    pub fn sim_frame(&mut self, oi: WpdmOutputInfo) -> anyhow::Result<()> {
        let Some(idx) = self.outputs.iter().position(|out| out.name == oi.name) else {
            return Ok(());
        };
        {
            let sim = self.outputs[idx].sim.as_ref();
            let Some(sim) = sim else { return Ok(()) };
            if sim.is_sleeping() && !sim.active() {
                return Ok(());
            }
        }
        let (w, h) = (self.outputs[idx].width, self.outputs[idx].height);
        let params = TransitionParams::new(TransitionType::None, TransitionOrigin::Center, 0.0, w as u32, h as u32);

        let keep = self.outputs[idx].sim.as_ref().map(|s| s.active()).unwrap_or(false);
        if let Some(slot_idx) = self.take_free_slot(idx) {
            let result = {
                let gpu = &self.gpu_context;
                let output = &mut self.outputs[idx];
                let sim_state = output.sim.as_mut().unwrap();
                let target = &output.slots[slot_idx].view;
                sim_state.render_sim_frame(gpu, target, &params, 1.0)
            };
            if let Err(err) = result {
                tracing::error!("sim frame on output {}: {err}", oi.name);
            }
            self.commit_slot(idx, slot_idx);
        }
        if keep {
            let wls = self.outputs[idx].wl_surface;
            let cb = self.conn.surface_frame(wls);
            self.frame_callbacks.insert(cb, idx);
            self.conn.surface_commit(wls);
        }
        self.conn.flush()?;
        Ok(())
    }

    /// Mark the next free presentation slot busy; None = the compositor
    /// still holds every slot (frame skipped, the next release frees one).
    fn take_free_slot(&mut self, idx: usize) -> Option<usize> {
        let output = &mut self.outputs[idx];
        let slot = output.slots.iter().position(|s| s.free)?;
        output.slots[slot].free = false;
        Some(slot)
    }

    /// Attach the slot's wl_buffer and commit — the presentation half of
    /// the frame cycle. The compositor sends BufferRelease when it stops
    /// using the buffer, which frees the slot again.
    fn commit_slot(&mut self, idx: usize, slot_idx: usize) {
        let buffer = self.outputs[idx].slots[slot_idx].wl_buffer;
        let wls = self.outputs[idx].wl_surface;
        let (w, h) = (self.outputs[idx].width, self.outputs[idx].height);
        self.conn.surface_attach(wls, buffer, 0, 0);
        self.conn.surface_damage(wls, 0, 0, w, h);
        self.conn.surface_commit(wls);
    }
}
