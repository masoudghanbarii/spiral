//! The Kite frame "Project - Factory YAML"
//! (`0b3cfd01-5b4c-4bb1-80e9-5f461109b6fa`): the factory line's file, to
//! write in, beside what is known about it. It is the same draft the canvas
//! draws; `spiral_core::factory_line::writing` knows the keys.

use std::collections::BTreeMap;
use std::ops::Range;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    canvas, div, fill, font, point, rgb, size, Bounds, CursorStyle, DispatchPhase, FontWeight,
    HitboxBehavior, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Rgba,
    ScrollHandle, ShapedLine, SharedString, TextAlign, TextRun, Window,
};
use spiral_core::connectors::grants::{self, Reached};
use spiral_core::connectors::{Connection, Reach};
use spiral_core::factory_line::canvas::Place;
use spiral_core::factory_line::draft::Draft;
use spiral_core::factory_line::writing::{self, Caret, Part};
use spiral_core::factory_line::{Line, Step, FILE_NAME};

use crate::kit::letters::Letters;
use crate::kit::press::Feel;
use crate::kit::{colored, mixed};
use crate::layout::{Panel, FRAME_WIDTH};
use crate::look::px;
use crate::screens::factory::Act;
use crate::shell::{acts, acts_said, framed_screen, inert, OnAction, ShellAction, TitleBarStatus};
use crate::theme::{
    ALPHA_GOLD_SELECTION, BORDER, CAPTION_LINE, CAPTION_SIZE, FONT_DISPLAY, FONT_MONO, FONT_UI,
    GOLD400, GOLD500, GROUND, HEADING_WEIGHT, LABEL_SIZE, ON_GOLD, RADIUS_CONTROL, RADIUS_MD,
    SUCCESS, SURFACE1, SURFACE2, TEXT, TEXT_MUTED, TEXT_SOFT, TITLE_WEIGHT, WARNING,
};

/// The frame's sizes that have no token.
const HEAD_SIZE: f32 = 20.0;
const DOT: f32 = 4.0;
const PANEL_RADIUS: f32 = 10.0;
/// One line of the file, and what stands before its text.
pub const ROW: f32 = 17.5;
const EDGE: f32 = 2.0;
const NUMBER: f32 = 38.0;
const MARK: f32 = 16.0;
const GUTTER: f32 = EDGE + NUMBER + MARK;
/// How wide a letter is about; only for how far the file scrolls sideways.
pub const LETTER: f32 = 7.2;

/// What the screen shows.
#[derive(Debug, Clone, Default)]
pub struct View {
    /// The validation panel's width, while it stands beside the file.
    pub facts: Option<f32>,
    pub project: SharedString,
    pub text: SharedString,
    pub caret: Caret,
    /// The caret is in the dark half of its blink, or the keys go elsewhere.
    pub caret_dark: bool,
    pub line: Line,
    pub shared: bool,
    pub picked: Option<Place>,
    /// The lines of the picked step, from 0, and of each running one.
    pub picked_lines: Option<Range<usize>>,
    pub live_lines: Vec<Range<usize>>,
    /// What each running step is doing.
    pub live: BTreeMap<String, SharedString>,
    /// The steps that go no further by themselves, and why.
    pub held: BTreeMap<String, SharedString>,
    /// The steps the newest run got through, done or failed.
    pub past: BTreeMap<String, SharedString>,
    /// The newest run's record does not read.
    pub unread: bool,
    /// There is a run whose proof can be saved.
    pub ran: bool,
    /// What each step may touch: whether it may now, and its words. The list
    /// shows in the steps' place.
    pub scopes: Vec<(SharedString, Vec<(bool, SharedString)>)>,
    pub scopes_shown: bool,
    /// What is wrong, each with its line from 0.
    pub problems: Vec<(Option<usize>, SharedString)>,
    pub branch: Option<SharedString>,
    /// The lines, from 0, the last commit does not have, and how many of its
    /// own are gone. `None` when the file is in no commit.
    pub changed: Option<(Vec<usize>, usize)>,
    pub unsaved: bool,
}

