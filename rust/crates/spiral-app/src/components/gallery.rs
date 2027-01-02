//! spiral-app::components::gallery - the living catalog of the kit
//! (issue #48): every component in every demanded state - default, hover,
//! pressed, disabled, focus - with captions that echo each component's
//! model state, which is how the kittest tests observe behaviour.
//!
//! [`gallery_ui`] paints one page over a `GalleryState` and takes no
//! scroll of its own: a host may embed it in a scroll, but the page's
//! widgets are laid out plain (scroll culls the widgets below the fold
//! out of the accessibility tree). [`run_gallery`] is the `--gallery`
//! entry: the same window idiom as the shell (dark theme,
//! [`theme::apply`] once at startup) around a vertical scroll over the
//! page.

use crate::components::{
    checkbox, danger_button, dialog, ghost_button, icon_button, keycap, list_row, loading,
    paint_button, primary_button, progress_bar, secondary_button, segmented, status_chip, toast,
    toggle, ButtonTint, Force,
};
use crate::theme::{self, tokens as t};
use eframe::NativeOptions;
use egui::{vec2, ScrollArea, Ui, ViewportBuilder};
use spiral_core::state::ItemState;

/// The gallery's model: plain data, owned by the host (`--gallery` owns
/// a private one; the tests read it back through the page's captions).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GalleryState {
    /// Clicks the four buttons gathered.
    pub primary_clicks: usize,
    pub secondary_clicks: usize,
    pub ghost_clicks: usize,
    pub danger_clicks: usize,
    /// Clicks the icon buttons gathered.
    pub icon_clicks: usize,
    /// The segmented control's chosen index.
    pub segmented: usize,
    /// The list's selected row.
    pub list_row: usize,
    /// The two toggles and the two checkboxes (the first toggle starts
    /// on, like a real fleet setting).
    pub sync_on: bool,
    pub auto_retry: bool,
    pub include_logs: bool,
    pub archive_runs: bool,
    /// The two overlays.
    pub dialog_open: bool,
    pub toast_open: bool,
    /// The loading section's reduced-motion toggle: the loaders paint their
    /// static mark and stop asking for repaints.
    pub reduced_motion: bool,
}

impl Default for GalleryState {
    fn default() -> Self {
        Self {
            primary_clicks: 0,
            secondary_clicks: 0,
            ghost_clicks: 0,
            danger_clicks: 0,
            icon_clicks: 0,
            segmented: 0,
            list_row: 0,
            sync_on: true,
            auto_retry: false,
            include_logs: false,
            archive_runs: false,
            dialog_open: false,
            toast_open: false,
            reduced_motion: false,
        }
    }
}

