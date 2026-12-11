//! spiral-app::onboarding — the six first-run onboarding screens (design
//! system D6, issue #50), the window's whole content while
//! [`AppState::onboarding`] holds: **Welcome** (the launch reveal, once),
//! **Pick your shell**, **Make it yours**, **Open your first project**,
//! **Three keys** and **Ready**. One centered 540 px column, a six-dot
//! progress strip on top, Back/Continue at the bottom and a Skip ghost
//! top-right; every screen paints [`AppState`]'s onboarding state and
//! forwards the interaction as [`Msg`]s, exactly like [`crate::ui`] — no
//! state is mutated here, and no shell file is ever touched: the
//! shell-integration toggle on Three keys only previews what a later
//! installer would change (issue #50's hard line).
//!
//! Keyboard (issue #50's "operable with Tab, Return, Esc"): Tab walks the
//! screen's own controls; Space or Enter activates the focused one (the
//! kit's rule); with *nothing* focused, Enter walks the flow forward and
//! Esc walks it back. That gate is the whole trick: a focused control
//! already consumes Space/Enter as a click, so an un-gated global key
//! would double-step, and a text field holding the caret (the custom
//! shell path) must not lose a keystroke to screen-walking.

use egui::{
    accesskit::Role, pos2, vec2, Align2, Area, CentralPanel, Frame, Id, Layout, Order, ScrollArea,
    Sense, Stroke, StrokeKind, Ui, WidgetInfo,
};

use spiral_core::app::{checklist, AppState, CursorStyle, Msg, OnboardingState, ShellChoice, Step};

use crate::components::{
    ghost_button, keycap, list_row,
    loading::{
        geometry::{paint_mark, THETA_MAX},
        reduced_motion,
        reveal::REVEAL_WIPE_S,
        spiral_progress_bar, spiral_reveal,
    },
    primary_button, segmented, toggle,
};
use crate::theme::tokens as t;

/// The design's fixed column: 540 px wide, centered in the window (issue
/// #50).
const COLUMN_WIDTH: f32 = 540.0;

/// The mark's held size on Welcome.
const REVEAL_SIZE: f32 = 160.0;

/// The progress strip's height.
const STRIP_HEIGHT: f32 = 22.0;

/// Paint the whole window as the onboarding flow. Called from
/// [`crate::ui::paint`] when [`AppState::onboarding`] is `Some`; the flow
/// owns every pixel of the window for as long as it shows.
pub fn paint(state: &AppState, ui: &mut Ui) -> Vec<Msg> {
    let Some(onboarding) = state.onboarding.as_ref() else {
        // Not reachable through ui::paint's gate; harmless to a direct
        // call (the headless tests always go through ui::paint).
        return Vec::new();
    };
    let mut msgs = keyboard_msgs(ui);

    CentralPanel::default().show(ui, |ui| {
        // Skip sits top-right of the *window*, free of the column, and
        // lands the operator on the fleet with the defaults (issue #50).
        let skip = Area::new(Id::unique("onboarding_skip"))
            .order(Order::Middle)
            .anchor(Align2::RIGHT_TOP, vec2(-t::SPACE_5, t::SPACE_5))
            .show(ui.ctx(), |ui| ghost_button(ui, "Skip"))
            .inner;
        if skip.clicked() {
            msgs.push(Msg::OnboardingSkip);
        }

        // The column: a top-down pass centered on the panel, one 540 px
        // child inside it aligned left, so every screen lays out the same
        // way however tall the panel is.
        ui.with_layout(Layout::top_down(egui::Align::Center), |ui| {
            ui.add_space(t::SPACE_6);
            ui.allocate_ui_with_layout(
                vec2(COLUMN_WIDTH, 0.0),
                Layout::top_down(egui::Align::LEFT),
                |ui| {
                    progress_strip(ui, onboarding);
                    ui.add_space(t::SPACE_6);
                    match onboarding.step {
                        Step::Welcome => welcome(ui, &mut msgs),
                        Step::Shell => shell_screen(onboarding, ui, &mut msgs),
                        Step::Look => look(onboarding, ui, &mut msgs),
                        Step::Project => project(onboarding, ui, &mut msgs),
                        Step::Keys => keys(onboarding, ui, &mut msgs),
                        Step::Ready => ready(onboarding, ui),
                    }
                    ui.add_space(t::SPACE_5);
                    nav(onboarding, ui, &mut msgs);
                },
            );
        });
    });

    msgs
}

