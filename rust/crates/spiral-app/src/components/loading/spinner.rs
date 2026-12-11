//! spiral-app::components::loading::spinner — the busy indicator (issue #49):
//! the mark turning about its own core, one turn in `motion.spinnerMs`
//! (1600 ms) with an ease-in (`angle = turn_fraction^2.2 · 360°`) that speeds
//! up through the turn and restarts. Sizes 16..96, the gallery shows the
//! range; the progress bar rides the same paint ([`super::progress`]).

use std::time::Duration;

use egui::{accesskit::Role, vec2, Sense, Ui, WidgetInfo};

use super::geometry::{paint_mark, THETA_MAX};
use crate::components::loading::reduced_motion;

/// The spinner's clamped range (the issue's "sizes 16 to 96").
pub(crate) const SPINNER_MIN_SIZE: f32 = 16.0;
/// The spinner's clamped range (the issue's "sizes 16 to 96").
pub(crate) const SPINNER_MAX_SIZE: f32 = 96.0;

/// The animation cadence the spinning loaders ride: one frame a second
/// (16 ms), smooth enough for a 96 px mark.
pub(crate) const FRAME_MS: u64 = 16;

/// The turn's angle in degrees at time `t` (seconds, from
/// `ctx.input(|i| i.time)`): `((t / 1.6 s) mod 1)^2.2 · 360°`, the issue's
/// ease-in — the mark accelerates through every 1600 ms turn and snaps back.
#[must_use]
pub fn spin_angle(t: f64) -> f32 {
    let turn_s = crate::theme::tokens::MOTION_SPINNER_MS as f32 / 1000.0;
    let t = t as f32;
    if !t.is_finite() {
        return 0.0;
    }
    let fraction = ((t / turn_s) % 1.0 + 1.0) % 1.0;
    fraction.powf(2.2) * 360.0
}

/// The mark turning about its own core: the default busy indicator.
pub fn spiral_spinner(ui: &mut Ui, size: f32) -> egui::Response {
    let size = size.clamp(SPINNER_MIN_SIZE, SPINNER_MAX_SIZE);
    let (rect, response) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    response.widget_info(|| {
        WidgetInfo::labeled(
            Role::ProgressIndicator,
            ui.is_enabled(),
            "Loading".to_owned(),
        )
    });

    if reduced_motion(ui.ctx()) {
        // The static mark: no repaint is ever asked for.
        paint_mark(ui.painter(), rect.center(), size, 0.0, 1.0, THETA_MAX);
        return response;
    }

    let angle = spin_angle(ui.ctx().input(|input| input.time)).to_radians();
    paint_mark(ui.painter(), rect.center(), size, angle, 1.0, THETA_MAX);
    ui.ctx()
        .request_repaint_after(Duration::from_millis(FRAME_MS));
    response
}

#[cfg(test)]
mod tests {
    use egui_kittest::kittest::{By, Queryable};
    use egui_kittest::Harness;

    use super::{spin_angle, spiral_spinner};

    // ------------------------------------------------------ spin_angle ---

    /// The turn wraps: `t = 0` and `t = 1.6` (one `motion.spinnerMs` later)
    /// both start a turn at rest.
    #[test]
    fn the_spin_wraps_every_1600_ms() {
        assert_eq!(spin_angle(0.0), 0.0);
        assert!(spin_angle(1.6) < 1e-4);
        assert!(spin_angle(3.2) < 1e-4);
        // Just before the wrap the mark has nearly come full circle.
        assert!(spin_angle(1.59) > 350.0);
    }

    /// The ease-in: more angle arrives as the turn ages (the mark speeds
    /// up), monotone through the turn.
    #[test]
    fn the_spin_accelerates_monotonically() {
        let thirds = [0.4, 0.8, 1.2].map(|t| spin_angle(t) - spin_angle(t - 0.4));
        assert!(thirds[2] > thirds[1] && thirds[1] > thirds[0]);
        for slice in 1..32 {
            assert!(spin_angle(slice as f64 * 0.05) >= spin_angle((slice - 1) as f64 * 0.05));
        }
    }

    // ------------------------------------------------------- repainting ---

    /// A spinning spinner asks for its next frame; with reduced motion the
    /// loader asks for nothing (the viewport keeps the settle-long delay).
    #[test]
    fn only_motion_requests_a_repaint() {
        for reduced in [false, true] {
            let mut harness = Harness::builder()
                .with_size(egui::vec2(100.0, 100.0))
                .allow_missing_glyphs()
                .build_ui(move |ui| {
                    crate::components::loading::set_reduced_motion(ui.ctx(), reduced);
                    spiral_spinner(ui, 48.0);
                });
            harness.input_mut().time = Some(0.6);
            harness.step();
            let delay = crate::components::loading::soonest_repaint(harness.output());
            if reduced {
                assert!(delay >= std::time::Duration::from_secs(1));
            } else {
                assert!(delay == std::time::Duration::from_millis(16));
            }
        }
    }

    /// The spinner is reachable by its "Loading" label in the tree.
    #[test]
    fn the_spinner_names_itself_loading() {
        let mut harness = Harness::builder()
            .with_size(egui::vec2(100.0, 100.0))
            .build_ui(|ui| {
                let _ = spiral_spinner(ui, 48.0);
            });
        harness.run();
        assert_eq!(harness.query_all(By::new().label("Loading")).count(), 1);
    }
}
