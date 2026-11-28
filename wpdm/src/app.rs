use std::time::Instant;

use wpdm_common::{CliRequest, TransitionOrigin, TransitionType, WallpaperCmd, disk_state::DiskState};

use crate::{
    io::{
        event::{MonitorTransition, StartTransitionReq, TransitionParams, WpdmIoEvent, WpdmIoOutputEvent, WpdmIoRenderEvent, WpdmIoRenderRequest, WpdmIoRequest},
        wpdm_io::WpdmIo
    },
    transitions::manager::{Transition, TransitionManager}
};

const FRAME_INTERVAL: std::time::Duration = std::time::Duration::from_nanos(16_666_667); // 60fps

pub struct WpdmApp {
    io: WpdmIo,
    trm: TransitionManager,
    last_render: Instant,
}

impl WpdmApp {
    pub fn new() -> anyhow::Result<Self> {
        let io = WpdmIo::new()?;
        let trm = TransitionManager::new();

        Ok(WpdmApp { io, trm, last_render: Instant::now() })
    }

    pub fn run(&mut self) -> anyhow::Result<()> {
        loop {
            let events = self.io.poll()?;
            // tracing::info!("{:#?}", events);
            let reqs = events
                .into_iter()
                .flat_map(|evt| self.logic(evt))
                .collect::<Vec<_>>();
            for req in reqs {
                self.io.send(req)?;
            }
        }
    }

    pub fn logic(&mut self, event: WpdmIoEvent) -> Vec<WpdmIoRequest> {
        match event {
            WpdmIoEvent::Render(event) => self.render_logic(event),
            WpdmIoEvent::ConfigureOutput(event) => self.configure_logic(event),
            WpdmIoEvent::NewOutput(event) => self.new_output_logic(event),
            WpdmIoEvent::DestroyOutput(event) => self.destroy_output_logic(event),
            WpdmIoEvent::CliRequest(event) => self.cli_request_logic(event),
        }
    }

    pub fn render_logic(&mut self, event: WpdmIoRenderEvent) -> Vec<WpdmIoRequest> {
        let WpdmIoRenderEvent { oi } = event;

        // Vsync pacing: the compositor fires frame callbacks as fast as
        // we commit, so the client paces itself to ~60fps — one pacer
        // for both renderers (animated transitions and pure-sim frames
        // alike).
        // let elapsed = self.last_render.elapsed();
        // if elapsed < FRAME_INTERVAL {
        //     std::thread::sleep(FRAME_INTERVAL - elapsed);
        // }
        self.last_render = Instant::now();

        let Some((params, progress)) = self.trm.advance(&oi.name) else {
            // No transition running: hand the frame to the renderer, which
            // steers pure-sim frames for sim outputs (and no-ops for
            // static renderers whose idle has no callbacks anyway).
            return vec![WpdmIoRequest::SimFrame { oi }];
        };

        vec![WpdmIoRequest::Render(WpdmIoRenderRequest {
            oi,
            params,
            progress,
            render_next: self.trm.has_transitions()
        })]
    }

    pub fn configure_logic(&mut self, event: WpdmIoOutputEvent) -> Vec<WpdmIoRequest> {
        tracing::info!("Running configure logic");
        let WpdmIoOutputEvent { oi } = event;
        let Ok(path) = DiskState::get_curr_wp(&oi.name) else {
            return vec![];
        };

        let anim = TransitionParams::new(
            TransitionType::None,
            TransitionOrigin::Center,
            0.0,
            oi.width as u32,
            oi.height as u32
        );

        vec![WpdmIoRequest::StartTransition(StartTransitionReq {
            monitors: vec![MonitorTransition { oi, from: None, anim }],
            to: path,
            sim: DiskState::get_sim_mode()
        })]
    }

    pub fn new_output_logic(&mut self, _: WpdmIoOutputEvent) -> Vec<WpdmIoRequest> {
        vec![]
    }

    pub fn destroy_output_logic(&mut self, _: WpdmIoOutputEvent) -> Vec<WpdmIoRequest> {
        vec![]
    }

    pub fn cli_request_logic(&mut self, event: CliRequest) -> Vec<WpdmIoRequest> {
        match event {
            CliRequest::MonitorQuery => vec![WpdmIoRequest::CliMonitorQuery],
            CliRequest::SimMode(on) => self.sim_mode_logic(on),
            CliRequest::WallpaperCmd(cmd) => self.wp_change_logic(cmd)
        }
    }

    /// Global fluid-sim toggle: persists the mode, then applies it to every
    /// output with a persisted wallpaper (bootstraping the sim from that
    /// image, or tearing it down in favor of the static renderer).
    pub fn sim_mode_logic(&mut self, on: bool) -> Vec<WpdmIoRequest> {
        if let Err(err) = DiskState::set_sim_mode(on) {
            tracing::error!("Failed to persist sim mode: {err:?}");
            return vec![];
        }
        tracing::info!("Sim mode: {}", if on { "on" } else { "off" });

        let mut reqs = vec![];
        for (name, path) in DiskState::load().curr_wp {
            let Some(oi) = self.io.get_oi_by_name(&name) else {
                continue;
            };
            let anim = TransitionParams::new(
                TransitionType::None,
                TransitionOrigin::Center,
                0.0,
                oi.width as u32,
                oi.height as u32
            );
            reqs.push(WpdmIoRequest::StartTransition(StartTransitionReq {
                monitors: vec![MonitorTransition { oi, from: None, anim }],
                to: path,
                sim: on
            }));
        }
        reqs
    }

    pub fn wp_change_logic(&mut self, cmd: WallpaperCmd) -> Vec<WpdmIoRequest> {
        let mut monitors = vec![];
        let new_path = cmd.path.clone();
        for name in cmd.monitors {
            // Read the current wallpaper before overwriting the saved state:
            // it becomes the transition source (`from`), unless it is the
            // same image, in which case a hard cut is equivalent.
            let old_path = DiskState::get_curr_wp(&name).ok();
            if let Err(err) = DiskState::try_save_wp(&name, &cmd.path) {
                tracing::error!("Failed to save wallpaper: {err}");
            }

            let Some(oi) = self.io.get_oi_by_name(&name) else {
                continue;
            };

            let anim = TransitionParams::new(
                cmd.tran_type,
                cmd.tran_origin,
                cmd.angle,
                oi.width as u32,
                oi.height as u32
            );
            // Tier A: sim-mode transitions are mask-blended through the
            // shared offset field, so manager entries queue for both
            // renderers. Static-only mode (sim off) keeps the classic loop.
            if !matches!(anim.tran_type, TransitionType::None) {
                self.trm.transitions.push(Transition {
                    frame: 0,
                    monitor: name.clone(),
                    params: anim
                });
            }

            monitors.push(MonitorTransition {
                oi,
                from: old_path.filter(|old| old != &new_path),
                anim
            });
        }
        if monitors.is_empty() {
            // No known outputs matched — nothing to do.
            return vec![];
        }

        vec![WpdmIoRequest::StartTransition(StartTransitionReq {
            monitors,
            to: new_path,
            sim: DiskState::get_sim_mode()
        })]
    }
}
