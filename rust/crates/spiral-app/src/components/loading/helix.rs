//! spiral-app::components::loading::helix — the long-job loader (issue #49):
//! the top-down mark that is secretly a helix, unfolding on a 9 s loop
//! (`motion.helixLoopMs`).
//!
//! The phases, all read from `ctx.input(|i| i.time)` through the pure
//! [`helix_state`]:
//!
//! * **0–3 s** — the top-down spiral spinning, accelerating
//!   (`angle = 0.08·t²` turns), then constant speed (0.48 turns/s).
//! * **3–5.2 s** — an ease-in-out camera tilt to 62° while the curve lifts:
//!   `z = lift·210·(θ / 5π)`.
//! * **5.2–8 s** — a bright marker rides the coil from core to tip while a
//!   progress bar below fills 0–100%.
//! * **8–9 s** — fade, then repeat.
//!
//! The projection: `x = r·cos(θ+w)`, `y = r·sin(θ+w)`, then
//! `screenY = y·cos(tilt) − z·sin(tilt)` and `depth = y·sin(tilt) + z·cos(tilt)`;
//! each segment's opacity follows its depth so the far side is dimmer. A
//! floor ellipse and a dashed axis line fade in with the lift. A uniform
//! scale (part of [`HelixState`]) keeps every projected point inside the
//! ±115 × ±150 box about the center for all t.
//!
//! No I/O, no images, no new crate: the coil is the mark's own formula
//! ([`spiral_radius`](crate::components::loading::geometry)) seen in
//! perspective.

use std::time::Duration;

use egui::{accesskit::Role, pos2, vec2, Color32, Mesh, Pos2, Rect, Sense, Ui, WidgetInfo};

use super::geometry::{outer_radius, spiral_radius, STROKE_FRACTION, THETA_MAX};
use super::spinner::FRAME_MS;
use crate::components::loading::reduced_motion;
use crate::theme::tokens as t;

/// The spin's acceleration: `angle = 0.08·t²` turns over the first 3 s.
const SPIN_ACCEL: f32 = 0.08;

/// Phase boundaries (seconds): 3, 5.2 and 8, inside a 9 s loop (the
/// issue's phases; the loop is `motion.helixLoopMs`).
pub(crate) const SPIN_END_S: f32 = 3.0;
pub(crate) const TILT_END_S: f32 = 5.2;
pub(crate) const MARKER_END_S: f32 = 8.0;
pub(crate) const LOOP_S: f32 = t::MOTION_HELIX_LOOP_MS as f32 / 1000.0;

/// The camera tilt's maximum: 62°.
const TILT_DEG: f32 = 62.0;

/// The curve's lift: `z` climbs to this height (in mark units) at the tip.
const LIFT_Z: f32 = 210.0;

/// The containment box's half-width and half-height about the center.
pub(crate) const BOX_X: f32 = 115.0;
pub(crate) const BOX_Y: f32 = 150.0;

/// One loop instant's camera and rider: what the pure [`helix_state`]
/// returns and what the loader projects from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HelixState {
    /// The spin's accumulation in turns since the loop began: `0.08·t²`
    /// through the first 3 s, then a constant 0.48 turns/s.
    pub spin: f32,
    /// The camera tilt in degrees, 0..62, eased over 3–5.2 s.
    pub tilt: f32,
    /// The curve's lift, 0..1, riding the tilt's same ease over 3–5.2 s.
    pub lift: f32,
    /// The marker's progress 0..1 from core to tip, eased over 5.2–8 s (and
    /// 1 while the loop fades).
    pub marker: f32,
    /// The global opacity, 1 until 8 s, then down to 0 at 9 s.
    pub fade: f32,
    /// The uniform view scale that keeps every projected point inside the
    /// ±[`BOX_X`] × ±[`BOX_Y`] box about the center for all t: the camera
    /// pulls back as the tilt rises.
    pub scale: f32,
}

