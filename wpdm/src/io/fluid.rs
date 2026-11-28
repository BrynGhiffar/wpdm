//! Per-output fluid simulation state — a port of the sim core of
//! Paveldogreat's WebGL-Fluid-Simulation (MIT, © Pavel Dobryakov) to wgpu,
//! driving an offset-distortion field (design B) instead of dye colors:
//! the final composite resamples the wallpaper through the offset field, so
//! the field heals to the pristine wallpaper as it dissipates.

use std::{collections::VecDeque, num::NonZero, time::{Duration, Instant}};

use wgpu::{Surface, SurfaceConfiguration};

use crate::{io::event::TransitionParams, io::gpu::GpuContext};
use wpdm_common::TransitionType;

#[allow(dead_code)]
pub const SIMU_SIZE: u64 = 80;

// Compile-time self-check: the Rust layout of SimU must match what the
// WGSL module computes for its uniform block (validate offline via
// wgslcheck — the pair has diverged once per language-alignment rule).
const _: () = assert!(std::mem::size_of::<SimU>() == SIMU_SIZE as usize);
const UNIFORM_SLICE: u64 = 256;
const UNIFORM_SLICES: u64 = 64;

// Reference config ports; OFFSET_FORCE is the design-B addition.
const VELOCITY_DISSIPATION: f32 = 0.2;
const OFFSET_DISSIPATION: f32 = 1.0;
const PRESSURE_BIAS: f32 = 0.8;
const PRESSURE_ITERATIONS: u32 = 20;
const CURL_STRENGTH: f32 = 30.0;
const SPLAT_FORCE: f32 = 15.0;
const SPLAT_RADIUS: f32 = 0.0025; // config.SPLAT_RADIUS (0.25) / 100
const OFFSET_FORCE: f32 = 1.0;
const PENDING_CAP: usize = 96;
const SIM_DIVISOR: u32 = 8;
const OFFSET_DIVISOR: u32 = 4;

pub const SETTLE_TIME: Duration = Duration::from_secs(15);

#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct SimU {
    // Order must mirror fluid.wgsl byte-for-byte: vec2s first (they carry
    // alignment 8 in WGSL but 4 in Rust), then scalars — zero implicit
    // padding in either language, 80 B total.
    pub texel: [f32; 2],
    pub resolution: [f32; 2],
    pub splat_pos: [f32; 2],
    pub splat_duv: [f32; 2],
    pub origin: [f32; 2],
    pub dt: f32,
    pub dissipation: f32,
    pub curl: f32,
    pub pressure: f32,
    pub splat_aspect: f32,
    pub splat_radius: f32,
    pub progress: f32,
    pub angle: f32,
    pub effect: u32,
    pub has_from: u32,
}

#[derive(Debug)]
struct Ping {
    a: wgpu::TextureView,
    b: wgpu::TextureView,
}

impl Ping {
    fn front(&self) -> &wgpu::TextureView { &self.a }
    fn back(&self) -> &wgpu::TextureView { &self.b }
    fn flip(&mut self) { std::mem::swap(&mut self.a, &mut self.b) }
}

/// A cursor-driven splat: position + pointer delta in uv space.
#[derive(Debug, Clone, Copy)]
pub struct Splat {
    pub pos: [f32; 2],
    pub dxy: [f32; 2],
}

#[derive(Debug)]
pub struct SimState {
    screen: [f32; 2],
    sim: (u32, u32),
    uniforms: wgpu::Buffer,
    vel: Ping,
    pressure: Ping,
    curl: wgpu::TextureView,
    divergence: wgpu::TextureView,
    off: Ping,
    /// The composited (current/new) wallpaper — the `to` side of the sim
    /// composite.
    wallpaper: wgpu::TextureView,
    /// The previous wallpaper, parked here for the duration of a
    /// transition (tier A): both sides sample through the shared offset
    /// field. Dropped when the transition settles.
    from: Option<wgpu::TextureView>,
    last_frame: Option<Instant>,
    settle_at: Instant,
    sleeping: bool,
    pending: VecDeque<Splat>,
}

