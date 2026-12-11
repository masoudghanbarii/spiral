//! Headless loading-set tests (issue #49, design system D4) over the
//! `spiral_app::components::loading` module: an `egui_kittest` harness
//! paints every loader (the `--gallery` page and each bare loader on its
//! own canvas) and queries the accessibility tree. Every graphic loader
//! is labelled exactly "Loading" as a progress indicator, the animated
//! ones keep the frame loop alive with a 16 ms repaint, and the
//! reduced-motion preference paints the static mark and asks for no
//! repaint — the acceptance's rule that `run()` must settle.

use std::time::Duration;

use egui::accesskit::Role;
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;

use spiral_app::components::{gallery_ui, loading, GalleryState};

/// The soonest repaint the output asks for: the minimum delay across the
/// viewports — who is keeping the frame loop alive.
fn soonest_repaint<State>(harness: &Harness<'static, State>) -> Duration {
    harness
        .output()
        .viewport_output
        .values()
        .map(|viewport| viewport.repaint_delay)
        .min()
        .unwrap_or(Duration::MAX)
}

/// Paint the gallery exactly the way `--gallery` does, on a canvas tall
/// enough for the whole page (the page scrolls nothing, so everything
/// must fit — anything below the fold would be culled from the tree).
fn gallery(state: GalleryState) -> Harness<'static, GalleryState> {
    Harness::builder()
        .with_size(egui::vec2(1100.0, 2400.0))
        .allow_missing_glyphs()
        .build_ui_state(|ui, state: &mut GalleryState| gallery_ui(ui, state), state)
}

/// Paint one loader on a canvas sized for it, with the clock at `time`
/// (seconds, exactly the `ctx.input(|i| i.time)` the loaders read).
fn bare(
    size: egui::Vec2,
    time: f64,
    reduced: bool,
    paint: fn(&mut egui::Ui),
) -> Harness<'static, ()> {
    let mut harness = Harness::builder()
        .with_size(size)
        .allow_missing_glyphs()
        .build_ui_state(
            move |ui, _| {
                loading::set_reduced_motion(ui.ctx(), reduced);
                paint(ui);
            },
            (),
        );
    harness.input_mut().time = Some(time);
    harness.step();
    harness
}

// ------------------------------------------------------------- gallery ---

/// The whole motion set on the gallery page: the three spinners, the
/// reveal, the glow and the helix each label themselves "Loading" as a
/// progress indicator, and the determinate bar labels "Loading 37%".
#[test]
fn the_gallery_shows_the_whole_motion_set() {
    let harness = gallery(GalleryState::default());
    let busy = harness
        .query_all_by_role_and_label(Role::ProgressIndicator, "Loading")
        .count();
    assert_eq!(
        busy, 6,
        "three spinners, the reveal, the glow and the helix"
    );
    let bar = harness
        .query_all_by_role_and_label(Role::ProgressIndicator, "Loading 37%")
        .count();
    assert_eq!(bar, 1, "the determinate bar's percentage label");

    // The toggle is reachable, so the gallery page carries the
    // reduced-motion preference the loaders read.
    assert_eq!(
        harness
            .query_all_by_role_and_label(Role::Switch, "Reduced motion")
            .count(),
        1,
        "the reduced-motion toggle on the page"
    );
}

/// The animated loaders on the gallery page keep the frame loop alive:
/// the viewport's next repaint is the 16 ms animation cadence.
#[test]
fn the_animated_gallery_keeps_the_frame_loop_alive() {
    let mut harness = gallery(GalleryState::default());
    harness.step();
    let delay = soonest_repaint(&harness);
    assert!(
        delay <= Duration::from_millis(35),
        "animated gallery repaints fast, not {delay:?}"
    );

    // The reduced-motion page holds still instead.
    let mut still = gallery(GalleryState {
        reduced_motion: true,
        ..Default::default()
    });
    still.step();
    let delay = soonest_repaint(&still);
    assert!(
        delay >= Duration::from_secs(1),
        "reduced motion never repaints: {delay:?}"
    );
}

// --------------------------------------------------------------- bare ---