/// One loop instant: spin, tilt, lift, marker, fade and the fitting scale.
///
/// `t` is seconds from `ctx.input(|i| i.time)`; the loop wraps every
/// [`LOOP_S`] (9 s).
#[must_use]
pub fn helix_state(t: f64) -> HelixState {
    let t = t as f32;
    let cycle = if t.is_finite() {
        t.rem_euclid(LOOP_S)
    } else {
        0.0
    };

    // 0–3 s: `angle = 0.08·t²` turns; after: constant speed, the value the
    // acceleration reached (0.08·3² = 0.72 turns, speed 0.48 turns/s).
    let spin = if cycle <= SPIN_END_S {
        SPIN_ACCEL * cycle * cycle
    } else {
        let end = SPIN_ACCEL * SPIN_END_S * SPIN_END_S;
        let speed = 2.0 * SPIN_ACCEL * SPIN_END_S;
        end + speed * (cycle - SPIN_END_S)
    };

    // 3–5.2 s: the camera's tilt and the curve's lift, one ease-in-out.
    let progress = ((cycle - SPIN_END_S) / (TILT_END_S - SPIN_END_S)).clamp(0.0, 1.0);
    let eased = progress * progress * (3.0 - 2.0 * progress);
    let tilt = TILT_DEG * eased;
    let lift = eased;

    // 5.2–8 s: the marker rides core → tip on the same smooth curve.
    let ride = ((cycle - TILT_END_S) / (MARKER_END_S - TILT_END_S)).clamp(0.0, 1.0);
    let marker = ride * ride * (3.0 - 2.0 * ride);

    // 8–9 s: the fade, then the loop wraps to a fresh cycle.
    let fade = 1.0 - ((cycle - MARKER_END_S) / (LOOP_S - MARKER_END_S)).clamp(0.0, 1.0);

    // The fitting scale: width is tilt-free (|x| ≤ outer_radius), height
    // grows with the tilt (|screenY| ≤ outer_radius·cos + 210·sin, its
    // maximum at the tip); the scale is the smaller fit, so the whole
    // projected coil stays in the ±115 × ±150 box for every t and spin.
    let tilt_rad = tilt.to_radians();
    let height = outer_radius() * tilt_rad.cos() + LIFT_Z * tilt_rad.sin();
    let scale = (BOX_X / outer_radius()).min(BOX_Y / height);

    HelixState {
        spin,
        tilt,
        lift,
        marker,
        fade,
        scale,
    }
}

/// Project one point of the coil: the issue's projection, scaled by
/// [`HelixState::scale`], as a screen position (relative to the coil's
/// center) and a depth for the dimming.
pub(crate) fn project(theta: f32, state: HelixState) -> (Pos2, f32) {
    let radius = spiral_radius(theta);
    let (sine, cosine) = (theta + state.spin * std::f32::consts::TAU).sin_cos();
    let x = radius * cosine;
    let y = radius * sine;
    let z = state.lift * LIFT_Z * (theta / THETA_MAX);
    let tilt = state.tilt.to_radians();
    let screen_y = y * tilt.cos() - z * tilt.sin();
    let depth = y * tilt.sin() + z * tilt.cos();
    (pos2(x * state.scale, screen_y * state.scale), depth)
}