#[allow(clippy::too_many_arguments)]
fn run_pass(
    gpu: &GpuContext,
    encoder: &mut wgpu::CommandEncoder,
    uniforms: &wgpu::Buffer,
    cursor: &mut u32,
    pipeline: &wgpu::RenderPipeline,
    target: &wgpu::TextureView,
    ins: [&wgpu::TextureView; 3],
    u: SimU,
) {
    let slice = *cursor;
    *cursor += 1;
    let uniform_offset = slice as u64 * UNIFORM_SLICE;
    gpu.queue.write_buffer(uniforms, uniform_offset, bytemuck::bytes_of(&u));

    // The bind group is rebuilt per pass (the ping-pong sources alternate);
    // wgpu keeps them alive until the in-flight submit completes.
    let bind = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("sim_pass_bind"),
        layout: &gpu.sim_bind_group_layout,
        entries: &[
            // Explicit slice size: the whole-buffer binding would leave no
            // room for dynamic offsets (offset + size must fit the buffer).
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: uniforms,
                    offset: 0,
                    size: Some(NonZero::new(SIMU_SIZE).unwrap()),
                }),
            },
            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&gpu.sampler) },
            wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(ins[0]) },
            wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(ins[1]) },
            wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(ins[2]) },
        ],
    });

    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("sim_pass_render"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: target,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                store: wgpu::StoreOp::Store,
            },
            depth_slice: None,
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, &bind, &[uniform_offset as u32]);
    pass.draw(0..3, 0..1);
}

fn clear_view(encoder: &mut wgpu::CommandEncoder, view: &wgpu::TextureView) {
    // Fullscreen clear with no draws: the pass load op does the work.
    let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("sim_field_clear"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                store: wgpu::StoreOp::Store,
            },
            depth_slice: None,
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
}

fn field_view(
    gpu: &GpuContext,
    width: u32,
    height: u32,
    label: &str,
    format: wgpu::TextureFormat,
) -> wgpu::TextureView {
    let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    texture.create_view(&wgpu::TextureViewDescriptor::default())
}

/// Queue a splat invocation.
#[allow(clippy::too_many_arguments)]
fn splat_pass(
    gpu: &GpuContext,
    encoder: &mut wgpu::CommandEncoder,
    uniforms: &wgpu::Buffer,
    cursor: &mut u32,
    pipeline: &wgpu::RenderPipeline,
    field: &mut Ping,
    splat: &Splat,
    strength: f32,
    radius: f32,
    screen: [f32; 2],
) {
    let texel = field.size();
    let u = SimU {
        texel: [1.0 / texel.0 as f32, 1.0 / texel.1 as f32],
        resolution: screen,
        dt: 0.0,
        dissipation: 0.0,
        curl: 0.0,
        pressure: 0.0,
        splat_pos: splat.pos,
        splat_duv: [splat.dxy[0] * strength, splat.dxy[1] * strength],
        splat_aspect: screen[0] / screen[1],
        splat_radius: radius,
        progress: 1.0,
        effect: 0,
        has_from: 0,
        origin: [0.0, 0.0],
        angle: 0.0,
    };
    run_pass(gpu, encoder, uniforms, cursor, pipeline, field.back(), [field.front(), &gpu.dummy_view, &gpu.dummy_view], u);
    field.flip();
}

impl Ping {
    pub fn size(&self) -> (u32, u32) {
        (self.a.texture().width(), self.a.texture().height())
    }
}

