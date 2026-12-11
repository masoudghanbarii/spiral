//! spiral-app::components::loading::progress — the determinate work bar
//! (issue #49): the component kit's [`crate::components::progress_bar`] with
//! a 24 px spinner riding its leading edge and the percentage beside it in
//! mono (`font.mono` through the theme). Reduced motion rides the static
//! mark, and asks for no repaint.

use std::time::Duration;

use egui::{accesskit::Role, pos2, vec2, Align2, Sense, TextStyle, Ui, UiBuilder, WidgetInfo};

use super::geometry::{paint_mark, THETA_MAX};
use super::spinner::{spin_angle, FRAME_MS};
use crate::components::loading::reduced_motion;
use crate::theme::tokens as t;

/// The rider's size: the issue's 24 px spinner.
const RIDER_SIZE: f32 = 24.0;

/// The percentage column's width (mono 13 px, up to "100%").
const PERCENT_WIDTH: f32 = 34.0;

/// The gap between the track and the percentage column.
const PERCENT_GAP: f32 = 6.0;

/// The determinate bar: the kit's 6 px gradient track with a 24 px mark
/// spinning at the fill's leading edge, the percentage in mono at the right.
pub fn spiral_progress_bar(ui: &mut Ui, fraction: f32) -> egui::Response {
    let (row, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), RIDER_SIZE), Sense::hover());

    // Not-a-number would poison the paint — a NaN fraction reads as 0,
    // like the kit's bar does.
    let fraction = match fraction.is_finite() {
        true => fraction.clamp(0.0, 1.0),
        false => 0.0,
    };
    response.widget_info(|| {
        WidgetInfo::labeled(
            Role::ProgressIndicator,
            ui.is_enabled(),
            format!("Loading {:.0}%", fraction * 100.0),
        )
    });

    // The track: the row minus the percentage column.
    let track = egui::Rect::from_min_max(
        pos2(row.left(), row.center().y - 3.0),
        pos2(
            row.right() - PERCENT_WIDTH - PERCENT_GAP,
            row.center().y + 3.0,
        ),
    );

    // The kit's own bar, laid out inside the track — the issue says the
    // component kit's bar, not a lookalike.
    let mut child = ui.new_child(UiBuilder::new().max_rect(track));
    crate::components::progress_bar(&mut child, Some(fraction));

    // The 24 px mark riding the leading edge, clamped to the track.
    let rider_x = (track.left() + track.width() * fraction).clamp(
        track.left() + 0.5 * RIDER_SIZE,
        track.right() - 0.5 * RIDER_SIZE,
    );
    if reduced_motion(ui.ctx()) {
        paint_mark(
            ui.painter(),
            pos2(rider_x, row.center().y),
            RIDER_SIZE,
            0.0,
            1.0,
            THETA_MAX,
        );
    } else {
        let angle = spin_angle(ui.ctx().input(|input| input.time)).to_radians();
        paint_mark(
            ui.painter(),
            pos2(rider_x, row.center().y),
            RIDER_SIZE,
            angle,
            1.0,
            THETA_MAX,
        );
        ui.ctx()
            .request_repaint_after(Duration::from_millis(FRAME_MS));
    }

    // The percentage in mono, right of the track.
    ui.painter().text(
        pos2(row.right(), row.center().y),
        Align2::RIGHT_CENTER,
        format!("{:.0}%", fraction * 100.0),
        TextStyle::Monospace.resolve(ui.style()),
        t::TEXT_SOFT,
    );
    response
}

#[cfg(test)]
mod tests {
    use egui_kittest::kittest::{By, Queryable};
    use egui_kittest::Harness;

    use super::spiral_progress_bar;
    use crate::components::loading::set_reduced_motion;

    /// The percentage follows the fraction: 37% reads "Loading 37%".
    #[test]
    fn the_percent_follower_counts() {
        for (percent, label) in [
            (0.0, "Loading 0%"),
            (0.37, "Loading 37%"),
            (1.0, "Loading 100%"),
        ] {
            let mut harness = Harness::builder()
                .with_size(egui::vec2(300.0, 40.0))
                .allow_missing_glyphs()
                .build_ui(move |ui| {
                    let _ = spiral_progress_bar(ui, percent);
                });
            harness.run();
            assert_eq!(harness.query_all(By::new().label(label)).count(), 1);
        }
    }

    /// Reduced motion: the rider is the static mark, and the bar asks for
    /// no repaint.
    #[test]
    fn reduced_motion_holds_the_rider_still() {
        let mut harness = Harness::builder()
            .with_size(egui::vec2(300.0, 40.0))
            .build_ui(|ui| {
                set_reduced_motion(ui.ctx(), true);
                let _ = spiral_progress_bar(ui, 0.4);
            });
        harness.run();
        let delay = crate::components::loading::soonest_repaint(harness.output());
        assert!(delay >= std::time::Duration::from_secs(1));
    }
}