pub fn factory_yaml(view: &View, scroll: &ScrollHandle, on: &OnAction) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .font_family(FONT_UI)
        .bg(rgb(GROUND))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.0))
                .h_full()
                .debug_selector(|| "primary".into())
                .child(header(view, on))
                .child(file_head(view))
                .child(file(view, scroll, on)),
        )
        .children(view.facts.map(|width| facts(view, width, on)))
}

/// What each step may touch, for the list.
pub fn scopes_of(all: &[Reached]) -> Vec<(SharedString, Vec<(bool, SharedString)>)> {
    let rows = all.iter().map(|row| {
        let needs = row.needs.iter().map(|need| {
            let lack = row.blocked.iter().find(|lack| lack.need == *need);
            match lack {
                Some(lack) => (false, lack.to_string().into()),
                None => (true, need.to_string().into()),
            }
        });
        (row.step.clone().into(), needs.collect())
    });
    rows.collect()
}

fn header(view: &View, on: &OnAction) -> impl IntoElement {
    let words = |bold: bool| {
        div()
            .flex_shrink_0()
            .py(px(6.0))
            .rounded(px(RADIUS_MD))
            .text_size(px(LABEL_SIZE))
            .line_height(px(15.0))
            .when(bold, |words| {
                words.font_weight(FontWeight(HEADING_WEIGHT as f32))
            })
    };
    let sync = match view.problems.is_empty() {
        true => "Canvas ⇄ YAML · in sync",
        false => "Canvas ⇄ YAML · see the problem",
    };
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .items_start()
        .gap(px(16.0))
        .pt(px(18.0))
        .px(px(24.0))
        .pb(px(12.0))
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .child(
                    div()
                        .font_family(FONT_DISPLAY)
                        .font_weight(FontWeight(TITLE_WEIGHT as f32))
                        .text_size(px(HEAD_SIZE))
                        .line_height(px(26.0))
                        .text_color(rgb(TEXT))
                        .child("Factory YAML"),
                )
                .child(
                    div()
                        .mt(px(4.0))
                        .truncate()
                        .text_size(px(LABEL_SIZE))
                        .line_height(px(15.0))
                        .text_color(rgb(TEXT_MUTED))
                        .child(format!(
                            "{} · the factory line as code - canvas and file round-trip{}",
                            view.project,
                            if view.unsaved { " · not saved" } else { "" }
                        )),
                ),
        )
        .child(acts_said(
            "yaml-canvas",
            on,
            ShellAction::Factory(Act::ShowCanvas),
            Feel::Fitted(RADIUS_MD),
            "Back to the canvas (⌘⇧Y)",
            words(false)
                .px(px(12.0))
                // The frame's ⇄ makes its line this much taller.
                .line_height(px(18.0))
                .border_1()
                .border_color(rgb(BORDER))
                .bg(rgb(SURFACE2))
                .text_color(rgb(TEXT_SOFT))
                .child(sync),
        ))
        .child(acts_said(
            "yaml-save",
            on,
            ShellAction::Factory(Act::Save),
            Feel::Gold(RADIUS_MD),
            "Write the file (⌘S)",
            words(true)
                .px(px(14.0))
                .bg(rgb(GOLD500))
                .text_color(rgb(ON_GOLD))
                .child("Save blueprint"),
        ))
}

fn file_head(view: &View) -> impl IntoElement {
    let part = |color: u32, words: SharedString| {
        div()
            .flex_shrink_0()
            .whitespace_nowrap()
            .text_color(rgb(color))
            .child(words)
    };
    let state = match view.problems.len() {
        0 if view.text.trim().is_empty() => part(TEXT_MUTED, "no line yet".into()),
        0 => part(SUCCESS, "✓ schema valid · v1".into()),
        1 => part(WARNING, "⚠ 1 problem".into()),
        count => part(WARNING, format!("⚠ {count} problems").into()),
    };
    let changes = match &view.changed {
        Some((added, gone)) => match added.len().max(*gone) {
            0 => "no changes".to_string(),
            1 => "1 line changed".into(),
            count => format!("{count} lines changed"),
        },
        None => "not in Git yet".into(),
    };
    let git = match &view.branch {
        Some(branch) => format!("⎇ {branch} · {changes}"),
        None => changes,
    };
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .gap(px(10.0))
        .mx(px(24.0))
        .h(px(32.0))
        .px(px(13.0))
        .overflow_hidden()
        .border_1()
        .border_b_0()
        .border_color(rgb(BORDER))
        .rounded_t(px(PANEL_RADIUS))
        .bg(rgb(SURFACE2))
        .font_family(FONT_MONO)
        .text_size(px(LABEL_SIZE))
        .line_height(px(16.0))
        .child(part(TEXT, FILE_NAME.into()))
        .child(state)
        .when_some(view.line.template(), |head, name| {
            head.child(part(TEXT_MUTED, format!("template: {name}").into()))
        })
        .child(part(TEXT_MUTED, git.into()).ml_auto())
}