impl SimState {
    pub fn new(gpu: &GpuContext, screen: (u32, u32)) -> Self {
        let sim = ((screen.0 / SIM_DIVISOR).max(32), (screen.1 / SIM_DIVISOR).max(32));
        let off_dim = ((screen.0 / OFFSET_DIVISOR).max(64), (screen.1 / OFFSET_DIVISOR).max(64));
        let uniforms = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("sim_uniforms"),
            size: UNIFORM_SLICE * UNIFORM_SLICES,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        // Sub-rgba formats: velocity/offsets live in xy (rg), pressure/
        // curl/divergence in x (r) — half and a quarter the rgba16f size.
        Self {
            screen: [screen.0 as f32, screen.1 as f32],
            sim,
            uniforms,
            vel: Ping { a: field_view(gpu, sim.0, sim.1, "sim_vel_a", wgpu::TextureFormat::Rg16Float), b: field_view(gpu, sim.0, sim.1, "sim_vel_b", wgpu::TextureFormat::Rg16Float) },
            pressure: Ping { a: field_view(gpu, sim.0, sim.1, "sim_pressure_a", wgpu::TextureFormat::R16Float), b: field_view(gpu, sim.0, sim.1, "sim_pressure_b", wgpu::TextureFormat::R16Float) },
            curl: field_view(gpu, sim.0, sim.1, "sim_curl", wgpu::TextureFormat::R16Float),
            divergence: field_view(gpu, sim.0, sim.1, "sim_divergence", wgpu::TextureFormat::R16Float),
            off: Ping { a: field_view(gpu, off_dim.0, off_dim.1, "sim_offset_a", wgpu::TextureFormat::Rg16Float), b: field_view(gpu, off_dim.0, off_dim.1, "sim_offset_b", wgpu::TextureFormat::Rg16Float) },
            wallpaper: gpu.dummy_view.clone(),
            from: None,
            last_frame: None,
            settle_at: Instant::now() + SETTLE_TIME,
            sleeping: true,
            pending: VecDeque::new(),
        }
    }

    /// Decode-and-upload replacement of the composited wallpaper texture.
    /// The *previous* view moves into `from` (tier A: during a transition,
    /// both wallpapers sample through the shared offset field, and `from`
    /// is exactly what was on screen).
    pub fn set_wallpaper(&mut self, gpu: &GpuContext, pixels: &[u8], width: u32, height: u32, promote_previous: bool) -> anyhow::Result<()> {
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("sim_wallpaper"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        );
        let previous = std::mem::replace(
            &mut self.wallpaper,
            texture.create_view(&wgpu::TextureViewDescriptor::default()),
        );
        self.from = if promote_previous { Some(previous) } else { None };
        Ok(())
    }

    pub fn is_sleeping(&self) -> bool { self.sleeping }

    pub fn active(&self) -> bool { Instant::now() < self.settle_at }

    pub fn wake(&mut self) {
        self.sleeping = false;
        self.settle_at = Instant::now() + SETTLE_TIME;
    }

    pub fn push_splat(&mut self, splat: Splat) {
        if self.pending.len() >= PENDING_CAP {
            self.pending.pop_front();
        }
        self.pending.push_back(splat);
        self.settle_at = Instant::now() + SETTLE_TIME;
    }

    fn reset_settle(&mut self) {
        self.settle_at = Instant::now() + SETTLE_TIME;
    }

