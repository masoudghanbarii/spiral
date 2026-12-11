//! spiral-app::components::loading::geometry — the Spiral mark of issue #46
//! as paint: the logarithmic spiral `r = 5·e^(0.19·θ)` for `θ ∈ [0, 5π]`
//! (about 2.5 turns), sampled as a polyline (the issue #49 rule: use the
//! formula, never the PNG), rounded caps, the stroke about 7% of the mark's
//! width. The mark's own space spans a circle of radius
//! [`outer_radius`] ≈ 98.9 around its core, so painting at `size` maps
//! `size / (2·outer_radius)` and the circle always stays inside the square
//! while it turns.

use egui::{pos2, Color32, Painter, Pos2, Stroke};

/// The white of the mark (`color.text`, the nearly-white text token): the
/// logo is a white mark on dark, and the theme owns all colours.
fn mark_color(alpha: f32) -> Color32 {
    crate::components::tinted(crate::theme::tokens::TEXT, alpha)
}

/// The spiral's innermost radius (the core): issue #49's `r = 5·e^(0.19·θ)`.
pub(crate) const SPIRAL_RADIUS0: f32 = 5.0;

/// The spiral's growth rate: issue #49's `r = 5·e^(0.19·θ)`.
pub(crate) const SPIRAL_GROWTH: f32 = 0.19;

/// `5·π` — 2.5 turns (`5π / 2π`), the issue's `θ` range.
pub(crate) const THETA_MAX: f32 = 5.0 * std::f32::consts::PI;

/// The stroke's width as a fraction of the mark's width: "about 7%".
pub(crate) const STROKE_FRACTION: f32 = 0.07;

/// Polyline samples per full mark (≈ 2.5 turns): one every ≈ 0.12 rad,
/// smooth to the eye and cheap to tessellate.
pub(crate) const MARK_SAMPLES: usize = 128;

/// `r(θ) = 5·e^(0.19·θ)`, the issue's exact radius.
#[must_use]
pub(crate) fn spiral_radius(theta: f32) -> f32 {
    debug_assert!(theta.is_finite() && theta >= 0.0);
    SPIRAL_RADIUS0 * (SPIRAL_GROWTH * theta).exp()
}

/// The mark's outer radius: `r` at the tip (`θ = 5π`).
#[must_use]
pub(crate) fn outer_radius() -> f32 {
    spiral_radius(THETA_MAX)
}

/// Paint the Spiral mark.
///
/// * `center`  — the mark's core (the spiral's origin), where it turns about.
/// * `size`    — the mark's width; the spiral fills a circle half that
///   diameter inside it, `2·outer_radius·scale = size`.
/// * `turn`    — the rotation in radians about `center`.
/// * `alpha`   — the stroke's opacity, 0..1.
/// * `theta`   — how much of the spiral is painted, 0..=[`THETA_MAX`] (the
///   angular wipe of the reveal; [`THETA_MAX`] paints the whole mark).
///
/// egui strokes end flat, so the two ends get their round caps as tiny
/// filled circles — the mark's round caps, not an approximation it has to
/// explain.
pub(crate) fn paint_mark(
    painter: &Painter,
    center: Pos2,
    size: f32,
    turn: f32,
    alpha: f32,
    theta: f32,
) {
    let alpha = alpha.clamp(0.0, 1.0);
    if !size.is_finite() || size <= 0.0 || alpha <= 0.0 {
        return;
    }
    let theta = if theta.is_finite() {
        theta.clamp(0.0, THETA_MAX)
    } else {
        0.0
    };
    let fraction = theta / THETA_MAX;
    if fraction <= 0.0 {
        return;
    }

    let scale = size / (2.0 * outer_radius());
    let width = STROKE_FRACTION * size;
    let color = mark_color(alpha);
    let samples = ((MARK_SAMPLES as f32 * fraction).ceil() as usize).max(2);
    let step = theta / samples as f32;

    let mut points = Vec::with_capacity(samples + 1);
    for index in 0..=samples {
        let angle = step * index as f32;
        let radius = spiral_radius(angle);
        let (sine, cosine) = (angle + turn).sin_cos();
        points.push(pos2(
            center.x + scale * radius * cosine,
            center.y + scale * radius * sine,
        ));
    }
    painter.line(points.clone(), Stroke::new(width, color));
    // The round caps: a disc at each end of the stroke.
    painter.circle(points[0], 0.5 * width, color, Stroke::NONE);
    painter.circle(points[samples], 0.5 * width, color, Stroke::NONE);
}

#[cfg(test)]
mod tests {
    use super::{outer_radius, spiral_radius, THETA_MAX};

    /// The issue's geometry: 2.5 turns, `r = 5·e^(0.19·θ)`, so the tip sits
    /// at `5·e^(0.19·5π)`.
    #[test]
    fn the_mark_is_the_issue_spiral() {
        assert!((5.0 * std::f32::consts::PI - THETA_MAX).abs() < 1e-4);
        let expected = 5.0 * (0.19 * THETA_MAX).exp();
        assert!((outer_radius() - expected).abs() < 1e-3);
        assert_eq!(spiral_radius(0.0), 5.0);
        // Monotone growth, as a logarithmic spiral grows.
        assert!(spiral_radius(1.0) < spiral_radius(2.0));
    }
}