fn file(view: &View, scroll: &ScrollHandle, on: &OnAction) -> impl IntoElement {
    let rows = view.text.split('\n').count();
    let widest = view.text.lines().map(|line| line.chars().count()).max();
    let width = GUTTER + LETTER * widest.unwrap_or_default() as f32 + 24.0;
    div()
        .id("yaml-file")
        .flex_1()
        .min_h(px(0.0))
        .mx(px(24.0))
        .mb(px(24.0))
        .pt(px(11.0))
        .pb(px(12.0))
        .border_1()
        .border_color(rgb(BORDER))
        .rounded_b(px(PANEL_RADIUS))
        .bg(rgb(SURFACE1))
        .track_scroll(scroll)
        .overflow_scroll()
        .child(
            div()
                .min_w_full()
                .w(px(width))
                .h(px(ROW * rows as f32))
                .child(text(Rc::new(view.clone()), on.clone())),
        )
}

/// A line's color runs.
fn runs(line: &str) -> Vec<TextRun> {
    let parts = writing::parts(line).into_iter().map(|(part, kind)| {
        let color = match kind {
            Part::Key => TEXT_SOFT,
            Part::Value => TEXT,
            Part::Colon | Part::Comment => TEXT_MUTED,
        };
        run(part.len(), color)
    });
    parts.collect()
}

fn run(len: usize, color: u32) -> TextRun {
    TextRun {
        len,
        font: font(FONT_MONO),
        color: rgb(color).into(),
        background_color: None,
        underline: None,
        strikethrough: None,
    }
}

fn shape(words: &str, runs: &[TextRun], window: &Window) -> ShapedLine {
    let words = words.to_string().into();
    let system = window.text_system();
    system.shape_line(words, px(LABEL_SIZE), runs, None)
}

/// The lines in view, the caret and the selection, painted at once; and the
/// mouse, which puts the caret between two letters.
fn text(view: Rc<View>, on: OnAction) -> impl IntoElement {
    canvas(
        |bounds, window, cx| {
            // Held down since it was pressed here: a hitbox lives for one
            // frame, a drag for many.
            let held = window.use_keyed_state("yaml-held", cx, |_, _| false);
            (window.insert_hitbox(bounds, HitboxBehavior::Normal), held)
        },
        move |bounds, (hitbox, held), window, cx| {
            window.set_cursor_style(CursorStyle::IBeam, &hitbox);
            let seen = window.content_mask().bounds;
            let first = ((seen.top() - bounds.top()) / px(ROW)).max(0.0) as usize;
            let last = ((seen.bottom() - bounds.top()) / px(ROW)).max(0.0) as usize;
            let left = bounds.left() + px(GUTTER);
            let selection = view.caret.selection();
            let mut start = 0;
            for (at, line) in view.text.split('\n').enumerate() {
                let end = start + line.len();
                if at > last {
                    break;
                }
                if at >= first {
                    let bare = line.trim_end_matches('\r');
                    let top = bounds.top() + px(ROW * at as f32);
                    let row =
                        Bounds::new(point(bounds.left(), top), size(bounds.size.width, px(ROW)));
                    gutter(&view, at, row, window, cx);
                    let shaped = shape(bare, &runs(bare), window);
                    let x = |place: usize| {
                        left + shaped.x_for_index(place.saturating_sub(start).min(bare.len()))
                    };
                    if selection.start < selection.end
                        && selection.start <= end
                        && selection.end > start
                    {
                        // A selected line ending shows as half a letter.
                        let more = if selection.end > end {
                            LETTER / 2.0
                        } else {
                            0.0
                        };
                        let from = x(selection.start);
                        let wide = x(selection.end) - from + px(more);
                        let over = Bounds::new(point(from, top), size(wide, px(ROW)));
                        let gold: Rgba = rgb(GOLD400).opacity(ALPHA_GOLD_SELECTION);
                        window.paint_quad(fill(over, gold));
                    }
                    // A line that cannot be painted is left out.
                    let origin = point(left, top);
                    let _ = shaped.paint(origin, px(ROW), TextAlign::Left, None, window, cx);
                    if !view.caret_dark && (start..=end).contains(&view.caret.at) {
                        let bar = point(x(view.caret.at) - px(0.5), top + px(1.0));
                        let bar = Bounds::new(bar, size(px(1.5), px(ROW - 2.0)));
                        window.paint_quad(fill(bar, rgb(GOLD400)));
                    }
                }
                start = end + 1;
            }
            mouse(view, on, bounds, (hitbox, held), window);
        },
    )
    .size_full()
}

