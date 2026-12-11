//! spiral-app::components::loading::glow — the idle/paused state (issue
//! #49): the mark breathing — scale 0.94..1.02 and rotation −4..+4° over
//! `motion.glowMs` (2400 ms), with a gold halo of a few widening
//! translucent strokes around it.

use std::time::Duration;

use egui::{accesskit::Role, vec2, Sense, Ui, WidgetInfo};

use super::geometry::{paint_mark, THETA_MAX};
use super::spinner::FRAME_MS;
use crate::components::loading::reduced_motion;
use crate::theme::tokens as t;

/// The halo's three translucent strokes: radii as fractions of the mark's
/// outer radius, and their (peak) alphas.
const HALO_RADII: [f32; 3] = [1.28, 1.42, 1.56];
const HALO_ALPHA: [f32; 3] = [0.16, 0.11, 0.06];

/// The breath's phase 0..1 at `t` (seconds), a smooth ping-pong over
/// `motion.glowMs`.
fn breath(t: f64) -> f32 {
    let t = t as f32;
    let period = t::MOTION_GLOW_MS as f32 / 1000.0;
    let phase = if t.is_finite() {
        t.rem_euclid(period) / period
    } else {
        0.0
    };
    0.5 - 0.5 * (2.0 * std::f32::consts::PI * phase).cos()
}

/// The idle mark: breathing scale and rotation, gold halo around it.
pub fn spiral_glow(ui: &mut Ui, size: f32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    response.widget_info(|| {
        WidgetInfo::labeled(
            Role::ProgressIndicator,
            ui.is_enabled(),
            "Loading".to_owned(),
        )
    });

    if reduced_motion(ui.ctx()) {
        // The plain static mark with its static halo; no repaint is asked.
        paint_halo(ui.painter(), rect.center(), size, 0.0);
        paint_mark(ui.painter(), rect.center(), size, 0.0, 1.0, THETA_MAX);
        return response;
    }

    let t = ui.ctx().input(|input| input.time);
    let phase = breath(t);
    // scale 0.94..1.02, rotation −4°..+4° (the issue's exact ranges).
    let scale = 0.94 + 0.08 * phase;
    let turn = (-4.0 + 8.0 * phase).to_radians();
    paint_halo(ui.painter(), rect.center(), size, phase);
    paint_mark(
        ui.painter(),
        rect.center(),
        size * scale,
        turn,
        1.0,
        THETA_MAX,
    );
    ui.ctx()
        .request_repaint_after(Duration::from_millis(FRAME_MS));
    response
}

/// A few widening translucent gold strokes around the mark: three rings at
/// `HALO_RADII` radii that widen with the breath (`phase`), their alphas
/// fading outward.
fn paint_halo(painter: &egui::Painter, center: egui::Pos2, size: f32, phase: f32) {
    let mark_radius = 0.5 * size;
    for (fraction, peak) in HALO_RADII.into_iter().zip(HALO_ALPHA) {
        let widen = 1.0 + 0.06 * phase;
        let alpha = peak * (0.8 + 0.2 * phase);
        painter.circle(
            center,
            mark_radius * fraction * widen,
            egui::Color32::TRANSPARENT,
            egui::Stroke::new(1.5, crate::components::tinted(t::GOLD_400, alpha)),
        );
    }
}

#[cfg(test)]
mod tests {
    use egui_kittest::kittest::{By, Queryable};
    use egui_kittest::Harness;

    use super::{breath, spiral_glow};
    use crate::components::loading::set_reduced_motion;

    /// The breath is a smooth ping-pong over `motion.glowMs`: 0 at rest,
    /// 1 halfway, 0 at the end.
    #[test]
    fn the_breath_ping_pongs() {
        assert!(breath(0.0) < 1e-4);
        assert!((breath(1.2) - 1.0).abs() < 1e-3);
        assert!(breath(2.4) < 1e-4);
        // Monotone on the way out, on the way back: the phase never jumps.
        for slice in 1..24 {
            let t = slice as f64 * 0.05;
            assert!(breath(t) >= breath(t - 0.05));
        }
    }

    /// Reduced motion paints the plain mark and its static halo, and asks
    /// for no repaint.
    #[test]
    fn reduced_motion_holds_still() {
        let mut harness = Harness::builder()
            .with_size(egui::vec2(120.0, 120.0))
            .build_ui(|ui| {
                set_reduced_motion(ui.ctx(), true);
                let _ = spiral_glow(ui, 96.0);
            });
        harness.input_mut().time = Some(0.0);
        harness.step();
        harness.input_mut().time = Some(1.1);
        harness.step();
        let delay = crate::components::loading::soonest_repaint(harness.output());
        assert!(delay >= std::time::Duration::from_secs(1));
    }

    /// The glow names itself "Loading" in the tree.
    #[test]
    fn the_glow_names_itself_loading() {
        let mut harness = Harness::builder()
            .with_size(egui::vec2(120.0, 120.0))
            .build_ui(|ui| {
                let _ = spiral_glow(ui, 96.0);
            });
        harness.run();
        assert_eq!(harness.query_all(By::new().label("Loading")).count(), 1);
    }
}
