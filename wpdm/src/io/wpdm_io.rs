use std::os::fd::{AsFd, AsRawFd};

use mio::{Events, Interest, Poll, Token, unix::SourceFd};
use wpdm_common::{CliRequest, CliResponse, serde_udp::SerdeUdp};

use crate::io::{
    event::{WpdmIoEvent, WpdmIoRequest, WpdmOutputInfo},
    gpu::GpuContext,
    wayland::WaylandIo,
};

const WL_TOKEN: Token = Token(0);
const UDP_TOKEN: Token = Token(1);

pub struct WpdmIo {
    pub wayland: WaylandIo,
    poll: Poll,
    events: Events,
    listener: SerdeUdp<CliResponse, CliRequest>,
}

impl WpdmIo {
    pub fn new() -> anyhow::Result<Self> {
        let gpu_context = GpuContext::new()?;
        let wayland = WaylandIo::new(gpu_context)?;

        let poll = Poll::new()?;
        let events = Events::with_capacity(32);
        let wl_fd = wayland.as_raw_fd();
        let listener = SerdeUdp::server()?;
        let udp_fd = listener.as_fd().as_raw_fd();

        poll.registry()
            .register(&mut SourceFd(&wl_fd), WL_TOKEN, Interest::READABLE)?;
        poll.registry()
            .register(&mut SourceFd(&udp_fd), UDP_TOKEN, Interest::READABLE)?;

        Ok(Self { wayland, poll, events, listener })
    }

    pub fn pop_wayland_evt(&mut self, res: &mut Vec<WpdmIoEvent>) {
        while let Some(evt) = self.wayland.io_queue.pop_front() {
            res.push(evt);
        }
    }

    pub fn poll(&mut self) -> anyhow::Result<Vec<WpdmIoEvent>> {
        let mut res = vec![];

        loop {
            match self.poll.poll(&mut self.events, None) {
                Ok(()) => break,
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    tracing::info!("System call interrupted by signal (EINTR). Retrying...");
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }

        if self.events.iter().any(|e| e.token() == WL_TOKEN) {
            // Socket-shaped: read + decode + route, requests flushed inside.
            self.wayland.drain()?;
        }

        if self.events.iter().any(|e| e.token() == UDP_TOKEN) {
            // A malformed or version-skewed packet must not take the
            // daemon down — log and keep listening.
            match self.listener.recv() {
                Ok(req) => res.push(WpdmIoEvent::CliRequest(req)),
                Err(err) => {
                    tracing::error!("Ignoring undecodable CLI packet: {err:?}");
                }
            }
        }
        self.pop_wayland_evt(&mut res);
        Ok(res)
    }

    pub fn send(&mut self, req: WpdmIoRequest) -> anyhow::Result<()> {
        match req {
            WpdmIoRequest::StartTransition(req) => self.wayland.start_transition(req)?,
            WpdmIoRequest::SimFrame { oi } => self.wayland.sim_frame(oi)?,
            WpdmIoRequest::Render(req) => self.wayland.render(req)?,
            WpdmIoRequest::CliMonitorQuery => {
                self.listener.send(CliResponse::Monitors(self.wayland.monitor_query()))?
            }
        }
        Ok(())
    }

    pub fn get_oi_by_name(&self, name: &str) -> Option<WpdmOutputInfo> {
        self.wayland.get_output_by_name(name).map(|out| out.to_oi())
    }
}