/// The flow's own keys: with nothing focused at all, Enter walks forward
/// and Esc walks back. [`egui::Context::text_edit_focused`] is covered by
/// the same check (a focused text edit *is* a focused widget), but spelled
/// out here because it is the case the gate exists for.
fn keyboard_msgs(ui: &Ui) -> Vec<Msg> {
    if ui.ctx().memory(|memory| memory.focused().is_some()) {
        // Someone owns the keys: buttons and rows turn Space/Enter into
        // clicks by themselves, and a text edit is being typed in.
        return Vec::new();
    }
    ui.ctx().input(|input| {
        let mut msgs = Vec::new();
        if input.key_pressed(egui::Key::Enter) {
            msgs.push(Msg::OnboardingNext);
        }
        if input.key_pressed(egui::Key::Escape) {
            msgs.push(Msg::OnboardingBack);
        }
        msgs
    })
}

/// The screen's heading and its one line of copy, centered in the
/// column — the words every screen opens with (issue #50's copy).
fn heading(ui: &mut Ui, title: &str, line: &str) {
    ui.label(egui::RichText::new(title).heading());
    ui.add_space(t::SPACE_1);
    ui.label(egui::RichText::new(line).weak());
    ui.add_space(t::SPACE_5);
}

/// The screen's single word, for the progress strip's label.
fn step_title(step: Step) -> &'static str {
    match step {
        Step::Welcome => "Welcome",
        Step::Shell => "Pick your shell",
        Step::Look => "Make it yours",
        Step::Project => "Open your first project",
        Step::Keys => "Three keys",
        Step::Ready => "Ready",
    }
}

/// The six-dot progress strip (issue #50): a small dot for each of
/// [`Step::ALL`], the current one a 22 px gold pill. One painted, labeled
/// element ("Step N of 6 — <screen>") so the headless tests — and screen
/// readers — can read where the flow stands.
fn progress_strip(ui: &mut Ui, onboarding: &OnboardingState) {
    let lanes = Step::ALL.len() as f32;
    let (rect, response) = ui.allocate_exact_size(vec2(COLUMN_WIDTH, STRIP_HEIGHT), Sense::hover());
    for (lane, other) in Step::ALL.iter().enumerate() {
        let cx = rect.left() + COLUMN_WIDTH * ((lane as f32 + 0.5) / lanes);
        if *other == onboarding.step {
            // The current step: the gold pill, 22 px wide.
            ui.painter().rect_filled(
                egui::Rect::from_center_size(pos2(cx, rect.center().y), vec2(22.0, 7.0)),
                3.5,
                t::GOLD_400,
            );
        } else {
            ui.painter()
                .circle_filled(pos2(cx, rect.center().y), 3.0, t::BORDER_STRONG);
        }
    }
    response.widget_info(|| {
        WidgetInfo::labeled(
            Role::Label,
            true,
            format!(
                "Step {} of 6 — {}",
                onboarding.step.index() + 1,
                step_title(onboarding.step)
            ),
        )
    });
}

/// The bottom row: Back on the left (inert on Welcome — nowhere to go),
/// and the primary on the right — "Open Spiral" on Ready, where the flow
/// ends, "Continue" everywhere else. The fold enforces one screen per
/// Continue; this paint can only ever ask for what the design shows.
fn nav(onboarding: &OnboardingState, ui: &mut Ui, msgs: &mut Vec<Msg>) {
    ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
        let ready = onboarding.step == Step::Ready;
        if primary_button(ui, if ready { "Open Spiral" } else { "Continue" }).clicked() {
            msgs.push(if ready {
                Msg::OnboardingFinished
            } else {
                Msg::OnboardingNext
            });
        }
        ui.add_space(t::SPACE_3);
        if ready {
            // The primary is the door; Ready's back row still walks back.
            if ghost_button(ui, "Back").clicked() {
                msgs.push(Msg::OnboardingBack);
            }
        } else if onboarding.step == Step::Welcome {
            // Welcome holds: Back has nowhere to go; it stays painted,
            // inert.
            ui.add_enabled_ui(false, |ui| {
                let _ = ghost_button(ui, "Back");
            });
        } else if ghost_button(ui, "Back").clicked() {
            msgs.push(Msg::OnboardingBack);
        }
    });
}

