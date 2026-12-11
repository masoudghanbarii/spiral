//! spiral-app::components::progress_bar — the 6px progress track
//! (issue #48): a surface3 track, the fill a `gold500`→`gold300`
//! gradient painted through a [`egui::Mesh`] (the issue asks for the
//! mesh, not a flat fill), `Some(fraction)` determinate, `None`
//! indeterminate — a 30%-wide shuttle sweeping the track over 1.5s.
//!
//! The only clock is `ctx.input(|i| i.time)` (ADR-0001 D15): no timer,
//! no thread. The 1.5s ride and the 30% shuttle have no motion token
//! (the tokens' spinner is 1600ms), so the issue's numbers stand.

use crate::theme::tokens as t;
use egui::{pos2, vec2, CornerRadius, Sense, Ui};

/// The issue's exact component.
pub fn progress_bar(ui: &mut Ui, fraction: Option<f32>) -> egui::Response {
    let (track, response) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), Sense::hover());
    let painter = ui.painter();
    // The track, a pill: radius half its 6px height.
    painter.rect_filled(track, CornerRadius::same(3), t::SURFACE_3);

    // The fill's left and right edges: determinate clamps the fraction;
    // indeterminate rides the shuttle. `(x / 1.5) % 2` folds the clock
    // into a 1.5s out-and-back (0..2, folded to 0..1).
    let (from_x, to_x) = match fraction {
        Some(fraction) => {
            // Not-a-number would poison the mesh — a NaN fraction
            // paints nothing (a zero-width fill) instead.
            let fraction = fraction.clamp(0.0, 1.0);
            let fill = if fraction.is_finite() { fraction } else { 0.0 };
            (track.left(), track.left() + track.width() * fill)
        }
        None => {
            let time = ui.ctx().input(|input| input.time) as f32;
            let phase = (time / 1.5) % 2.0;
            let folded = if phase < 1.0 { phase } else { 2.0 - phase };
            let shuttle = track.width() * 0.3;
            let from = track.left() + (track.width() - shuttle) * folded;
            (from, from + shuttle)
        }
    };
    // The gradient: four vertices, two triangles — gold500 at the left
    // edge to gold300 at the right edge, the issue's fill painted
    // through the Mesh (so hosts can read the gradient off the shapes).
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(pos2(from_x, track.top()), t::GOLD_500);
    mesh.colored_vertex(pos2(from_x, track.bottom()), t::GOLD_500);
    mesh.colored_vertex(pos2(to_x, track.top()), t::GOLD_300);
    mesh.colored_vertex(pos2(to_x, track.bottom()), t::GOLD_300);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(1, 3, 2);
    painter.add(mesh);
    response
}
