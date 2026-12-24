//! Headless component-kit tests (issue #48) over the `--gallery` page:
//! an `egui_kittest` harness paints `spiral_app::components::gallery_ui`
//! against a `GalleryState` and queries the resulting accessibility
//! tree, exactly like `ui_tests` query the shell. Every component must
//! be reachable by its label, clickable, keyboard-focusable with a
//! visible ring, and every text/background pair the kit paints must
//! clear 4.5:1. No GPU, no window: the paint is the world.

use egui::Color32;
use egui_kittest::kittest::{By, Queryable};
use egui_kittest::Harness;

use spiral_app::components::{gallery_ui, GalleryState};
use spiral_app::theme::state_color;
use spiral_app::theme::tokens as t;
use spiral_core::state::ItemState;

/// Paint the gallery exactly the way `--gallery` does, on a canvas tall
/// enough for the whole page (the page scrolls nothing, so everything
/// must fit — anything below the fold would be culled from the tree).
fn gallery(state: GalleryState) -> Harness<'static, GalleryState> {
    Harness::builder()
        .with_size(egui::vec2(1100.0, 2400.0))
        .allow_missing_glyphs()
        .build_ui_state(|ui, state: &mut GalleryState| gallery_ui(ui, state), state)
}

/// The four buttons count their clicks in one caption.
#[test]
fn the_buttons_count_their_clicks() {
    let mut harness = gallery(GalleryState::default());
    harness.get_by_label("Primary").click();
    harness.get_by_label("Secondary").click();
    harness.get_by_label("Ghost").click();
    harness.get_by_label("Danger").click();
    harness.run();
    harness.get_by_label_contains("Primary clicks: 1");
    harness.get_by_label_contains("Danger clicks: 1");
}

/// A disabled button is painted as disabled and does not click.
#[test]
fn a_disabled_button_does_not_click() {
    let mut harness = gallery(GalleryState::default());
    harness.get_by_label("Primary disabled").click();
    harness.run();
    // Still zero: the disabled surface swallowed the pointer.
    harness.get_by_label_contains("Primary clicks: 0");
}

/// The segmented control reports the segment the pointer picked.
#[test]
fn the_segemented_control_reports_its_pick() {
    let mut harness = gallery(GalleryState::default());
    harness.get_by_label("Work").click();
    harness.run();
    harness.get_by_label_contains("Segmented readout: Work");
}

/// A toggle flips its caller's bool on a click, and a checkbox checks.
#[test]
fn a_toggle_flips_and_a_checkbox_checks() {
    let mut harness = gallery(GalleryState::default());
    // The gallery's first toggle starts on, like a real fleet setting.
    harness.get_by_label_contains("Sync agents: on");
    harness.get_by_label("Sync agents").click();
    harness.run();
    harness.get_by_label_contains("Sync agents: off");
    harness.get_by_label("Include logs").click();
    harness.run();
    harness.get_by_label_contains("Include logs: on");
}

/// A list row selects on a click; the caption follows.
#[test]
fn a_list_row_selects_on_a_click() {
    let mut harness = gallery(GalleryState::default());
    harness
        .get_by_label("spiral#62 publish the release")
        .click();
    harness.run();
    harness.get_by_label_contains("List row readout: spiral#62");
}

/// The dialog opens on its button and closes on Confirm.
#[test]
fn the_dialog_opens_and_closes() {
    let mut harness = gallery(GalleryState::default());
    assert!(
        harness
            .query_all(By::new().label_contains("Close the run?"))
            .count()
            == 0
    );
    harness.get_by_label("Open dialog").click();
    harness.run();
    assert!(
        harness
            .query_all(By::new().label_contains("Confirm"))
            .count()
            > 0
    );
    harness.get_by_label("Confirm").click();
    harness.run();
    assert!(
        harness
            .query_all(By::new().label_contains("Confirm"))
            .count()
            == 0
    );
}

/// The toast appears on its button and dismisses on Dismiss.
#[test]
fn the_toast_appears_and_dismisses() {
    let mut harness = gallery(GalleryState::default());
    assert!(
        harness
            .query_all(By::new().label_contains("The release is live."))
            .count()
            == 0
    );
    harness.get_by_label("Show toast").click();
    harness.run();
    assert!(
        harness
            .query_all(By::new().label_contains("Dismiss"))
            .count()
            > 0
    );
    harness.get_by_label("Dismiss").click();
    harness.run();
    assert!(
        harness
            .query_all(By::new().label_contains("Dismiss"))
            .count()
            == 0
    );
}