/// The gallery page. Call every frame.
pub fn gallery_ui(ui: &mut Ui, state: &mut GalleryState) {
    // ----------------------------------------------------------- buttons
    ui.heading("Buttons");
    caption(ui, "The four tints. The captions echo the clicks.");
    ui.horizontal(|row| {
        if primary_button(row, "Primary").clicked() {
            state.primary_clicks += 1;
        }
        if secondary_button(row, "Secondary").clicked() {
            state.secondary_clicks += 1;
        }
        if ghost_button(row, "Ghost").clicked() {
            state.ghost_clicks += 1;
        }
        if danger_button(row, "Danger").clicked() {
            state.danger_clicks += 1;
        }
    });
    caption(
        ui,
        &format!(
            "Primary clicks: {} · Secondary clicks: {} · Ghost clicks: {} · Danger clicks: {}",
            state.primary_clicks, state.secondary_clicks, state.ghost_clicks, state.danger_clicks
        ),
    );

    // The states, one row per state kind, four tints in each. The real
    // components derive hover and pressed from the pointer; these
    // previews force the state, so each is visible in a screenshot and
    // reachable by its own label.
    ui.heading("Button states");
    caption(ui, "Hover, pressed, disabled, focus - per tint.");
    for (word, force) in [("hover", Force::Hover), ("pressed", Force::Pressed)] {
        caption(ui, word);
        ui.horizontal(|row| {
            preview(row, &format!("Primary {word}"), ButtonTint::Primary, force);
            preview(
                row,
                &format!("Secondary {word}"),
                ButtonTint::Secondary,
                force,
            );
            preview(row, &format!("Ghost {word}"), ButtonTint::Ghost, force);
            preview(row, &format!("Danger {word}"), ButtonTint::Danger, force);
        });
    }
    caption(ui, "Disabled");
    ui.add_enabled_ui(false, |row| {
        row.horizontal(|row| {
            preview(row, "Primary disabled", ButtonTint::Primary, Force::None);
            preview(
                row,
                "Secondary disabled",
                ButtonTint::Secondary,
                Force::None,
            );
            preview(row, "Ghost disabled", ButtonTint::Ghost, Force::None);
            preview(row, "Danger disabled", ButtonTint::Danger, Force::None);
        });
    });
    caption(ui, "Focus - the ring is the control's own.");
    ui.horizontal(|row| {
        let focused = [
            ("Primary", ButtonTint::Primary),
            ("Secondary", ButtonTint::Secondary),
            ("Ghost", ButtonTint::Ghost),
            ("Danger", ButtonTint::Danger),
        ];
        for (name, tint) in focused {
            let label = format!("{name} focus");
            let response = paint_button(row, &label, tint, Force::None);
            let _glow = theme::gold_glow(row.painter(), response.rect);
        }
    });

    // ------------------------------------------------------ icon buttons
    ui.heading("Icon buttons");
    caption(
        ui,
        "36px squares; the accessible label is part of the call.",
    );
    ui.horizontal(|row| {
        if icon_button(row, "⚡", "Active run").clicked() {
            state.icon_clicks += 1;
        }
        if icon_button(row, "○", "Muted run").clicked() {
            state.icon_clicks += 1;
        }
        if icon_button(row, "●", "Failed run").clicked() {
            state.icon_clicks += 1;
        }
    });
    caption(ui, &format!("Icon clicks: {}", state.icon_clicks));

    // ------------------------------------------------------------- chips
    ui.heading("Status chips");
    caption(ui, "One chip per state, the state's color at 14%.");
    ui.horizontal_wrapped(|chips| {
        for state_variant in ALL_STATES {
            status_chip(chips, state_variant);
        }
    });

    // --------------------------------------------------------- segmented
    ui.heading("Segmented");
    let options = ["Plan", "Work", "Review"];
    if let Some(picked) = segmented(ui, &options, state.segmented) {
        state.segmented = picked;
    }
    caption(
        ui,
        &format!("Segmented readout: {}", options[state.segmented]),
    );

    // ---------------------------------------------------------- list rows
    ui.heading("List rows");
    let rows = [
        "spiral#61 cut the release",
        "spiral#62 publish the release",
        "spiral#63 retire the flag",
    ];
    for (index, text) in rows.iter().enumerate() {
        if list_row(ui, index == state.list_row, |row| {
            row.label(*text);
        })
        .clicked()
        {
            state.list_row = index;
        }
    }
    caption(
        ui,
        &format!("List row readout: spiral#{}", 61 + state.list_row),
    );

    // ----------------------------------------------------------- keycaps
    ui.heading("Keycaps");
    ui.horizontal(|row| {
        keycap(row, "⌘K");
        keycap(row, "⇧P");
        keycap(row, "Enter");
    });

    // ---------------------------------------------------------- progress
    ui.heading("Progress");
    for (word, fraction) in [
        ("25%", Some(0.25)),
        ("50%", Some(0.5)),
        ("75%", Some(0.75)),
        ("Indeterminate", None),
    ] {
        caption(ui, &format!("Progress {word}"));
        progress_bar(ui, fraction);
    }

    // ----------------------------------------------------------- loading
    ui.heading("Loading");
    caption(
        ui,
        "The motion set: the mark busy, arriving, breathing, riding, unfolding.",
    );
    // The toggle feeds the loaders each frame, before they paint.
    loading::set_reduced_motion(ui.ctx(), state.reduced_motion);
    toggle(ui, &mut state.reduced_motion, "Reduced motion");
    caption(
        ui,
        &format!("Reduced motion: {}", on_off(state.reduced_motion)),
    );
    caption(ui, "Spinner - one turn in 1600 ms, 16 to 96 px");
    ui.horizontal(|row| {
        loading::spiral_spinner(row, 16.0);
        loading::spiral_spinner(row, 48.0);
        loading::spiral_spinner(row, 96.0);
    });
    caption(ui, "Reveal - 1800 ms sweep, fading out at 2800 ms");
    loading::spiral_reveal(ui, 96.0);
    caption(ui, "Glow - idle, 2400 ms breath with the gold halo");
    loading::spiral_glow(ui, 96.0);
    caption(ui, "Progress - the kit bar with its 24 px rider");
    loading::spiral_progress_bar(ui, 0.37);
    caption(ui, "Helix - 9 s: spin, tilt, ride, fade");
    loading::helix_loader(ui);

    // ----------------------------------------------------------- toggles
    ui.heading("Toggles");
    toggle(ui, &mut state.sync_on, "Sync agents");
    toggle(ui, &mut state.auto_retry, "Auto retry");
    caption(
        ui,
        &format!(
            "Sync agents: {} · Auto retry: {}",
            on_off(state.sync_on),
            on_off(state.auto_retry)
        ),
    );

    // -------------------------------------------------------- checkboxes
    ui.heading("Checkboxes");
    checkbox(ui, &mut state.include_logs, "Include logs");
    checkbox(ui, &mut state.archive_runs, "Archive runs");
    caption(
        ui,
        &format!(
            "Include logs: {} · Archive runs: {}",
            on_off(state.include_logs),
            on_off(state.archive_runs)
        ),
    );

    // ---------------------------------------------------------- overlays
    ui.heading("Overlays");
    ui.horizontal(|row| {
        if primary_button(row, "Open dialog").clicked() {
            state.dialog_open = true;
        }
        if secondary_button(row, "Show toast").clicked() {
            state.toast_open = true;
        }
    });
    dialog(
        ui,
        "Close the run?",
        "The verifier is still running; closing now keeps the spans.",
        &mut state.dialog_open,
    );
    toast(ui, "The release is live.", &mut state.toast_open);
}

