//! WPDM's own Wayland client: a socket-shaped interface to the compositor.
//!
//! Design: the connection is a plain byte-stream client over the Wayland
//! unix socket, integrated with the caller's poll loop (`as_raw_fd` +
//! `drain`/`flush`). Requests are fire-and-forget (encode + buffer);
//! events arrive as decoded, typed values. No threads, no locks, no
//! proxies: object identity is a `u32` map the caller routes on.
//!
//! Wire format: <https://wayland.freedesktop.org/docs/html/ch05.html>
//! — 8-byte header (object id, size<<16|opcode), 4-byte aligned args,
//! little endian, 24.8 fixed-point for wl_pointer coordinates. The
//! subset WPDM carries passes zero file descriptors server→client;
//! fd-passing (SCM_RIGHTS) exists only on the request side for the
//! linux-dmabuf params.

use std::collections::HashMap;
use std::io::Write;
use std::mem::size_of;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;

/// Object identity: what the connection knows an id to be, for routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectKind {
    Display,
    Registry,
    Callback,
    Compositor,
    Surface,
    Output,
    XdgOutput,
    Seat,
    Pointer,
    LayerShell,
    LayerSurface,
    Dmabuf,
    DmabufParams,
    DmabufFeedback,
    Buffer,
}

/// A decoded, routed compositor event. Object ids refer to ids this
/// connection allocated (or globals it bound).
#[derive(Debug)]
pub enum WaylandEvent {
    Global { name: u32, interface: String, version: u32 },
    GlobalRemove { name: u32 },
    /// wl_output property stream (v4 name event; scale tracked for parity).
    OutputName { output: u32, name: String },
    OutputScale { output: u32, factor: i32 },
    /// wl_output.done — the accumulator gate.
    OutputDone { output: u32 },
    /// zxdg_output_v1 logical size (authoritative for layer sizing).
    XdgLogicalSize { output: u32, width: i32, height: i32 },
    XdgName { output: u32, name: String },
    SeatCapabilities { seat: u32, pointer: bool },
    PointerEnter { pointer: u32, serial: u32, surface: u32, sx: f64, sy: f64 },
    PointerLeave { pointer: u32, serial: u32, surface: u32 },
    PointerMotion { pointer: u32, time: u32, sx: f64, sy: f64 },
    PointerButton { pointer: u32, serial: u32, time: u32, button: u32 },
    LayerConfigure { layer_surface: u32, serial: u32, width: u32, height: u32 },
    LayerClosed { layer_surface: u32 },
    FrameDone { callback: u32 },
    BufferRelease { buffer: u32 },
    /// zwp_linux_dmabuf_feedback_v1 — the compositor's advertised
    /// import table. The table fd arrives via SCM_RIGHTS.
    FeedbackFormatTable { feedback: u32, fd: i32, size: u32 },
    FeedbackTrancheFormats { feedback: u32, indices: Vec<u16> },
    FeedbackDone { feedback: u32 },
    /// Server confirms an id may be reused (we bump-allocate; ignored).
    DeleteId { id: u32 },
    /// wl_display.error — the connection is dead; the caller must exit.
    DisplayError { object_id: u32, code: u32, message: String },
}

// Anchor/layer/interactivity enums as raw protocol values.
pub const ANCHOR_TOP: u32 = 1;
pub const ANCHOR_BOTTOM: u32 = 2;
pub const ANCHOR_LEFT: u32 = 4;
pub const ANCHOR_RIGHT: u32 = 8;
pub const LAYER_BACKGROUND: u32 = 0;
pub const KEYBOARD_INTERACTIVITY_NONE: u32 = 0;
/// DRM_FORMAT_ARGB8888 (BGRA in memory) — matches wgpu Bgra8Unorm.
pub const DRM_FORMAT_ARGB8888: u32 = 0x34325241;

