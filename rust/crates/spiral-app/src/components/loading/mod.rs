//! spiral-app::components::loading — the motion set (issue #49, design
//! system D4): the Spiral mark itself as the loading imagery, painted with
//! the egui [`egui::Painter`], no images and no third-party crate.
//!
//! Every loader is the flat mark of issue #46 "secretly" moving: the mark's
//! geometry is the logarithmic spiral `r = 5·e^(0.19·θ)` for `θ ∈ [0, 5π]`
//! (about 2.5 turns) sampled as a polyline in [`geometry`], rounded-cap, the
//! stroke about 7% of the mark's width. Nothing loads a bitmap: the paint is
//! the mark.
//!
//! The pieces:
//!
//! | loader           | state                    | pace                          |
//! |------------------|--------------------------|-------------------------------|
//! | [`spiral_spinner`]  | the default busy indicator | one turn per `motion.spinnerMs`, ease-in |
//! | [`spiral_reveal`]   | the app launch          | 1800 ms sweep, hold, fades out at 2800 ms |
//! | [`spiral_glow`]     | idle or paused          | 2400 ms breathe with a gold halo |
//! | [`spiral_progress_bar`] | determinate work    | the kit's bar + a 24 px rider  |
//! | [`helix_loader`]    | a long job              | 9 s loop: spin, tilt, ride, fade |
//!
//! All motion reads its time from `ctx.input(|i| i.time)` and the pure
//! functions [`spin_angle`], [`reveal_angle`] and [`helix_state`] — no clock,
//! no thread, no blocking (ADR-0001 D15; the same rule the component kit
//! paints under). Reduced motion (`set_reduced_motion`, which hosts wire to
//! the operating system's ask) draws the static mark and a static progress
//! value and never asks for a repaint.

pub mod geometry;
pub mod glow;
pub mod helix;
pub mod progress;
pub mod reveal;
pub mod spinner;

pub use glow::spiral_glow;
pub use helix::{helix_loader, helix_state, HelixState};
pub use progress::spiral_progress_bar;
pub use reveal::{reveal_angle, spiral_reveal};
pub use spinner::{spin_angle, spiral_spinner};

use egui::{Context, Id};

#[cfg(test)]
use std::time::Duration;

/// The soonest repaint the output asks for: the minimum delay across the
/// viewports — what the module's own tests read to see who is keeping the
/// frame loop alive (kittest's own `root_viewport_output` is private).
#[cfg(test)]
pub(crate) fn soonest_repaint(output: &egui::FullOutput) -> Duration {
    output
        .viewport_output
        .values()
        .map(|viewport| viewport.repaint_delay)
        .min()
        .unwrap_or(Duration::MAX)
}

/// The context data key carrying the reduced-motion preference.
///
/// egui 0.38 does not surface the operating system's "reduce motion" ask, so
/// the preference rides in the [`Context`](egui::Context) data: hosts (the
/// shell, the gallery's toggle) call [`set_reduced_motion`], the loaders read
/// it. Default off.
fn reduced_motion_id() -> Id {
    Id::unique(("spiral", "reduced_motion"))
}

/// Set the reduced-motion preference for the whole context: every loader
/// paints its static output and no longer asks for repaints.
pub fn set_reduced_motion(ctx: &Context, reduced: bool) {
    ctx.data_mut(|data| data.insert_temp(reduced_motion_id(), reduced));
}

/// The reduced-motion preference (`false` unless [`set_reduced_motion`]
/// asked otherwise).
pub fn reduced_motion(ctx: &Context) -> bool {
    ctx.data(|data| data.get_temp(reduced_motion_id()).unwrap_or(false))
}