fn gutter(view: &View, at: usize, row: Bounds<Pixels>, window: &mut Window, cx: &mut gpui::App) {
    let live = view.live_lines.iter().any(|lines| lines.contains(&at));
    let picked = view.picked_lines.as_ref();
    let picked = picked.is_some_and(|lines| lines.contains(&at));
    if live || picked {
        window.paint_quad(fill(row, rgb(SURFACE2)));
        let edge = Bounds::new(row.origin, size(px(EDGE), row.size.height));
        window.paint_quad(fill(edge, rgb(if live { GOLD500 } else { TEXT_MUTED })));
    }
    let new = view.changed.as_ref();
    let new = new.is_some_and(|(lines, _)| lines.binary_search(&at).is_ok());
    let wrong = view.problems.iter().any(|(line, _)| *line == Some(at));
    let opens = view.live_lines.iter().any(|lines| lines.start == at);
    let mark = match (wrong, opens, new) {
        (true, _, _) => Some(("⚠", WARNING)),
        (_, true, _) => Some(("●", GOLD500)),
        (_, _, true) => Some(("+", if live { GOLD500 } else { SUCCESS })),
        _ => None,
    };
    let number = (at + 1).to_string();
    let number = shape(&number, &[run(number.len(), TEXT_MUTED)], window);
    let right = row.origin + point(px(EDGE + NUMBER - 10.0) - number.width(), px(0.0));
    let _ = number.paint(right, px(ROW), TextAlign::Left, None, window, cx);
    if let Some((sign, color)) = mark {
        let sign = shape(sign, &[run(sign.len(), color)], window);
        let place = row.origin + point(px(EDGE + NUMBER), px(0.0));
        let _ = sign.paint(place, px(ROW), TextAlign::Left, None, window, cx);
    }
}

fn mouse(
    view: Rc<View>,
    on: OnAction,
    bounds: Bounds<Pixels>,
    (hitbox, held): (gpui::Hitbox, gpui::Entity<bool>),
    window: &mut Window,
) {
    let place = Rc::new(move |mouse: gpui::Point<Pixels>, window: &Window| {
        let row = ((mouse.y - bounds.top()) / px(ROW)).max(0.0) as usize;
        let mut start = 0;
        for (at, line) in view.text.split('\n').enumerate() {
            let bare = line.trim_end_matches('\r');
            if at == row {
                let shaped = shape(bare, &runs(bare), window);
                let x = mouse.x - bounds.left() - px(GUTTER);
                return start + shaped.closest_index_for_x(x.max(px(0.0)));
            }
            start += line.len() + 1;
        }
        view.text.len()
    });
    window.on_mouse_event({
        let (on, place, held) = (on.clone(), place.clone(), held.clone());
        move |event: &MouseDownEvent, phase, window, cx| {
            let left = event.button == MouseButton::Left;
            if phase != DispatchPhase::Bubble || !left || !hitbox.is_hovered(window) {
                return;
            }
            let at = place(event.position, window);
            let act = match event.click_count {
                0 | 1 => Act::Point(at, event.modifiers.shift),
                count => Act::Take(at, count > 2),
            };
            held.write(cx, true);
            on(ShellAction::Factory(act), window, cx);
        }
    });
    window.on_mouse_event({
        let held = held.clone();
        move |event: &MouseMoveEvent, phase, window, cx| {
            if phase == DispatchPhase::Capture && *held.read(cx) && event.dragging() {
                let at = place(event.position, window);
                on(ShellAction::Factory(Act::Point(at, true)), window, cx);
            }
        }
    });
    window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
        if phase == DispatchPhase::Capture && *held.read(cx) {
            held.write(cx, false);
        }
    });
}