// -- Welcome -----------------------------------------------------------

/// The first screen (issue #50): the launch reveal — played once — one
/// line of copy and "Get started".
fn welcome(ui: &mut Ui, msgs: &mut Vec<Msg>) {
    welcome_reveal(ui);
    ui.add_space(t::SPACE_4);
    ui.with_layout(Layout::top_down(egui::Align::Center), |ui| {
        heading(
            ui,
            "Welcome to Spiral",
            "Your fleet, at a glance. Four quick choices and you are in.",
        );
    });
    ui.add_space(t::SPACE_2);
    if primary_button(ui, "Get started").clicked() {
        msgs.push(Msg::OnboardingNext);
    }
}

/// The reveal the Welcome screen holds. It sweeps in once — the first
/// [`Step::Welcome`] pass — and from then on the complete mark is held
/// still, so walking Back never replays the intro. Reduced motion skips
/// the sweep entirely: the mark is still from the first pass. The one
/// clock touch is egui's own animation time; the pure core never sees it.
fn welcome_reveal(ui: &mut Ui) {
    let swept_id = Id::unique("onboarding_reveal_swept");
    let swept = ui
        .ctx()
        .data(|data| data.get_temp::<bool>(swept_id).unwrap_or(false));
    if swept {
        // The held, complete mark: exactly stillness the sweep ended at
        // (reduced motion's static mark is the same stillness).
        let (rect, response) =
            ui.allocate_exact_size(vec2(REVEAL_SIZE, REVEAL_SIZE), Sense::hover());
        let painter = ui.painter_at(rect);
        paint_mark(&painter, rect.center(), REVEAL_SIZE, 0.0, 1.0, THETA_MAX);
        response
            .widget_info(|| WidgetInfo::labeled(Role::Image, true, "The Spiral mark".to_owned()));
        return;
    }

    // The sweep. As soon as its wipe has reached the tip — or motion is
    // reduced, where the reveal paints the complete mark every pass —
    // the sweep is called done and the still mark takes over.
    let _ = spiral_reveal(ui, REVEAL_SIZE);
    if reduced_motion(ui.ctx()) || ui.ctx().input(|input| input.time) as f32 >= REVEAL_WIPE_S {
        ui.ctx().data_mut(|data| data.insert_temp(swept_id, true));
    }
}

// -- Pick your shell ---------------------------------------------------