pub struct Connection {
    socket: UnixStream,
    read_buf: Vec<u8>,
    write_buf: Vec<u8>,
    next_id: u32,
    /// id -> kind routing table.
    objects: HashMap<u32, ObjectKind>,
    /// registry name -> (interface, version)
    pub globals: HashMap<u32, (String, u32)>,
    /// The id of the sync callback from the startup handshake.
    sync_callback: u32,
    /// fds received via SCM_RIGHTS, consumed in message order by decode.
    pending_fds: Vec<i32>,
}

impl Connection {
    /// Connect and complete the startup handshake: get_registry + sync,
    /// blocking until the registry burst is complete. The socket is
    /// switched to non-blocking on return for the caller's poll loop.
    pub fn connect() -> anyhow::Result<Self> {
        let path = Self::socket_path()?;
        let socket = UnixStream::connect(&path)
            .map_err(|e| anyhow::anyhow!("connecting to {path:?}: {e}"))?;

        let mut conn = Self {
            socket,
            read_buf: Vec::with_capacity(64 * 1024),
            write_buf: Vec::with_capacity(64 * 1024),
            next_id: 2,
            objects: HashMap::new(),
            globals: HashMap::new(),
            sync_callback: 0,
            pending_fds: Vec::new(),
        };
        conn.objects.insert(1, ObjectKind::Display);

        let registry = conn.alloc_id(ObjectKind::Registry);
        conn.encode_request(1, 1, |w| w.u32(registry)); // wl_display.get_registry
        let sync_cb = conn.alloc_id(ObjectKind::Callback);
        conn.sync_callback = sync_cb;
        conn.encode_request(1, 0, |w| w.u32(sync_cb)); // wl_display.sync
        conn.flush_blocking()?;

        // Block until the sync callback fires: everything before it is the
        // initial global burst. The socket is still blocking here, so the
        // handshake reads exactly once per iteration — the drain loop
        // (which exits on WouldBlock) is for the non-blocking phase only.
        let mut events = Vec::new();
        loop {
            events.clear();
            conn.read_once_into(&mut events)?;
            let synced = events.iter().any(|e| matches!(e, WaylandEvent::FrameDone { callback } if *callback == sync_cb));
            if synced {
                break;
            }
        }
        conn.socket.set_nonblocking(true)?;
        Ok(conn)
    }

    fn socket_path() -> anyhow::Result<String> {
        let runtime = std::env::var("XDG_RUNTIME_DIR")
            .map_err(|_| anyhow::anyhow!("XDG_RUNTIME_DIR is not set"))?;
        let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
        Ok(format!("{runtime}/{display}"))
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.socket.as_raw_fd()
    }