/// What is known about the file, at its right.
pub fn facts(view: &View, width: f32, on: &OnAction) -> impl IntoElement {
    let title = |words: &'static str, below: f32| {
        div().mb(px(below)).child(
            Letters {
                family: FONT_UI,
                size: CAPTION_SIZE,
                weight: 400.0,
                color: TEXT_MUTED,
                line: CAPTION_LINE,
                spacing: 1.2,
                centered: false,
            }
            .set(words),
        )
    };
    let card = || {
        div()
            .pt(px(9.0))
            .pb(px(11.0))
            .px(px(12.0))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded(px(RADIUS_MD))
            .text_size(px(LABEL_SIZE))
            .line_height(px(18.0))
            .text_color(rgb(TEXT_SOFT))
    };
    let empty = view.text.trim().is_empty();
    let validation = match view.problems.first() {
        None if empty => colored(
            FONT_UI,
            400,
            vec![("Nothing to check: there is no line yet.".into(), TEXT_SOFT)],
        ),
        None => colored(
            FONT_UI,
            400,
            vec![
                ("✓ Valid".into(), SUCCESS),
                (
                    " against spiral factory schema v1. Unknown blocks and missing gates fail \
                     here, before a run starts."
                        .into(),
                    TEXT_SOFT,
                ),
            ],
        ),
        Some((line, words)) => {
            let place = line.map_or(String::new(), |line| format!("Line {}: ", line + 1));
            let more = match view.problems.len() {
                1 => String::new(),
                count => format!(" And {} more.", count - 1),
            };
            let first = format!("⚠ {place}");
            colored(
                FONT_UI,
                400,
                vec![
                    (first.into(), WARNING),
                    (format!("{words}{more}").into(), TEXT_SOFT),
                ],
            )
        }
    };
    let ui = |words: &str, color| (SharedString::from(words.to_string()), FONT_UI, color);
    let mono = |words: &str, color| (SharedString::from(words.to_string()), FONT_MONO, color);
    let template = match view.line.template() {
        _ if empty => mixed(vec![ui(
            "Write a line here, or choose a template on the canvas.",
            TEXT_SOFT,
        )]),
        Some(name) if view.shared => mixed(vec![
            ui("Follows ", TEXT_SOFT),
            mono(name, TEXT),
            ui(
                ". Edit the file and it becomes this project's own line; template updates stop \
                 applying.",
                TEXT_SOFT,
            ),
        ]),
        Some(name) => mixed(vec![
            ui("Started from ", TEXT_SOFT),
            mono(name, TEXT),
            ui(
                ". This is the project's own line now; template updates do not apply.",
                TEXT_SOFT,
            ),
        ]),
        None => mixed(vec![ui(
            "This line starts from no template. It is the project's own.",
            TEXT_SOFT,
        )]),
    };
    let secrets = mixed(vec![
        ui("Secrets are ", TEXT_SOFT),
        ui("references and scopes", TEXT),
        ui(", never values. ", TEXT_SOFT),
        mono("scope:github-pr", TEXT_SOFT),
        ui(" grants the step, the file holds no key.", TEXT_SOFT),
    ]);
    let steps = view.line.steps.iter().enumerate();
    let steps: Vec<_> = match view.scopes_shown {
        true => view
            .scopes
            .iter()
            .map(|row| scope_row(row).into_any_element())
            .collect(),
        false => steps
            .map(|(at, step)| step_row(view, at, step, on).into_any_element())
            .collect(),
    };
    let (list, about) = match (view.scopes_shown, view.scopes.is_empty()) {
        (false, _) => ("STEPS → TRACE", "Each step id is a node in the run trace."),
        (true, false) => (
            "STEPS → SCOPES",
            "What each step may touch in this project.",
        ),
        (true, true) => ("STEPS → SCOPES", "No step of this line touches a service."),
    };
    div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .w(px(width))
        .h_full()
        .py(px(18.0))
        .px(px(16.0))
        .gap(px(14.0))
        .border_l_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .child(
            div()
                .flex_shrink_0()
                .child(title("VALIDATION", 8.0))
                .child(card().bg(rgb(SURFACE2)).child(validation)),
        )
        .child(
            div()
                .flex_shrink_0()
                .child(title("TEMPLATE", 8.0))
                .child(card().bg(rgb(SURFACE2)).child(template)),
        )
        .child(div().flex_shrink_0().child(title("SYNC", 8.0)).child(
            card().bg(rgb(SURFACE2)).child(
                "Drag blocks on the canvas, this file changes. Edit this file in Git, the \
                     canvas changes. One source of truth, in your repo.",
            ),
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.0))
                .child(title(list, 4.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .mb(px(6.0))
                        .text_size(px(CAPTION_SIZE))
                        .line_height(px(CAPTION_LINE))
                        .text_color(rgb(TEXT_MUTED))
                        .child(div().flex_1().min_w(px(0.0)).child(about))
                        .when(view.ran && !view.scopes_shown, |line| {
                            line.child(acts_said(
                                "yaml-proof",
                                on,
                                ShellAction::Factory(Act::SaveProof),
                                Feel::Fitted(RADIUS_CONTROL),
                                "Save the newest run's proof to a file",
                                div().text_color(rgb(TEXT_SOFT)).child("Save proof"),
                            ))
                        }),
                )
                .child(
                    div()
                        .id("yaml-steps")
                        .flex_1()
                        .min_h(px(0.0))
                        .overflow_y_scroll()
                        .children(steps),
                ),
        )
        .child(acts_said(
            "yaml-scopes",
            on,
            ShellAction::Factory(Act::Scopes),
            Feel::Fitted(RADIUS_MD),
            "What each step may touch, and back",
            card().flex_shrink_0().child(secrets),
        ))
}