/// The Shell screen (issue #50): every shell `/etc/shells` and `$SHELL`
/// offered — one row each, the detected one preselected by the fold —
/// plus a "Custom path…" row with its own field, and the "Import
/// profiles from Terminal.app" toggle. The rows are the kit's
/// [`list_row`]s: one focusable, clickable surface apiece, reachable and
/// switchable by keyboard.
fn shell_screen(onboarding: &OnboardingState, ui: &mut Ui, msgs: &mut Vec<Msg>) {
    heading(
        ui,
        "Pick your shell",
        "Where Spiral's commands and profiles live. One row, or a path.",
    );

    for path in &onboarding.shells {
        // Selected either by a real pick or by the fold's preselection
        // of the detected shell.
        let selected = !onboarding.shell.custom && onboarding.shell.path == *path;
        let row = list_row(ui, selected, |ui| {
            ui.horizontal(|ui| {
                radio_dot(ui, selected);
                ui.label(egui::RichText::new(path).monospace());
                if onboarding.detected.as_deref() == Some(path.as_str()) {
                    ui.label(egui::RichText::new("detected").weak().small());
                }
            });
        });
        if row.clicked() {
            msgs.push(Msg::OnboardingChooseShell(ShellChoice {
                path: path.clone(),
                custom: false,
            }));
        }
    }

    // The custom row: picked, it spreads open the path field whose every
    // keystroke rides the same OnboardingChooseShell message — no extra
    // field anywhere, the draft *is* the choice.
    let custom = list_row(ui, onboarding.shell.custom, |ui| {
        ui.horizontal(|ui| {
            radio_dot(ui, onboarding.shell.custom);
            ui.label(egui::RichText::new("Custom path…"));
        });
    });
    if custom.clicked() && !onboarding.shell.custom {
        msgs.push(Msg::OnboardingChooseShell(ShellChoice {
            path: String::new(),
            custom: true,
        }));
    }
    if onboarding.shell.custom {
        ui.add_space(t::SPACE_2);
        let mut draft = onboarding.shell.path.clone();
        let response = ui.add(
            egui::TextEdit::singleline(&mut draft)
                .id(Id::unique("onboarding_custom_shell"))
                .hint_text("/opt/homebrew/bin/fish")
                .desired_width(COLUMN_WIDTH),
        );
        if response.changed() {
            msgs.push(Msg::OnboardingChooseShell(ShellChoice {
                path: draft.clone(),
                custom: true,
            }));
        }
    }

    ui.add_space(t::SPACE_4);
    import_profiles_row(onboarding, ui, msgs);
}