/// Keyboard focus lands on the first button with one Tab, and Space
/// activates the focused button: no mouse, one click.
#[test]
fn keyboard_focus_lands_and_space_clicks() {
    let mut harness = gallery(GalleryState::default());
    harness.key_press(egui::Key::Tab);
    harness.run();
    assert!(harness.get_by_label("Primary").is_focused());
    harness.key_press(egui::Key::Space);
    harness.run();
    harness.get_by_label_contains("Primary clicks: 1");
}

/// The focused button paints its own 3px gold focus ring just outside
/// its rect — the control's own ring, not the shell's. The gallery also
/// paints static focus previews (which ring their own, different rects),
/// so the check keeps to a neighborhood of the focused control.
#[test]
fn focus_paints_the_ring_on_the_control() {
    let mut harness = gallery(GalleryState::default());
    harness.key_press(egui::Key::Tab);
    harness.run();
    let node = harness.get_by_label("Primary");
    let rect = node.rect();
    let rings: Vec<egui::Rect> = harness
        .output()
        .shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            egui::Shape::Rect(rect_shape)
                if rect_shape.stroke.color == t::GOLD_FOCUS_RING
                    && rect_shape.stroke.width >= 3.0
                    && rect_shape.rect.center().distance(rect.center()) < 100.0 =>
            {
                Some(rect_shape.rect)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        rings.len(),
        1,
        "exactly one gold focus ring around the focused button (issue #48) — got {rings:?}"
    );
    // The ring hugs the button from the outside: it hangs at least
    // FOCUS_OUTLINE_WIDTH (1.5px) off every edge and no more than the
    // 3px ring stroke can reach, so it is this button's ring and
    // nothing else's.
    assert!(rings[0].min.x <= rect.min.x - 1.0 && rings[0].min.y <= rect.min.y - 1.0);
    assert!(rings[0].max.x >= rect.max.x + 1.0 && rings[0].max.y >= rect.max.y + 1.0);
    assert!(rings[0].width() <= rect.width() + 8.0 && rings[0].height() <= rect.height() + 8.0);
}

/// Every component is reachable by its label (the issue's acceptance:
/// "kittest tests find each component by label") — one sweep.
#[test]
fn every_component_is_reachable_by_label() {
    let harness = gallery(GalleryState::default());
    for label in [
        "Primary",
        "Secondary",
        "Ghost",
        "Danger",
        "Primary hover",
        "Primary pressed",
        "Primary disabled",
        "Secondary hover",
        "Secondary pressed",
        "Secondary disabled",
        "Ghost hover",
        "Ghost pressed",
        "Ghost disabled",
        "Danger hover",
        "Danger pressed",
        "Danger disabled",
        "Primary focus",
        "Secondary focus",
        "Ghost focus",
        "Danger focus",
        "Active run",
        "Muted run",
        "Failed run",
        "Seen",
        "Queued",
        "Building",
        "Verifying",
        "Merged",
        "Released",
        "Live",
        "Closed",
        "Answered",
        "Failed",
        "Parked",
        "RolledBack",
        "Plan",
        "Work",
        "Review",
        "spiral#61 cut the release",
        "spiral#62 publish the release",
        "spiral#63 retire the flag",
        "⌘K",
        "Enter",
        "Sync agents",
        "Auto retry",
        "Include logs",
        "Archive runs",
        "Open dialog",
        "Show toast",
        "Progress Indeterminate",
    ] {
        harness.get_by_label(label);
    }
}

/// The progress bars paint exactly five gradient meshes: the kit's three
/// determinate bars and the indeterminate shuttle (issue #48), plus the
/// loading section's ridden determinate bar (issue #49); the determinate
/// bars hold still and the shuttle sweeps as `ctx.input(time)` moves,
/// with not a clock in the kit (ADR-0001 D15).
#[test]
fn progress_paints_four_meshes_and_the_shuttle_sweeps() {
    let mut harness = gallery(GalleryState::default());
    let edges = |harness: &Harness<'static, GalleryState>| {
        let mut lefts: Vec<f32> = Vec::new();
        for clipped in &harness.output().shapes {
            if let egui::Shape::Mesh(mesh) = &clipped.shape {
                lefts.push(mesh.vertices[0].pos.x);
            }
        }
        (
            *lefts.first().expect("the determinate bars paint first"),
            *lefts
                .get(3)
                .expect("the indeterminate shuttle paints fourth"),
            lefts.len(),
        )
    };
    let (determinate, shuttle, count) = edges(&harness);
    assert_eq!(
        count, 5,
        "one gradient mesh per bar: 25/50/75, the shuttle, then the loading rider"
    );
    let mut shuttles = vec![shuttle];
    for _ in 0..20 {
        harness.run();
        let (_, shuttle, _) = edges(&harness);
        shuttles.push(shuttle);
    }
    // The determinate bar held still across every step…
    let (determinate_after, _, _) = edges(&harness);
    assert_eq!(
        determinate, determinate_after,
        "determinate bar holds still"
    );
    // …and the shuttle swept (time advanced, no clock was read).
    let first = shuttles[0];
    assert!(
        shuttles.iter().any(|left| (left - first).abs() > 4.0),
        "the indeterminate shuttle moved {shuttles:?}"
    );
}