/// The helix loader: the full 9 s loop in a 240 × 314 allocation (the
/// ±115 × ±150 coil box plus the progress bar), labeled "Loading".
pub fn helix_loader(ui: &mut Ui) -> egui::Response {
    let size = vec2(2.0 * BOX_X + 10.0, 2.0 * BOX_Y + 8.0 + 6.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    response.widget_info(|| {
        WidgetInfo::labeled(
            Role::ProgressIndicator,
            ui.is_enabled(),
            "Loading".to_owned(),
        )
    });

    if reduced_motion(ui.ctx()) {
        // The settled coil: tilted, the marker done and the bar complete,
        // static — no repaint is ever asked for.
        paint_helix(ui.painter(), rect, helix_state(MARKER_END_S as f64));
        return response;
    }

    let time = ui.ctx().input(|input| input.time);
    paint_helix(ui.painter(), rect, helix_state(time));
    ui.ctx()
        .request_repaint_after(Duration::from_millis(FRAME_MS));
    response
}

/// Paint one loop instant inside `rect`: coil, marker, floor, axis, bar.
fn paint_helix(painter: &egui::Painter, rect: Rect, state: HelixState) {
    let center = pos2(rect.center().x, rect.min.y + BOX_Y);
    let stroke = STROKE_FRACTION * 2.0 * outer_radius() * state.scale;
    let fade = state.fade.clamp(0.0, 1.0);
    if fade <= 0.0 {
        return;
    }

    // The floor ellipse, fading in with the lift: the ground the coil
    // climbs from, drawn on the mark's z = 0 plane at 95% of its radius.
    let floor_radius = 0.95 * outer_radius() * state.scale;
    let tilt = state.tilt.to_radians();
    let mut ellipse = Vec::with_capacity(49);
    for step in 0..=48 {
        let angle = std::f32::consts::TAU * step as f32 / 48.0;
        let (sine, cosine) = angle.sin_cos();
        ellipse.push(pos2(
            center.x + floor_radius * cosine,
            center.y + floor_radius * sine * tilt.cos(),
        ));
    }
    painter.line(
        ellipse,
        egui::Stroke::new(
            1.0,
            crate::components::tinted(t::GOLD_600, 0.3 * state.lift * fade),
        ),
    );

    // The dashed axis line, fading in with the lift: the core's rotation
    // axis, from the floor up to the lifted tip.
    let axis_height = LIFT_Z * tilt.sin() * state.scale;
    for index in 0..8 {
        let step = axis_height / 8.0;
        let top = center.y - (index + 1) as f32 * step;
        if index % 2 == 0 {
            painter.line_segment(
                [
                    pos2(center.x, center.y - index as f32 * step),
                    pos2(center.x, top),
                ],
                egui::Stroke::new(
                    1.0,
                    crate::components::tinted(t::TEXT_SOFT, 0.4 * state.lift * fade),
                ),
            );
        }
    }

    // The coil: the mark's formula projected, one segment at a time, each
    // segment's opacity from its depth — the far side dimmer.
    let samples = 128;
    let mut points: Vec<(Pos2, f32)> = Vec::with_capacity(samples + 1);
    for step in 0..=samples {
        let theta = THETA_MAX * step as f32 / samples as f32;
        let (screen, depth) = project(theta, state);
        points.push((pos2(center.x + screen.x, center.y + screen.y), depth));
    }
    let depth_min = points
        .iter()
        .map(|&(_, depth)| depth)
        .fold(f32::MAX, f32::min);
    let depth_max = points
        .iter()
        .map(|&(_, depth)| depth)
        .fold(f32::MIN, f32::max);
    let span = (depth_max - depth_min).max(1e-6);
    for window in points.windows(2) {
        let midpoint = 0.5 * (window[0].1 + window[1].1);
        let norm = (midpoint - depth_min) / span;
        let alpha = fade * (0.25 + 0.75 * norm);
        painter.line_segment(
            [window[0].0, window[1].0],
            egui::Stroke::new(stroke, crate::components::tinted(t::TEXT, alpha)),
        );
    }

    // The bright marker riding the coil, from core to tip.
    if state.marker > 0.0 {
        let (screen, _) = project(state.marker * THETA_MAX, state);
        let at = pos2(center.x + screen.x, center.y + screen.y);
        painter.circle(
            at,
            0.5 * stroke + 4.0,
            Color32::TRANSPARENT,
            egui::Stroke::new(1.5, crate::components::tinted(t::GOLD_400, 0.5 * fade)),
        );
        painter.circle_filled(
            at,
            0.5 * stroke + 1.0,
            crate::components::tinted(t::GOLD_300, fade),
        );
    }

    // The progress bar below, filling 0–100% while the marker rides (and
    // holding 100% while the loop fades): the kit bar's own mesh, drawn
    // with the fade's alpha — the kit bar carries no opacity, this loop
    // does.
    if state.marker > 0.0 {
        let fraction = state.marker.clamp(0.0, 1.0);
        let track = Rect::from_min_max(
            pos2(rect.center().x - 100.0, rect.bottom() - 6.0),
            pos2(rect.center().x + 100.0, rect.bottom()),
        );
        painter.rect_filled(
            track,
            egui::CornerRadius::same(3),
            crate::components::tinted(t::SURFACE_3, fade),
        );
        let fill = track.min.x + (track.max.x - track.min.x) * fraction;
        let mut mesh = Mesh::default();
        mesh.colored_vertex(track.min, crate::components::tinted(t::GOLD_500, fade));
        mesh.colored_vertex(
            pos2(track.min.x, track.max.y),
            crate::components::tinted(t::GOLD_500, fade),
        );
        mesh.colored_vertex(
            pos2(fill, track.min.y),
            crate::components::tinted(t::GOLD_300, fade),
        );
        mesh.colored_vertex(
            pos2(fill, track.max.y),
            crate::components::tinted(t::GOLD_300, fade),
        );
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(1, 3, 2);
        painter.add(mesh);
    }
}

#[cfg(test)]
mod tests {
    use super::{helix_state, project, HelixState, BOX_X, BOX_Y, LOOP_S};

    /// The phase boundaries: nothing changes at 3 s and 5.2 s before their
    /// time, the tilt and lift start at 3 s and complete at 5.2 s, the
    /// marker runs 5.2–8 s and the fade 8–9 s.
    #[test]
    fn the_phases_start_and_end_where_the_issue_says() {
        // Spin phase: the camera still top-down.
        let before = helix_state(2.9);
        let at = helix_state(3.0);
        assert!((at.spin - before.spin) > 0.0);
        assert_eq!(at.tilt, 0.0);
        assert_eq!(at.lift, 0.0);

        // Lift phase: the camera at rest at 62° exactly after 5.2 s.
        let lifted = helix_state(5.2);
        assert!((lifted.tilt - 62.0).abs() < 1e-3);
        assert_eq!(lifted.lift, 1.0);
        assert_eq!(lifted.marker, 0.0);

        // Ride phase: the marker done at 8 s, the fade just starting.
        let ridden = helix_state(8.0);
        assert_eq!(ridden.marker, 1.0);
        assert_eq!(ridden.fade, 1.0);
        let fading = helix_state(8.5);
        assert!((fading.fade - 0.5).abs() < 1e-4, "8.5 s fades half out");

        // Wrap: 9 s is a fresh cycle, exactly the state 0 s paints.
        assert_eq!(helix_state(LOOP_S as f64), helix_state(0.0));
    }

    /// The spin accelerates to 3 s (0.08·t² turns) and is constant speed
    /// after — monotone, and equal steps after the boundary.
    #[test]
    fn the_spin_accelerates_then_cruises() {
        let thirds = [1.0, 2.0, 3.0].map(|t| helix_state(t).spin - helix_state(t - 1.0).spin);
        assert!(thirds[2] > thirds[1] && thirds[1] > thirds[0]);
        assert!((helix_state(3.0).spin - 0.72).abs() < 1e-3);
        assert!((helix_state(4.0).spin - helix_state(3.0).spin - 0.48).abs() < 1e-3);
        assert!((helix_state(5.0).spin - helix_state(4.0).spin - 0.48).abs() < 1e-3);
    }

    /// The containment: every projected point on the coil, for every
    /// instant of the loop, stays inside the ±115 × ±150 box about the
    /// center — the acceptance's 2·115 by 2·150 box.
    #[test]
    fn every_projected_point_stays_in_the_box() {
        for frame in 0..=180 {
            let t = frame as f64 * (LOOP_S as f64) / 180.0;
            let state = helix_state(t);
            for step in 0..=128 {
                let theta = super::THETA_MAX * step as f32 / 128.0;
                let (screen, _) = project(theta, state);
                assert!(
                    screen.x.abs() <= BOX_X + 1e-2 && screen.y.abs() <= BOX_Y + 1e-2,
                    "t = {t:.2}, theta step {step}: ({:.2}, {:.2})",
                    screen.x,
                    screen.y
                );
            }
        }
    }

    /// The fade never dips below 0 or above 1, and the marker eases from
    /// 0 to 1 through the ride.
    #[test]
    fn the_rider_and_fade_stay_in_range() {
        for frame in 0..=90 {
            let t = frame as f64 * (LOOP_S as f64) / 90.0;
            let HelixState { marker, fade, .. } = helix_state(t);
            assert!((0.0..=1.0).contains(&marker), "marker {marker} at {t}");
            assert!((0.0..=1.0).contains(&fade), "fade {fade} at {t}");
        }
        assert!(
            (helix_state(6.6).marker - 0.5).abs() < 1e-3,
            "the ride's midpoint"
        );
    }
}
