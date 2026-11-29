use std::path::PathBuf;

use rand::Rng;
use wpdm_common::{CliRequest, TransitionOrigin, TransitionType};

#[derive(Debug)]
pub enum WpdmIoEvent {
    Render(WpdmIoRenderEvent),
    ConfigureOutput(WpdmIoOutputEvent),
    NewOutput(WpdmIoOutputEvent),
    DestroyOutput(WpdmIoOutputEvent),
    CliRequest(CliRequest)
}

#[derive(Debug, Clone)]
pub struct WpdmOutputInfo {
    pub name: String,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug)]
pub struct WpdmIoOutputEvent {
    pub oi: WpdmOutputInfo
}

#[derive(Debug)]
pub struct WpdmIoRenderEvent {
    pub oi: WpdmOutputInfo
}

#[derive(Debug)]
pub enum WpdmIoRequest {
    StartTransition(StartTransitionReq),
    /// A frame with no transition running: for fluid-sim outputs this
    /// carries the frame (splats, field advection, composite); other
    /// renderers no-op it.
    SimFrame { oi: WpdmOutputInfo },
    Render(WpdmIoRenderRequest),
    CliMonitorQuery
}

/// One output's transition pieces inside a batched request.
#[derive(Debug)]
pub struct MonitorTransition {
    pub oi: WpdmOutputInfo,
    /// Source image path for the previous wallpaper; the static render
    /// path uses it for animated transitions, the fluid sim ignores it.
    pub from: Option<PathBuf>,
    pub anim: TransitionParams
}

/// A wallpaper change, batched across every target output so the from/to
/// decodes happen once for the whole batch (the decodes run in parallel).
#[derive(Debug)]
pub struct StartTransitionReq {
    pub monitors: Vec<MonitorTransition>,
    /// Source image path for the new wallpaper (decode target).
    pub to: PathBuf,
    /// Fluid-sim mode for this change: the global persisted mode decides
    /// the sim's presence; this field carries it so the renderer branches
    /// without re-reading disk.
    pub sim: bool
}

/// Transition parameters resolved for the shader: origin in screen pixel
/// coordinates (top-left, y-down), angle in degrees, duration in frames.
#[derive(Debug, Clone, Copy)]
pub struct TransitionParams {
    pub tran_type: TransitionType,
    pub origin: [f32; 2],
    pub angle: f32,
    pub n_frames: u32
}

impl TransitionParams {
    /// Resolves the transition parameters the way the CPU transitions did:
    /// enum origins become pixel coordinates, Random picks random ones (and
    /// a random angle for the wipe).
    pub fn new(
        tran_type: TransitionType,
        tran_origin: TransitionOrigin,
        angle: f32,
        width: u32,
        height: u32
    ) -> Self {
        let width_f32 = width as f32;
        let height_f32 = height as f32;
        let center_x = width_f32 / 2.0;
        let center_y = height_f32 / 2.0;

        let origin = match tran_origin {
            TransitionOrigin::Center => [center_x, center_y],
            TransitionOrigin::Left => [0.0, center_y],
            TransitionOrigin::Right => [width_f32, center_y],
            TransitionOrigin::Coord(x, y) => [x as f32, y as f32],
            TransitionOrigin::Random => {
                let mut rng = rand::rng();
                let rand_x: u32 = rng.random_range(0..=width);
                let rand_y: u32 = rng.random_range(0..=height);
                [rand_x as f32, rand_y as f32]
            }
        };

        let angle = if tran_origin == TransitionOrigin::Random {
            let mut rng = rand::rng();
            let angle: u32 = rng.random_range(0..=90);
            angle as f32
        } else {
            angle
        };

        Self { tran_type, origin, angle, n_frames: 60 }
    }
}

#[derive(Debug)]
pub struct WpdmIoRenderRequest {
    pub oi: WpdmOutputInfo,
    pub params: TransitionParams,
    pub progress: f32,
    pub render_next: bool
}
