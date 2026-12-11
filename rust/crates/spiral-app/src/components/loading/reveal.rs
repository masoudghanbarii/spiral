//! spiral-app::components::loading::reveal — the app-launch reveal (issue
//! #49): the mark sweeps in around its core over `motion.revealMs`
//! (1800 ms) — an angular wipe, the drawn spiral growing from the core to
//! the tip with a smooth ease-in-out — holds complete, then fades out
//! within the 2800 ms total. After the fade the cycle begins again, so the
//! gallery shows it in an endless loop and launch hosts hold it to their
//! own single run.

use std::time::Duration;

use egui::{accesskit::Role, vec2, Sense, Ui, WidgetInfo};

use super::geometry::{paint_mark, THETA_MAX};
use super::spinner::FRAME_MS;
use crate::components::loading::reduced_motion;

/// The whole cycle: sweep 0..1.8 s, hold, fade, complete at 2.8 s.
pub(crate) const REVEAL_TOTAL_S: f32 = 2.8;

/// The sweep's length: `motion.revealMs` (1800 ms).
pub(crate) const REVEAL_WIPE_S: f32 = crate::theme::tokens::MOTION_REVEAL_MS as f32 / 1000.0;

/// The fade's starting point: the mark holds complete from 1.8 s to 2.2 s,
/// then fades out over the last 600 ms.
pub(crate) const REVEAL_FADE_START_S: f32 = 2.2;

/// The wipe's angular reach in radians at time `t` (seconds), 0..=`THETA_MAX`
/// (`5π`), a smooth ease-in-out over the 1800 ms sweep, complete for the
/// rest of the cycle: `θ(w) = 5π · smoothstep(clamp(w / 1.8 s))`.
#[must_use]
pub fn reveal_angle(t: f64) -> f32 {
    let t = t as f32;
    let cycle = if t.is_finite() {
        t.rem_euclid(REVEAL_TOTAL_S)
    } else {
        0.0
    };
    let progress = (cycle / REVEAL_WIPE_S).clamp(0.0, 1.0);
    let eased = progress * progress * (3.0 - 2.0 * progress);
    eased * THETA_MAX
}

/// The mark's opacity at `t`: 1 through sweep and hold, then a linear fade
/// over the last 600 ms to complete the 2800 ms cycle.
pub(crate) fn reveal_alpha(t: f64) -> f32 {
    let t = t as f32;
    let cycle = if t.is_finite() {
        t.rem_euclid(REVEAL_TOTAL_S)
    } else {
        0.0
    };
    let fade =
        ((cycle - REVEAL_FADE_START_S) / (REVEAL_TOTAL_S - REVEAL_FADE_START_S)).clamp(0.0, 1.0);
    1.0 - fade
}

/// The launch reveal: the mark sweeping in around its core.
pub fn spiral_reveal(ui: &mut Ui, size: f32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    response.widget_info(|| {
        WidgetInfo::labeled(
            Role::ProgressIndicator,
            ui.is_enabled(),
            "Loading".to_owned(),
        )
    });

    if reduced_motion(ui.ctx()) {
        // The complete static mark, held: no repaint is ever asked for.
        paint_mark(ui.painter(), rect.center(), size, 0.0, 1.0, THETA_MAX);
        return response;
    }

    let t = ui.ctx().input(|input| input.time);
    let theta = reveal_angle(t);
    paint_mark(
        ui.painter(),
        rect.center(),
        size,
        0.0,
        reveal_alpha(t),
        theta,
    );
    ui.ctx()
        .request_repaint_after(Duration::from_millis(FRAME_MS));
    response
}

#[cfg(test)]
mod tests {
    use egui_kittest::kittest::{By, Queryable};
    use egui_kittest::Harness;

    use super::{reveal_alpha, reveal_angle, spiral_reveal};
    use crate::components::loading::geometry::THETA_MAX;

    /// The wipe's boundaries: nothing at 0 s, the whole mark at 1.8 s
    /// (`motion.revealMs`), held through 2.2 s.
    #[test]
    fn the_wipe_sweeps_and_holds() {
        assert_eq!(reveal_angle(0.0), 0.0);
        assert!((reveal_angle(1.8) - THETA_MAX).abs() < 1e-3);
        assert!((reveal_angle(2.2) - THETA_MAX).abs() < 1e-3);
        // Midpoint at rest — an ease-in-out, not a linear wipe.
        assert!(reveal_angle(0.9) > 0.45 * THETA_MAX);
    }

    /// The wipe grows monotonically with the sweep.
    #[test]
    fn the_wipe_grows_monotonically() {
        for slice in 1..36 {
            let t1 = slice as f64 * 0.05;
            assert!(reveal_angle(t1) >= reveal_angle(t1 - 0.05));
        }
    }

    /// The fade: full opacity through the hold, then down to 0 at 2.8 s and
    /// back to 1 with the next cycle.
    #[test]
    fn the_fade_completes_the_cycle() {
        assert_eq!(reveal_alpha(0.0), 1.0);
        assert_eq!(reveal_alpha(2.0), 1.0);
        assert_eq!(reveal_alpha(2.5), 0.5);
        assert!(reveal_alpha(2.79) < 0.02);
        assert_eq!(reveal_alpha(2.8), 1.0);
        assert_eq!(reveal_alpha(0.0), 1.0);
    }

    /// The reveal names itself "Loading" in the tree.
    #[test]
    fn the_reveal_names_itself_loading() {
        let mut harness = Harness::builder()
            .with_size(egui::vec2(100.0, 100.0))
            .build_ui(|ui| {
                let _ = spiral_reveal(ui, 48.0);
            });
        harness.run();
        assert_eq!(harness.query_all(By::new().label("Loading")).count(), 1);
    }
}