fn scope_row((step, needs): &(SharedString, Vec<(bool, SharedString)>)) -> impl IntoElement {
    div()
        .py(px(6.0))
        .px(px(8.0))
        .line_height(px(16.0))
        .child(
            div()
                .font_family(FONT_MONO)
                .text_size(px(LABEL_SIZE))
                .text_color(rgb(TEXT))
                .child(step.clone()),
        )
        .children(needs.iter().map(|(may, words)| {
            let (sign, color) = match may {
                true => ("✓", SUCCESS),
                false => ("■", WARNING),
            };
            div()
                .flex()
                .flex_row()
                .gap(px(7.0))
                .text_size(px(CAPTION_SIZE))
                .text_color(rgb(if *may { TEXT_MUTED } else { WARNING }))
                .child(div().flex_shrink_0().text_color(rgb(color)).child(sign))
                .child(div().flex_1().min_w(px(0.0)).child(words.clone()))
        }))
}

fn step_row(view: &View, at: usize, step: &Step, on: &OnAction) -> impl IntoElement {
    let live = view.live.get(&step.id);
    let (state, color) = match (view.held.contains_key(&step.id), live) {
        (true, _) => ("■ blocked".into(), WARNING),
        (false, Some(live)) => (format!("● {live}").into(), GOLD500),
        (false, None) => match view.past.get(&step.id) {
            Some(word) if word.as_ref() == "failed" => (word.clone(), WARNING),
            Some(word) => (word.clone(), SUCCESS),
            None if view.unread => ("not read".into(), WARNING),
            None => (waits_for(step, view.ran), TEXT_MUTED),
        },
    };
    let said = format!("step-state-{}: {state}", step.id);
    let row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .py(px(6.0))
        .px(px(8.0))
        .rounded(px(RADIUS_CONTROL))
        .text_size(px(LABEL_SIZE))
        .line_height(px(16.0))
        .child(
            div()
                .flex_shrink_0()
                .size(px(DOT))
                .rounded_full()
                .bg(rgb(color)),
        )
        .child(
            div()
                .flex_shrink_0()
                .max_w(px(130.0))
                .truncate()
                .font_family(FONT_MONO)
                .text_color(rgb(TEXT))
                .child(step.id.clone()),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .truncate()
                .text_color(rgb(TEXT_MUTED))
                .child(step.block.clone()),
        )
        .child(
            div()
                .flex_shrink_0()
                .max_w(px(110.0))
                .truncate()
                .text_size(px(CAPTION_SIZE))
                .text_color(rgb(color))
                .debug_selector(move || said)
                .child(state),
        );
    acts(
        ("yaml-step", at),
        on,
        ShellAction::Factory(Act::Pick(Place::Step(step.id.clone()))),
        Feel::Fitted(RADIUS_CONTROL),
        row,
    )
}