    fn composite_from_view(&self) -> wgpu::TextureView {
        self.from
            .as_ref()
            .unwrap_or(&self.wallpaper)
            .clone()
    }    /// Run one sim frame: splats, the pass chain, composite into the
    /// swapchain. The composite carries the transition state — pure-sim
    /// frames pass `progress: 1.0` so the wallpaper shows through the
    /// offset field alone. Returns whether the frame loop should keep
    /// running. The caller must have requested the frame callback before
    /// calling this when it wants the loop armed (the present arms it).
    pub fn render_sim_frame(
        &mut self,
        gpu: &GpuContext,
        surf: &Surface,
        config: &SurfaceConfiguration,
        params: &TransitionParams,
        progress: f32,
    ) -> anyhow::Result<bool> {
        let now = Instant::now();
        let dt = self
            .last_frame
            .map_or(1.0 / 60.0, |last| (now - last).as_secs_f32())
            .min(1.0 / 60.0);
        self.last_frame = Some(now);

        // A transitioning frame keeps the sim notionally awake: settle
        // must never fire mid-transition.
        let transitioning = (0.0..1.0).contains(&progress) 
            && !matches!(params.tran_type, TransitionType::None);
        if transitioning {
            self.reset_settle();
        }

        let settled = !transitioning && now >= self.settle_at;

        // Throttle instrumentation: split the frame cost into the
        // *acquire wait* (compositor-side buffer release, Fifo latency-1
        // coupling) and the *chain* (encoder + GPU work). Whichever log
        // fires names the throttle.
        let acquire_start = Instant::now();
        let frame = match surf.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) => frame,
            wgpu::CurrentSurfaceTexture::Suboptimal(frame) => {
                tracing::warn!("sim surface suboptimal, consider reconfiguring");
                frame
            }
            wgpu::CurrentSurfaceTexture::Outdated => {
                surf.configure(&gpu.device, config);
                tracing::warn!("sim surface outdated, reconfigured; skipping frame");
                return Ok(true);
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(true);
            }
            other => anyhow::bail!("sim acquire failed: {other:?}"),
        };
        let acquire = acquire_start.elapsed();
        if acquire > std::time::Duration::from_millis(2) {
            tracing::info!("sim acquire wait: {:?} (compositor buffer-release coupling)", acquire);
        }
        let chain_start = Instant::now();
        let target = frame.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("sim_encoder"),
        });

        if settled {
            // Settled: near-zero offsets are not exactly zero, so clear every
            // field and present the pristine composite, then stop the loop.
            // A pointer splat wakes the sim again.
            let views: [&wgpu::TextureView; 8] = [
                &self.vel.a, &self.vel.b,
                &self.pressure.a, &self.pressure.b,
                &self.curl, &self.divergence,
                &self.off.a, &self.off.b,
            ];
            for view in views {
                clear_view(&mut encoder, view);
            }
            self.from = None;
            let u = self.composite_uniform(0.0, params, 1.0);
            let from_view = self.composite_from_view();
            run_pass(gpu, &mut encoder, &self.uniforms, &mut 0, &gpu.sim_pipelines.composite, &target, [self.off.front(), &from_view, &self.wallpaper], u);
            gpu.queue.submit(Some(encoder.finish()));
            gpu.queue.present(frame);
            gpu.maintain();
            self.sleeping = true;
            return Ok(false);
        }

        let mut cursor: u32 = 0;

        // Coalesce all pending splats into ONE impulse: gaussian splat
        // superposition is linear in the deltas and pointer events within
        // a frame are spatially adjacent, so a summed-delta splat at the
        // cursor's end position is visually equivalent — and caps the
        // splat cost at two passes per frame regardless of pointer rate.
        // Pre-fix this ran up to 24 extra passes/frame and only drained
        // 12 of the queued splats, leaving the rest seconds behind the
        // cursor.
        let (mut merged_dxy, mut merged_pos, mut has) = ([0.0f32; 2], None, false);
        while let Some(splat) = self.pending.pop_front() {
            merged_dxy[0] += splat.dxy[0];
            merged_dxy[1] += splat.dxy[1];
            merged_pos = Some(splat.pos);
            has = true;
        }
        if has {
            let merged = Splat { pos: merged_pos.unwrap(), dxy: merged_dxy };
            splat_pass(gpu, &mut encoder, &self.uniforms, &mut cursor, &gpu.sim_pipelines.splat, &mut self.vel, &merged, SPLAT_FORCE, SPLAT_RADIUS, self.screen);
            splat_pass(gpu, &mut encoder, &self.uniforms, &mut cursor, &gpu.sim_pipelines.splat, &mut self.off, &merged, OFFSET_FORCE, SPLAT_RADIUS, self.screen);
        }

        let u = self.composite_uniform(dt, params, progress);
        run_pass(gpu, &mut encoder, &self.uniforms, &mut cursor, &gpu.sim_pipelines.curl, &self.curl, [self.vel.front(), &gpu.dummy_view, &gpu.dummy_view], u);
        run_pass(gpu, &mut encoder, &self.uniforms, &mut cursor, &gpu.sim_pipelines.vorticity, self.vel.back(), [self.vel.front(), &self.curl, &gpu.dummy_view], u);
        self.vel.flip();
        run_pass(gpu, &mut encoder, &self.uniforms, &mut cursor, &gpu.sim_pipelines.divergence, &self.divergence, [self.vel.front(), &gpu.dummy_view, &gpu.dummy_view], u);
        run_pass(gpu, &mut encoder, &self.uniforms, &mut cursor, &gpu.sim_pipelines.bias, self.pressure.back(), [self.pressure.front(), &gpu.dummy_view, &gpu.dummy_view], u);
        self.pressure.flip();
        for _ in 0..PRESSURE_ITERATIONS {
            run_pass(gpu, &mut encoder, &self.uniforms, &mut cursor, &gpu.sim_pipelines.jacobi, self.pressure.back(), [self.pressure.front(), &self.divergence, &gpu.dummy_view], u);
            self.pressure.flip();
        }
        run_pass(gpu, &mut encoder, &self.uniforms, &mut cursor, &gpu.sim_pipelines.gradient, self.vel.back(), [self.vel.front(), self.pressure.front(), &gpu.dummy_view], u);
        self.vel.flip();
        let u_vel = SimU { dissipation: VELOCITY_DISSIPATION, ..u };
        run_pass(gpu, &mut encoder, &self.uniforms, &mut cursor, &gpu.sim_pipelines.advect, self.vel.back(), [self.vel.front(), self.vel.front(), &gpu.dummy_view], u_vel);
        self.vel.flip();
        let u_off = SimU { dissipation: OFFSET_DISSIPATION, ..u };
        run_pass(gpu, &mut encoder, &self.uniforms, &mut cursor, &gpu.sim_pipelines.advect, self.off.back(), [self.vel.front(), self.off.front(), &gpu.dummy_view], u_off);
        self.off.flip();

        let from_view = self.composite_from_view();
        run_pass(gpu, &mut encoder, &self.uniforms, &mut cursor, &gpu.sim_pipelines.composite, &target, [self.off.front(), &from_view, &self.wallpaper], u);

        gpu.queue.submit(Some(encoder.finish()));
        gpu.queue.present(frame);
        gpu.maintain();
        let chain = chain_start.elapsed();
        if chain > std::time::Duration::from_millis(4) {
            tracing::info!("sim chain slow: {:?} (passes: splats + ~28-step field chain + composite)", chain);
        }
        Ok(true)
    }

    fn composite_uniform(&self, dt: f32, params: &TransitionParams, progress: f32) -> SimU {
        SimU {
            texel: [1.0 / self.sim.0 as f32, 1.0 / self.sim.1 as f32],
            resolution: self.screen,
            dt,
            dissipation: 0.0,
            curl: CURL_STRENGTH,
            pressure: PRESSURE_BIAS,
            splat_pos: [0.0, 0.0],
            splat_duv: [0.0, 0.0],
            splat_aspect: self.screen[0] / self.screen[1],
            splat_radius: SPLAT_RADIUS,
            progress,
            effect: SimState::effect_id(params.tran_type),
            has_from: u32::from(self.from.is_some()),
            origin: params.origin,
            angle: params.angle,
        }
    }

    fn effect_id(tran_type: TransitionType) -> u32 {
        match tran_type {
            TransitionType::None => 0,
            TransitionType::Circle => 1,
            TransitionType::Wipe => 2,
        }
    }
}