/// sRGB relative luminance (WCAG 2.x): each channel linearized, then the
/// standard 0.2126/0.7152/0.0722 weights.
fn luminance(color: Color32) -> f64 {
    let channel = |value: u8| {
        let value = f64::from(value) / 255.0;
        if value <= 0.04 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(color.r()) + 0.7152 * channel(color.g()) + 0.0722 * channel(color.b())
}

/// WCAG contrast ratio between two colors: the brighter luminance over
/// the dimmer, +0.05 headroom each.
fn contrast(foreground: Color32, background: Color32) -> f64 {
    let (top, bottom) = (luminance(foreground), luminance(background));
    let (hi, lo) = (top.max(bottom), top.min(bottom));
    (hi + 0.05) / (lo + 0.05)
}

/// What the kit paints for `color` at `alpha` over `back`: a flat 0..1
/// blend of the channels (an approximation of egui's premultiplied
/// alpha on uniform backgrounds — documented, and exact for the solids
/// the kit actually sits on).
fn composite(front: Color32, alpha: f64, back: Color32) -> Color32 {
    let blend = |front_channel: u8, back_channel: u8| {
        (f64::from(front_channel) * alpha + f64::from(back_channel) * (1.0 - alpha)) as u8
    };
    Color32::from_rgb(
        blend(front.r(), back.r()),
        blend(front.g(), back.g()),
        blend(front.b(), back.b()),
    )
}

/// The issue's acceptance: every text/background pair the kit paints
/// clears 4.5:1. The pairs the kit's colors produce are listed by
/// surface (the kit has no layout), and the chips are checked per state
/// over a surface1 panel — the dimmest surface a chip lands on.
#[test]
fn every_text_and_background_pair_clears_45() {
    let pairs: Vec<(&str, Color32, Color32)> = vec![
        (
            "primary at rest (onGold on gold400)",
            t::ON_GOLD,
            t::GOLD_400,
        ),
        ("primary hover (onGold on gold300)", t::ON_GOLD, t::GOLD_300),
        (
            "primary pressed (onGold on gold500)",
            t::ON_GOLD,
            t::GOLD_500,
        ),
        ("secondary (text on surface3)", t::TEXT, t::SURFACE_3),
        (
            "ghost at rest (gold300 on surface1)",
            t::GOLD_300,
            t::SURFACE_1,
        ),
        (
            "ghost hover (gold300 on the gold wash over surface1)",
            t::GOLD_300,
            composite(t::GOLD_400, t::ALPHA_GOLD_WASH as f64, t::SURFACE_1),
        ),
        (
            "ghost pressed (gold300 on the selection wash over surface1)",
            t::GOLD_300,
            composite(t::GOLD_400, f64::from(36) / 255.0, t::SURFACE_1),
        ),
        (
            "danger (error on the 14% error fill over surface1)",
            t::ERROR,
            composite(t::ERROR, 0.14, t::SURFACE_1),
        ),
        ("keycap (textSoft on surface3)", t::TEXT_SOFT, t::SURFACE_3),
        (
            "segment at rest (textSoft on the surface1 track)",
            t::TEXT_SOFT,
            t::SURFACE_1,
        ),
        (
            "segment selected (gold300 on the surface3 pill)",
            t::GOLD_300,
            t::SURFACE_3,
        ),
        ("control label (text on surface1)", t::TEXT, t::SURFACE_1),
    ];
    for (name, foreground, background) in pairs {
        let ratio = contrast(foreground, background);
        assert!(
            ratio >= 4.5,
            "{name}: {foreground:?} on {background:?} is {ratio:.4} < 4.5"
        );
    }
    // The chips: the state's color as text over its own 14% fill, which
    // lands on surface1 in every screen the kit paints (a chip on
    // surface2 would dip under 4.5 — they don't).
    let states = [
        ItemState::Seen,
        ItemState::Queued,
        ItemState::Planning,
        ItemState::Building,
        ItemState::Verifying,
        ItemState::Merged,
        ItemState::Released,
        ItemState::Live,
        ItemState::Closed,
        ItemState::Answered,
        ItemState::Failed,
        ItemState::Parked,
        ItemState::RolledBack,
    ];
    for state in states {
        let color = state_color(state);
        let background = composite(color, 0.14, t::SURFACE_1);
        let ratio = contrast(color, background);
        assert!(
            ratio >= 4.5,
            "chip text of {state:?} ({color:?}) on its 14% fill over surface1 is {ratio:.4} < 4.5"
        );
    }
}