/// Every [`ItemState`], in declaration order - one chip each.
const ALL_STATES: [ItemState; 13] = [
    ItemState::Seen,
    ItemState::Queued,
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
    ItemState::Cancelled,
];

/// One forced-state button preview.
fn preview(ui: &mut Ui, label: &str, tint: ButtonTint, force: Force) {
    paint_button(ui, label, tint, force);
}

/// One 12px label: the gallery's subtitles and readouts.
fn caption(ui: &mut Ui, text: &str) {
    ui.label(text);
}

/// The word for `true`/`false` a caption carries: `on`/`off`.
fn on_off(checked: bool) -> &'static str {
    if checked {
        "on"
    } else {
        "off"
    }
}

/// The private `--gallery` app: pure state, no channels - the kit paints
/// and reacts by itself.
#[derive(Default)]
struct Gallery {
    state: GalleryState,
}

/// Open the gallery window (`spiral-app --gallery`).
pub fn run_gallery() -> eframe::Result {
    let mut viewport = ViewportBuilder::default()
        .with_title("Spiral - component gallery")
        .with_inner_size(vec2(900.0, 800.0));
    // Same dock icon as the app window (issue #228): one logo in every
    // entry point, closed, dev run and bundle run.
    if let Some(icon) = crate::app_icon::icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "spiral-gallery",
        options,
        Box::new(|cc| {
            // Dark theme, whatever the operating system's taste, and the
            // design-system theme - exactly once, like the shell.
            cc.egui_ctx.set_theme(egui::ThemePreference::Dark);
            theme::apply(&cc.egui_ctx);
            Ok(Box::new(Gallery::default()))
        }),
    )
}

impl eframe::App for Gallery {
    /// The bookkeeping pass: nothing to book, but the window keeps
    /// repainting at the fast motion cadence so the indeterminate
    /// progress shuttle rides on `ctx.input(time)` alone.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(std::time::Duration::from_millis(t::MOTION_FAST_MS));
    }

    /// The paint pass: the gallery page in a vertical scroll (the page
    /// itself scrolls nothing).
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |scroll| gallery_ui(scroll, &mut self.state));
    }
}