/// A small radio dot, painted only (the row itself is the one interactive
/// surface): gold and filled when selected, a hollow dot when not.
fn radio_dot(ui: &mut Ui, selected: bool) {
    let (rect, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
    if selected {
        ui.painter().circle_filled(rect.center(), 6.0, t::GOLD_400);
    } else {
        ui.painter()
            .circle_stroke(rect.center(), 6.0, Stroke::new(1.5, t::BORDER_STRONG));
    }
}

/// The "Import profiles from Terminal.app" toggle, forwarded by the
/// changed-detector pattern (the kit's toggle flips its own copy first;
/// only a real change is forwarded, and the fold flips the state).
fn import_profiles_row(onboarding: &OnboardingState, ui: &mut Ui, msgs: &mut Vec<Msg>) {
    let mut on = onboarding.import_profiles;
    // The toggle flips its own copy on a click (pointer or the focused
    // switch's Space/Enter); the caller detects the flip by value.
    let _response = toggle(ui, &mut on, "Import profiles from Terminal.app");
    if on != onboarding.import_profiles {
        msgs.push(Msg::OnboardingToggleImportProfiles);
    }
}

// -- Make it yours -----------------------------------------------------

/// The Look screen (issue #50): a live mono preview card whose cursor
/// takes the chosen shape, and the segmented Block / Bar / Underline
/// control. The theme is the one gold-on-dark look — there is no light
/// theme in Spiral, and this screen's copy says so.
fn look(onboarding: &OnboardingState, ui: &mut Ui, msgs: &mut Vec<Msg>) {
    heading(
        ui,
        "Make it yours",
        "One look — gold on dark. The cursor is yours to shape.",
    );

    preview_card(onboarding, ui);
    ui.add_space(t::SPACE_2);
    ui.label(
        egui::RichText::new("Live preview — the cursor follows your choice.")
            .weak()
            .small(),
    );
    ui.add_space(t::SPACE_4);

    // The segmented control: its three options in [`CursorStyle::ALL`]
    // order, so the kit's indices map straight onto the enum.
    let selected = CursorStyle::ALL
        .iter()
        .position(|style| *style == onboarding.cursor)
        .unwrap_or(0);
    let titles = CursorStyle::ALL
        .iter()
        .map(|style| style.title())
        .collect::<Vec<_>>();
    let picked = segmented(ui, &titles, selected);
    if let Some(index) = picked.filter(|index| *index != selected) {
        msgs.push(Msg::OnboardingChooseCursor(CursorStyle::ALL[index]));
    }
}

/// The preview card: "$ spiral status" in mono on surface 2, with the
/// chosen cursor drawn at the line's end — block, bar or underline, all
/// still: one shape per [`CursorStyle`], no animation, no repaint ask
/// (headless-stable). It reads itself "Preview — cursor <shape>" for the
/// tests and assistive tech.
fn preview_card(onboarding: &OnboardingState, ui: &mut Ui) {
    let (rect, response) = ui.allocate_exact_size(vec2(COLUMN_WIDTH, 64.0), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, t::RADIUS_MD as u8, t::SURFACE_2);
    painter.rect_stroke(
        rect,
        t::RADIUS_MD as u8,
        Stroke::new(1.0, t::BORDER),
        StrokeKind::Inside,
    );

    let font = egui::FontId::new(t::TYPE_CODE_SIZE, egui::FontFamily::Monospace);
    let galley = painter.layout_no_wrap("$ spiral status".to_owned(), font, t::TEXT);
    let baseline = rect.center().y;
    let text_pos = pos2(rect.left() + t::SPACE_4, baseline);
    let text_width = galley.size().x;
    painter.galley(text_pos, galley, t::TEXT);

    // The cursor: past the line's end, in gold so it reads at a glance.
    let x = text_pos.x + text_width + t::SPACE_2;
    match onboarding.cursor {
        CursorStyle::Block => {
            painter.rect_filled(
                egui::Rect::from_min_size(pos2(x, baseline - 9.0), vec2(9.0, 18.0)),
                1.0,
                t::GOLD_400,
            );
        }
        CursorStyle::Bar => {
            painter.rect_filled(
                egui::Rect::from_min_size(pos2(x, baseline - 9.0), vec2(2.5, 18.0)),
                1.0,
                t::GOLD_400,
            );
        }
        CursorStyle::Underline => {
            painter.rect_filled(
                egui::Rect::from_min_size(pos2(x, baseline + 6.0), vec2(9.0, 3.0)),
                1.0,
                t::GOLD_400,
            );
        }
    }
    response.widget_info(|| {
        WidgetInfo::labeled(
            Role::Label,
            true,
            format!("Preview — cursor {}", onboarding.cursor.title()),
        )
    });
}

// -- Open your first project -------------------------------------------

/// The Project screen (issue #50): a drop zone for a folder, plus the
/// machine's repos — the home scan's answer (`Msg::ProjectsFound`,
/// depth ≤ 3, off the window thread). The picked row is the choice;
/// picking it again lets it go (the fold deselects).
fn project(onboarding: &OnboardingState, ui: &mut Ui, msgs: &mut Vec<Msg>) {
    heading(
        ui,
        "Open your first project",
        "Drop a folder, or pick one from this machine.",
    );

    drop_zone(ui, msgs);
    ui.add_space(t::SPACE_4);

    if onboarding.scanning {
        ui.label(
            egui::RichText::new("Looking for projects on this machine…")
                .weak()
                .small(),
        );
    } else if onboarding.projects.is_empty() {
        ui.label(
            egui::RichText::new("No repos found — drop a folder above, or Continue.")
                .weak()
                .small(),
        );
    } else {
        ScrollArea::vertical()
            .max_height(240.0)
            .id_salt("onboarding_projects")
            .show(ui, |ui| {
                for path in &onboarding.projects {
                    let selected = onboarding
                        .project
                        .as_ref()
                        .map(|chosen| chosen.display().to_string())
                        == Some(path.clone());
                    let row = list_row(ui, selected, |ui| {
                        ui.label(egui::RichText::new(path).monospace());
                    });
                    if row.clicked() {
                        msgs.push(Msg::OnboardingChooseProject(Some(
                            std::path::PathBuf::from(path),
                        )));
                    }
                }
            });
    }
}

/// The drop zone: a quiet framed area, gold-edged while folders hover
/// over the window (egui's own drag-and-drop input); a dropped folder
/// becomes the project. Nothing is accepted beyond a dropped path that
/// exists as a directory — a dropped file is ignored, not guessed about.
fn drop_zone(ui: &mut Ui, msgs: &mut Vec<Msg>) {
    let dropped = ui.ctx().input(|input| {
        input.raw.dropped_files.iter().find_map(|file| {
            let path = file.path();
            path.is_dir().then(|| path.to_path_buf())
        })
    });
    let hovering = !ui.ctx().input(|input| input.raw.hovered_files.is_empty());

    let stroke = if hovering {
        Stroke::new(1.5, t::GOLD_400)
    } else {
        Stroke::new(1.0, t::BORDER)
    };
    Frame::default()
        .fill(if hovering { t::GOLD_900 } else { t::SURFACE_1 })
        .corner_radius(t::RADIUS_MD as u8)
        .stroke(stroke)
        .inner_margin(t::SPACE_4 as i8)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical_centered(|ui| {
                ui.add_space(t::SPACE_2);
                ui.label(egui::RichText::new("Drop a folder here"));
                ui.label(
                    egui::RichText::new("The folder opens in Spiral when the flow is done.")
                        .weak()
                        .small(),
                );
                ui.add_space(t::SPACE_2);
            });
        });
    if let Some(path) = dropped {
        msgs.push(Msg::OnboardingChooseProject(Some(path)));
    }
}