/// Every loader labels itself for screen readers: the graphic loaders
/// exactly "Loading", the determinate bar with its percentage.
#[test]
fn every_loader_names_itself_loading() {
    let spinner = bare(egui::vec2(128.0, 128.0), 0.4, false, |ui| {
        let _ = loading::spiral_spinner(ui, 48.0);
    });
    assert_eq!(
        spinner
            .query_all_by_role_and_label(Role::ProgressIndicator, "Loading")
            .count(),
        1
    );

    let reveal = bare(egui::vec2(128.0, 128.0), 0.9, false, |ui| {
        let _ = loading::spiral_reveal(ui, 96.0);
    });
    assert_eq!(
        reveal
            .query_all_by_role_and_label(Role::ProgressIndicator, "Loading")
            .count(),
        1
    );

    let glow = bare(egui::vec2(160.0, 160.0), 1.2, false, |ui| {
        let _ = loading::spiral_glow(ui, 96.0);
    });
    assert_eq!(
        glow.query_all_by_role_and_label(Role::ProgressIndicator, "Loading")
            .count(),
        1
    );

    let bar = bare(egui::vec2(300.0, 40.0), 0.4, false, |ui| {
        let _ = loading::spiral_progress_bar(ui, 0.5);
    });
    assert_eq!(
        bar.query_all_by_role_and_label(Role::ProgressIndicator, "Loading 50%")
            .count(),
        1
    );

    let helix = bare(egui::vec2(280.0, 340.0), 6.6, false, loading_helix);
    assert_eq!(
        helix
            .query_all_by_role_and_label(Role::ProgressIndicator, "Loading")
            .count(),
        1
    );
}

// -------- `fn` pointers, so the repaint table can reuse them twice. ----

fn loading_helix(ui: &mut egui::Ui) {
    let _ = loading::helix_loader(ui);
}

fn loading_spinner(ui: &mut egui::Ui) {
    let _ = loading::spiral_spinner(ui, 48.0);
}

fn loading_reveal(ui: &mut egui::Ui) {
    let _ = loading::spiral_reveal(ui, 96.0);
}

fn loading_glow(ui: &mut egui::Ui) {
    let _ = loading::spiral_glow(ui, 96.0);
}

fn loading_bar(ui: &mut egui::Ui) {
    let _ = loading::spiral_progress_bar(ui, 0.4);
}

/// The cases for [`only_motion_asks_for_a_repaint`]: name, canvas, paint.
type LoaderCase = (&'static str, egui::Vec2, fn(&mut egui::Ui));

/// The animated loaders ask for the next frame (the 16 ms cadence), and
/// under reduced motion none of them asks: the harness's viewport keeps
/// egui's settle-long delay.
#[test]
fn only_motion_asks_for_a_repaint() {
    let cases: [LoaderCase; 5] = [
        ("spinner", egui::vec2(128.0, 128.0), loading_spinner),
        ("reveal", egui::vec2(128.0, 128.0), loading_reveal),
        ("glow", egui::vec2(160.0, 160.0), loading_glow),
        ("progress", egui::vec2(300.0, 40.0), loading_bar),
        ("helix", egui::vec2(280.0, 340.0), loading_helix),
    ];
    for (name, size, paint) in cases {
        // Animated: the loop lives on.
        let harness = bare(size, 4.0, false, paint);
        let delay = soonest_repaint(&harness);
        assert_eq!(delay, Duration::from_millis(16), "{name} rides the loop");

        // Reduced: the harness's viewport keeps the settle-long delay.
        let harness = bare(size, 4.0, true, paint);
        let delay = soonest_repaint(&harness);
        assert!(
            delay >= Duration::from_secs(1),
            "reduced {name} never repaints: {delay:?}"
        );
    }
}

/// The helix survives its whole 9 s loop headless: `run_steps` past a
/// full loop (600 steps of 1/60 s each) paints every phase without a
/// panic, and the label stays on the tree.
#[test]
fn the_helix_survives_a_full_loop() {
    let mut harness = Harness::builder()
        .with_size(egui::vec2(280.0, 340.0))
        .allow_missing_glyphs()
        .build_ui(|ui| {
            let _ = loading::helix_loader(ui);
        });
    harness.run_steps(600);
    assert_eq!(
        harness
            .query_all_by_role_and_label(Role::ProgressIndicator, "Loading")
            .count(),
        1,
        "the label still there, 9 s later"
    );
}