/// What the file says a step waits for, or is: the last thing in its row
/// while no run has got to it.
fn waits_for(step: &Step, ran: bool) -> SharedString {
    if let Some(after) = step.text("after") {
        return format!("after {after}").into();
    }
    if let Some(channel) = step.text("channel") {
        return channel.to_string().into();
    }
    let requires = step.words("requires");
    if let Some(fact) = requires.iter().find(|name| name.ends_with("-green")) {
        return format!("requires {fact}").into();
    }
    match step.block.starts_with("gate.") {
        true => "gate".into(),
        false if ran => "not run".into(),
        false => "no run yet".into(),
    }
}

/// The frame's file, with the spaces YAML needs and the frame leaves out.
const FRAME_FILE: &str = "# spiral.factory.yaml - the factory line as code
# Canvas ⇄ file round-trip. Schema-validated, diffable.
version: 1
name: standard-ship
template: shared/standard-ship  # or: own
trigger:
  type: prompt
steps:
  - id: build  # ● running now
    block: agent.coding
    agent: claude
    output: draft-pr
    integration: github  # or gitlab, same block
    secrets: [scope:github-pr] # reference, never a value
  - id: review-draft
    block: agent.review
    agent: review-agent
    on: draft-pr
  - id: mark-ready
    block: gate.mark-ready
    requires: [review-draft]
  - id: review-pr
    block: agent.review
    agent: pr-review-agent
    on: ready-pr
  - id: merge
    block: integration.merge
    requires: [review-pr, ci-green]
  - id: document
    block: agent.docs
    after: merge  # documentation after merge, by design
  - id: release
    block: integration.release
    requires: [document]
  - id: announce
    block: notify.slack
    channel: \"#shipped\"
    message: \"Shipped: {{release.version}}\"";

/// Snapshot subject: the frame. `wrong` shows what it does not: a selection,
/// a picked step and a file that cannot run.
pub struct Preview {
    pub wrong: bool,
    /// The steps' scopes, some granted and some not.
    pub scopes: bool,
}

impl Render for Preview {
    fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
        let mut draft = Draft::open(Some(FRAME_FILE.into()));
        let mut view = View {
            facts: Some(Panel::Facts.width(FRAME_WIDTH)),
            project: "spiral".into(),
            caret_dark: true,
            live_lines: draft.step_lines("build").into_iter().collect(),
            live: BTreeMap::from([("build".into(), "running".into())]),
            branch: Some("master".into()),
            changed: Some((vec![11, 12], 0)),
            ..View::default()
        };
        if self.wrong {
            let at = FRAME_FILE.find("gate.mark-ready").unwrap_or_default();
            draft.point(at, false);
            draft.point(at + 45, true);
            view.caret_dark = false;
            view.picked_lines = draft.step_lines("mark-ready");
            view.problems = vec![(Some(20), "There is no step `review-drafts`.".into())];
        }
        if self.scopes {
            let connected = |scopes: &[&str]| Connection {
                scopes: scopes.iter().map(|scope| scope.to_string()).collect(),
                reach: Reach::Shared,
                ..Connection::default()
            };
            let all = [
                ("github".to_string(), connected(&["github-pr"])),
                ("slack".to_string(), connected(&["slack-post"])),
            ];
            let rows = grants::reach(draft.line(), "github", "", &all.into());
            view.scopes = scopes_of(&rows);
            view.scopes_shown = true;
        }
        view.text = draft.text().to_string().into();
        view.caret = draft.caret;
        view.line = draft.line().clone();
        let scroll = ScrollHandle::new();
        let status = TitleBarStatus::Diff {
            added: 996,
            removed: 104,
        };
        framed_screen(Some(status), factory_yaml(&view, &scroll, &inert()))
    }
}