// -- Three keys --------------------------------------------------------

/// The Keys screen (issue #50): ⌘K / ⌘D / ⌘R as three cards, then the
/// "Add shell integration" toggle — which only ever previews what it
/// would change (issue #50's hard line: no shell file is edited on this
/// flow's word, so the preview says that, in so many words).
fn keys(onboarding: &OnboardingState, ui: &mut Ui, msgs: &mut Vec<Msg>) {
    heading(
        ui,
        "Three keys",
        "The only keys worth memorizing — everything else finds you.",
    );

    for (cap, blurb) in [
        ("⌘K", "Command palette — find any item, run anything."),
        ("⌘D", "Details — the selected item, one glance."),
        ("⌘R", "Re-run — send the selected item again."),
    ] {
        Frame::default()
            .fill(t::SURFACE_2)
            .corner_radius(t::RADIUS_MD as u8)
            .stroke(Stroke::new(1.0, t::BORDER))
            .inner_margin(t::SPACE_3 as i8)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    keycap(ui, cap);
                    ui.label(egui::RichText::new(blurb));
                });
            });
        ui.add_space(t::SPACE_2);
    }

    let mut on = onboarding.shell_integration;
    // Same caller-owned pattern as the Shell screen's toggle: the
    // component flips its own copy on a click; the caller compares
    // values.
    let _response = toggle(ui, &mut on, "Add shell integration");
    if on != onboarding.shell_integration {
        msgs.push(Msg::OnboardingToggleShellIntegration);
    }

    // The preview, and never the change: what a later installer would
    // touch. Nothing here writes anything, anywhere.
    ui.add_space(t::SPACE_2);
    Frame::default()
        .fill(t::SURFACE_1)
        .corner_radius(t::RADIUS_MD as u8)
        .stroke(Stroke::new(1.0, t::BORDER))
        .inner_margin(t::SPACE_3 as i8)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let lines: &[&str] = if onboarding.shell_integration {
                &[
                    "// preview — on your confirm, and only then,",
                    "// Spiral adds its keys to your shell's config",
                    "// (for example ~/.zshrc). Nothing is written here.",
                ]
            } else {
                &[
                    "// preview — off: Spiral will not touch any shell file.",
                    "// Turning it on above shows what would be added.",
                ]
            };
            for line in lines {
                ui.label(egui::RichText::new(*line).monospace().weak());
            }
        });
}

// -- Ready -------------------------------------------------------------

/// The Ready screen (issue #50): the checklist of every choice, the
/// flow's own progress bar standing at 100%, and "Open Spiral" — the
/// door out, carrying every choice into the settings file on the fold's
/// [`Msg::OnboardingFinished`].
fn ready(onboarding: &OnboardingState, ui: &mut Ui) {
    heading(
        ui,
        "Ready",
        "Everything below is chosen, changeable later in the settings.",
    );

    for line in checklist(onboarding) {
        ui.label(
            egui::RichText::new(line)
                .weak()
                .size(crate::theme::tokens::TYPE_BODY_SIZE),
        );
        ui.add_space(t::SPACE_1);
    }

    ui.add_space(t::SPACE_4);
    let _ = spiral_progress_bar(ui, 1.0);
}