    fn alloc_id(&mut self, kind: ObjectKind) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        self.objects.insert(id, kind);
        id
    }

    // ── outbound ─────────────────────────────────────────────────────────

    fn encode_request(&mut self, object: u32, opcode: u32, body: impl FnOnce(&mut Writer)) {
        let mut w = Writer::default();
        body(&mut w);
        let payload = w.into_bytes();
        let size = (8 + payload.len() as u32) & 0xFFFF;
        self.write_buf.extend_from_slice(&object.to_ne_bytes());
        self.write_buf
            .extend_from_slice(&(((size) << 16) | (opcode & 0xFFFF)).to_ne_bytes());
        self.write_buf.extend_from_slice(&payload);
    }

    /// Non-blocking flush; a WouldBlock keeps bytes buffered for the next
    /// attempt (message volume here is tiny — the socket buffer always
    /// accepts in practice).
    pub fn flush(&mut self) -> anyhow::Result<()> {
        while !self.write_buf.is_empty() {
            match self.socket.write(&self.write_buf) {
                Ok(0) => anyhow::bail!("wayland socket write returned 0"),
                Ok(n) => {
                    self.write_buf.drain(..n);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn flush_blocking(&mut self) -> anyhow::Result<()> {
        while !self.write_buf.is_empty() {
            match self.socket.write(&self.write_buf) {
                Ok(0) => anyhow::bail!("wayland socket write returned 0"),
                Ok(n) => {
                    self.write_buf.drain(..n);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Bind a global by registry name. `interface` must match the global's
    /// advertisement exactly; returns the new object id.
    pub fn bind_global(&mut self, name: u32, interface: &str, version: u32, kind: ObjectKind) -> u32 {
        let id = self.alloc_id(kind);
        self.encode_request(2, 0, |w| {
            w.u32(name);
            w.string(interface);
            w.u32(version);
            w.u32(id);
        });
        id
    }

    // wl_compositor
    pub fn create_surface(&mut self, compositor: u32) -> u32 {
        let id = self.alloc_id(ObjectKind::Surface);
        self.encode_request(compositor, 0, |w| w.u32(id));
        id
    }

    // zwlr_layer_shell_v1
    pub fn get_layer_surface(
        &mut self,
        shell: u32,
        surface: u32,
        output: Option<u32>,
        layer: u32,
        namespace: &str,
    ) -> u32 {
        let id = self.alloc_id(ObjectKind::LayerSurface);
        self.encode_request(shell, 0, |w| {
            w.u32(id);
            w.u32(surface);
            w.u32(output.unwrap_or(0));
            w.u32(layer);
            w.string(namespace);
        });
        id
    }

    // zwlr_layer_surface_v1 — opcodes from the protocol XML (request
    // order: set_size, set_anchor, set_exclusive_zone, set_margin,
    // set_keyboard_interactivity, get_popup, ack_configure, destroy).
    pub fn layer_set_anchor(&mut self, ls: u32, anchor: u32) {
        self.encode_request(ls, 1, |w| w.u32(anchor));
    }
    pub fn layer_set_keyboard_interactivity(&mut self, ls: u32, mode: u32) {
        self.encode_request(ls, 4, |w| w.u32(mode));
    }
    pub fn layer_set_size(&mut self, ls: u32, width: u32, height: u32) {
        self.encode_request(ls, 0, |w| {
            w.u32(width);
            w.u32(height);
        });
    }
    pub fn layer_ack_configure(&mut self, ls: u32, serial: u32) {
        self.encode_request(ls, 6, |w| w.u32(serial));
    }
    pub fn layer_destroy(&mut self, ls: u32) {
        self.encode_request(ls, 7, |_| {});
    }

    // wl_seat / wl_pointer
    pub fn seat_get_pointer(&mut self, seat: u32) -> u32 {
        let id = self.alloc_id(ObjectKind::Pointer);
        self.encode_request(seat, 0, |w| w.u32(id));
        id
    }

    // zxdg_output_manager_v1
    pub fn get_xdg_output(&mut self, manager: u32, output: u32) -> u32 {
        let id = self.alloc_id(ObjectKind::XdgOutput);
        self.encode_request(manager, 1, |w| {
            w.u32(id);
            w.u32(output);
        });
        id
    }

    // wl_surface
    pub fn surface_attach(&mut self, surface: u32, buffer: u32, x: i32, y: i32) {
        self.encode_request(surface, 1, |w| {
            w.u32(buffer);
            w.i32(x);
            w.i32(y);
        });
    }
    pub fn surface_damage(&mut self, surface: u32, x: i32, y: i32, w: i32, h: i32) {
        self.encode_request(surface, 2, |w2| {
            w2.i32(x);
            w2.i32(y);
            w2.i32(w);
            w2.i32(h);
        });
    }
    /// Request a frame callback; the returned id arrives as FrameDone.
    pub fn surface_frame(&mut self, surface: u32) -> u32 {
        let id = self.alloc_id(ObjectKind::Callback);
        self.encode_request(surface, 3, |w| w.u32(id));
        id
    }
    pub fn surface_commit(&mut self, surface: u32) {
        self.encode_request(surface, 6, |_| {});
    }
    pub fn surface_destroy(&mut self, surface: u32) {
        self.encode_request(surface, 0, |_| {});
    }

    // zwp_linux_dmabuf_v1 v4+ — feedback for format/modifier negotiation.
    pub fn dmabuf_get_default_feedback(&mut self, dmabuf: u32) -> u32 {
        let id = self.alloc_id(ObjectKind::DmabufFeedback);
        self.encode_request(dmabuf, 2, |w| w.u32(id));
        id
    }
    pub fn feedback_destroy(&mut self, feedback: u32) {
        self.encode_request(feedback, 0, |_| {});
    }

    /// wl_display.sync — the returned callback id arrives as FrameDone
    /// once the compositor has processed everything sent so far.
    pub fn sync(&mut self) -> u32 {
        let id = self.alloc_id(ObjectKind::Callback);
        self.encode_request(1, 0, |w| w.u32(id)); // wl_display.sync
        id
    }

    /// Flip the socket between blocking and non-blocking. Startup
    /// roundtrips (handshake, dmabuf feedback) block; the runtime loop
    /// polls.
    pub fn set_blocking(&mut self, blocking: bool) -> anyhow::Result<()> {
        self.socket.set_nonblocking(!blocking)?;
        Ok(())
    }

    /// One blocking read + decode — the handshake's read primitive, also
    /// used by the feedback mini-roundtrip. recvmsg so SCM_RIGHTS fds
    /// (the feedback format table) survive.
    pub fn read_once_into(&mut self, out: &mut Vec<WaylandEvent>) -> anyhow::Result<()> {
        let mut chunk = [0u8; 64 * 1024];
        match self.recv_chunk(&mut chunk)? {
            None => return Ok(()), // WouldBlock / spurious wakeup: caller retries
            Some(n) => {
                self.read_buf.extend_from_slice(&chunk[..n]);
            }
        }
        self.decode(out)?;
        Ok(())
    }

    // zwp_linux_dmabuf_v1 (v3) — fd-passing requests.
    pub fn dmabuf_create_params(&mut self, dmabuf: u32) -> u32 {
        let id = self.alloc_id(ObjectKind::DmabufParams);
        self.encode_request(dmabuf, 1, |w| w.u32(id));
        id
    }

    /// params.create — the fd rides in this message's SCM_RIGHTS data.
    /// Byte-batching rule: the fd-carrying message is sent in its own
    /// sendmsg, so flush any queued bytes first.
    pub fn params_create(
        &mut self,
        params: u32,
        fd: RawFd,
        plane: u32,
        offset: u32,
        stride: u32,
        modifier_hi: u32,
        modifier_lo: u32,
    ) -> anyhow::Result<()> {
        self.flush()?;
        let mut w = Writer::default();
        // Wire format: an fd arg contributes ZERO body bytes (it travels
        // only in the SCM_RIGHTS cmsg). Writing a placeholder here would
        // shift every subsequent argument — plane_idx would swallow the fd
        // number, stride would read the plane, and the compositor would
        // import garbage (or kill us with PLANE_IDX).
        w.u32(plane);
        w.u32(offset);
        w.u32(stride);
        w.u32(modifier_hi);
        w.u32(modifier_lo);
        let payload = w.into_bytes();
        let mut msg = Vec::with_capacity(8 + payload.len());
        msg.extend_from_slice(&params.to_ne_bytes());
        let size = (8 + payload.len() as u32) & 0xFFFF;
        msg.extend_from_slice(&((size << 16) | 1u32).to_ne_bytes());
        msg.extend_from_slice(&payload);

        let iov = [libc::iovec {
            iov_base: msg.as_ptr() as *mut _,
            iov_len: msg.len(),
        }];
        let cmsg_space = unsafe { libc::CMSG_SPACE(size_of::<libc::c_int>() as u32) } as usize;
        let mut control = vec![0u8; cmsg_space];
        let msghdr = libc::msghdr {
            msg_name: std::ptr::null_mut(),
            msg_namelen: 0,
            msg_iov: iov.as_ptr() as *mut _,
            msg_iovlen: 1,
            msg_control: control.as_mut_ptr() as *mut _,
            msg_controllen: cmsg_space,
            msg_flags: 0,
        };
        // Fill the SCM_RIGHTS cmsg header + fd payload.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msghdr);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(size_of::<libc::c_int>() as u32) as usize;
            let data = libc::CMSG_DATA(cmsg);
            *(data as *mut libc::c_int) = fd;
        }
        let sent = unsafe { libc::sendmsg(self.as_raw_fd(), &msghdr, libc::MSG_NOSIGNAL) };
        if sent < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }

    /// params.create_immed — returns the new wl_buffer id. Opcode from
    /// the linux-dmabuf-v1 XML request order: destroy=0, add=1, create=2,
    /// create_immed=3 (opcode 2 is the event-based `create`, whose args
    /// are identical — the classic silent mis-opcode).
    pub fn params_create_immed(
        &mut self,
        params: u32,
        width: u32,
        height: u32,
        format: u32,
        flags: u32,
    ) -> u32 {
        let id = self.alloc_id(ObjectKind::Buffer);
        self.encode_request(params, 3, |w| {
            w.u32(id);
            w.u32(width);
            w.u32(height);
            w.u32(format);
            w.u32(flags);
        });
        id
    }

    pub fn params_destroy(&mut self, params: u32) {
        self.encode_request(params, 0, |_| {});
    }
    pub fn buffer_destroy(&mut self, buffer: u32) {
        self.encode_request(buffer, 0, |_| {});
    }

    // ── inbound ──────────────────────────────────────────────────────────

    /// One recvmsg, capturing any SCM_RIGHTS fds into `pending_fds`.
    /// `Ok(None)` = WouldBlock (nothing readable right now); a zero-length
    /// read means the compositor closed the connection.
    fn recv_chunk(&mut self, chunk: &mut [u8]) -> anyhow::Result<Option<usize>> {
        let cmsg_space =
            unsafe { libc::CMSG_SPACE(16 * size_of::<libc::c_int>() as u32) } as usize;
        let mut control = vec![0u8; cmsg_space];
        let iov = [libc::iovec {
            iov_base: chunk.as_mut_ptr() as *mut _,
            iov_len: chunk.len(),
        }];
        let mut hdr = libc::msghdr {
            msg_name: std::ptr::null_mut(),
            msg_namelen: 0,
            msg_iov: iov.as_ptr() as *mut _,
            msg_iovlen: 1,
            msg_control: control.as_mut_ptr() as *mut _,
            msg_controllen: cmsg_space,
            msg_flags: 0,
        };
        let n = unsafe { libc::recvmsg(self.as_raw_fd(), &mut hdr, libc::MSG_CMSG_CLOEXEC) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            return match e.kind() {
                std::io::ErrorKind::WouldBlock => Ok(None),
                std::io::ErrorKind::Interrupted => Ok(None),
                _ => Err(e.into()),
            };
        }
        if n == 0 {
            anyhow::bail!("compositor closed the connection");
        }
        // collect cmsg fds in order
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&hdr);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET
                    && (*cmsg).cmsg_type == libc::SCM_RIGHTS
                {
                    let data = libc::CMSG_DATA(cmsg);
                    let count =
                        ((*cmsg).cmsg_len - libc::CMSG_LEN(0) as usize) / size_of::<libc::c_int>();
                    for i in 0..count {
                        let fd = *((data as *const libc::c_int).add(i));
                        self.pending_fds.push(fd);
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&hdr, cmsg);
            }
        }
        Ok(Some(n as usize))
    }

    /// Read whatever is available and decode complete messages into
    /// `out`. Partial messages stay buffered. Returns the number of
    /// events decoded.
    pub fn drain_into(&mut self, out: &mut Vec<WaylandEvent>) -> anyhow::Result<usize> {
        let before = out.len();
        let mut chunk = [0u8; 64 * 1024];
        while let Some(n) = self.recv_chunk(&mut chunk)? {
            self.read_buf.extend_from_slice(&chunk[..n]);
        }
        self.decode(out)?;
        Ok(out.len() - before)
    }

    fn decode(&mut self, out: &mut Vec<WaylandEvent>) -> anyhow::Result<()> {
        let mut pos = 0usize;
        while self.read_buf.len() - pos >= 8 {
            let object = u32::from_ne_bytes(self.read_buf[pos..pos + 4].try_into().unwrap());
            let word = u32::from_ne_bytes(self.read_buf[pos + 4..pos + 8].try_into().unwrap());
            let size = ((word >> 16) & 0xFFFF) as usize;
            let opcode = word & 0xFFFF;
            if size < 8 {
                anyhow::bail!("protocol violation: message size {size} < 8");
            }
            if self.read_buf.len() - pos < size {
                break; // partial message; wait for more bytes
            }
            let kind = self.objects.get(&object).copied();
            // Copy the body out so `decode_event` can take &mut self (fd
            // queue pops for the feedback table).
            let body = self.read_buf[pos + 8..pos + size].to_vec();
            if let Some(event) = self.decode_event(object, kind, opcode, &body) {
                // The registry mirror lives here: the handshake's Global
                // burst must populate it before any caller looks.
                match &event {
                    WaylandEvent::Global { name, interface, version } => {
                        self.globals.insert(*name, (interface.clone(), *version));
                    }
                    WaylandEvent::GlobalRemove { name } => {
                        self.globals.remove(name);
                    }
                    _ => {}
                }
                out.push(event);
            }
            pos += size;
        }
        if pos > 0 {
            self.read_buf.drain(..pos);
        }
        Ok(())
    }

    fn decode_event(&mut self, object: u32, kind: Option<ObjectKind>, opcode: u32, body: &[u8]) -> Option<WaylandEvent> {
        let mut r = Reader { buf: body, pos: 0 };
        match kind? {
            ObjectKind::Display => match opcode {
                0 => Some(WaylandEvent::DisplayError {
                    object_id: r.u32(),
                    code: r.u32(),
                    message: r.string(),
                }),
                1 => Some(WaylandEvent::DeleteId { id: r.u32() }),
                _ => None,
            },
            ObjectKind::Registry => match opcode {
                0 => Some(WaylandEvent::Global {
                    name: r.u32(),
                    interface: r.string(),
                    version: r.u32(),
                }),
                1 => Some(WaylandEvent::GlobalRemove { name: r.u32() }),
                _ => None,
            },
            ObjectKind::Callback => match opcode {
                0 => Some(WaylandEvent::FrameDone { callback: object }),
                _ => None,
            },
            ObjectKind::Output => match opcode {
                0 | 1 => None, // geometry / mode: unused
                2 => Some(WaylandEvent::OutputDone { output: object }),
                3 => Some(WaylandEvent::OutputScale { output: object, factor: r.i32() }),
                4 => Some(WaylandEvent::OutputName { output: object, name: r.string() }),
                _ => None, // description
            },
            ObjectKind::XdgOutput => match opcode {
                0 => None, // logical_position: unused
                1 => Some(WaylandEvent::XdgLogicalSize {
                    output: object,
                    width: r.i32(),
                    height: r.i32(),
                }),
                2 => None, // xdg done (deprecated at v3; wl_output.done gates)
                3 => Some(WaylandEvent::XdgName { output: object, name: r.string() }),
                _ => None, // description
            },
            ObjectKind::Seat => match opcode {
                0 => Some(WaylandEvent::SeatCapabilities {
                    seat: object,
                    pointer: r.u32() & 1 != 0,
                }),
                _ => None, // name (deprecated)
            },
            ObjectKind::Pointer => match opcode {
                0 => Some(WaylandEvent::PointerEnter {
                    pointer: object,
                    serial: r.u32(),
                    surface: r.u32(),
                    sx: r.fixed(),
                    sy: r.fixed(),
                }),
                1 => Some(WaylandEvent::PointerLeave {
                    pointer: object,
                    serial: r.u32(),
                    surface: r.u32(),
                }),
                2 => Some(WaylandEvent::PointerMotion {
                    pointer: object,
                    time: r.u32(),
                    sx: r.fixed(),
                    sy: r.fixed(),
                }),
                3 => Some(WaylandEvent::PointerButton {
                    pointer: object,
                    serial: r.u32(),
                    time: r.u32(),
                    button: r.u32(),
                }),
                _ => None, // axis / frame / axis_source / ...
            },
            ObjectKind::LayerSurface => match opcode {
                0 => Some(WaylandEvent::LayerConfigure {
                    layer_surface: object,
                    serial: r.u32(),
                    width: r.u32(),
                    height: r.u32(),
                }),
                1 => Some(WaylandEvent::LayerClosed { layer_surface: object }),
                _ => None,
            },
            ObjectKind::Buffer => match opcode {
                0 => Some(WaylandEvent::BufferRelease { buffer: object }),
                _ => None,
            },
            ObjectKind::DmabufFeedback => match opcode {
                1 => {
                    // format_table(fd, size): the fd rides in the cmsg
                    // queue. An fd arg contributes ZERO body bytes, so the
                    // body is just the size.
                    let size = r.u32();
                    let fd = self.pending_fds.pop().unwrap_or(-1);
                    Some(WaylandEvent::FeedbackFormatTable { feedback: object, fd, size })
                }
                5 => {
                    // tranche_formats(indices: array of u16)
                    let len = r.u32() as usize;
                    let mut indices = Vec::with_capacity(len / 2);
                    for _ in 0..len / 2 {
                        indices.push(r.u16());
                    }
                    Some(WaylandEvent::FeedbackTrancheFormats { feedback: object, indices })
                }
                0 => Some(WaylandEvent::FeedbackDone { feedback: object }),
                _ => None, // main_device / target_device / tranche_done / flags
            },
            _ => None,
        }
    }
}

// ── wire primitives ────────────────────────────────────────────────────────

#[derive(Default)]
struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_ne_bytes());
    }
    fn i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_ne_bytes());
    }
    fn string(&mut self, s: &str) {
        let len = s.len() as u32 + 1; // includes NUL
        self.u32(len);
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
        while !self.buf.len().is_multiple_of(4) {
            self.buf.push(0);
        }
    }
    fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    fn u32(&mut self) -> u32 {
        let v = u32::from_ne_bytes(self.buf[self.pos..self.pos + 4].try_into().unwrap());
        self.pos += 4;
        v
    }
    fn i32(&mut self) -> i32 {
        let v = i32::from_ne_bytes(self.buf[self.pos..self.pos + 4].try_into().unwrap());
        self.pos += 4;
        v
    }
    /// 24.8 fixed-point → f64 (wl_pointer coordinates).
    fn fixed(&mut self) -> f64 {
        self.i32() as f64 / 256.0
    }
    fn u16(&mut self) -> u16 {
        let v = u16::from_ne_bytes(self.buf[self.pos..self.pos + 2].try_into().unwrap());
        self.pos += 2;
        v
    }
    fn string(&mut self) -> String {
        let len = self.u32() as usize; // includes NUL
        let mut s = String::from_utf8_lossy(&self.buf[self.pos..self.pos + len.saturating_sub(1)]).into_owned();
        self.pos += len;
        while !self.pos.is_multiple_of(4) {
            self.pos += 1;
        }
        s.truncate(s.trim_end_matches('\0').len());
        s
    }
}
