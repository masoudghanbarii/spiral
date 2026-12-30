//! The canvas's trigger chips, a step's ways out in its settings, and the
//! handle that widens the YAML panel (#4959 W51, W75, W55).

use crate::look::px;
use gpui::prelude::*;
use gpui::{div, rgb, SharedString, Window};
use spiral_core::factory_line::canvas::{Mode, Place};

use crate::kit::press::{press, Feel};
use crate::kit::Tip;
use crate::screens::factory::{Act, Settings, View};
use crate::shell::{acts, OnAction, ShellAction};
use crate::theme::{
    BORDER, BORDER_STRONG, CAPTION_LINE, CAPTION_SIZE, RADIUS_CONTROL, TEXT, TEXT_MUTED, TEXT_SOFT,
};

/// The frame's chip letters have no token.
const SMALL_SIZE: f32 = 10.5;
/// The width of the strip that takes hold of the panel's side.
const HANDLE: f32 = 7.0;

/// A thing the settings can do to a step's ways out.
#[derive(Debug, Clone)]
pub struct Action {
    pub label: SharedString,
    pub tip: SharedString,
    /// The keys are on it.
    pub focused: bool,
}

/// The panel's side, while the mouse has it.
pub struct PanelDrag;

impl Render for PanelDrag {
    fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
        div()
    }
}

/// How the line's triggers work: a lit chip says what the file says and opens
/// it there; an unlit one adds the trigger that works that way.
pub fn chips(view: &View, on: &OnAction) -> impl IntoElement {
    let modes = view
        .canvas
        .cards
        .iter()
        .find(|card| card.place == Place::Trigger)
        .map_or(&[][..], |card| &card.modes);
    let chip = |at: usize, mode: Mode, id: &'static str, sign: &str, name: &str, key: &str| {
        // The frame draws the first chip taller than the others.
        let height = if at == 0 { 23.0 } else { 19.0 };
        let has = modes.iter().find(|(one, _)| *one == mode);
        let words = match has {
            Some((_, words)) => format!("{sign} {words}"),
            None => format!("+ {name}"),
        };
        let tip = SharedString::from(match has {
            Some(_) => format!("Change this trigger in the file ({key})"),
            None => format!(
                "Add a trigger that works by {} ({key})",
                name.to_lowercase()
            ),
        });
        let part = div()
            .debug_selector(move || id.into())
            .flex()
            .items_center()
            .h(px(height))
            .px(px(8.0))
            .border_1()
            .border_color(rgb(if has.is_some() { BORDER_STRONG } else { BORDER }))
            .rounded(px(height / 2.0))
            .text_size(px(SMALL_SIZE))
            .text_color(rgb(if has.is_some() { TEXT_SOFT } else { TEXT_MUTED }))
            .child(words);
        div()
            .id(("factory-mode-tip", at))
            .ml(px(8.0))
            .flex_shrink_0()
            .tooltip(move |_, cx| cx.new(|_| Tip(tip.clone())).into())
            .child(acts(
                id,
                on,
                ShellAction::Factory(Act::Trigger(mode)),
                Feel::Fitted(height / 2.0),
                part,
            ))
    };
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .child(chip(
            0,
            Mode::Event,
            "factory-mode-event",
            "⚡",
            "Event",
            "E",
        ))
        .child(chip(
            1,
            Mode::Polling,
            "factory-mode-polling",
            "◷",
            "Polling",
            "P",
        ))
        .child(chip(
            2,
            Mode::Schedule,
            "factory-mode-schedule",
            "◷",
            "Schedule",
            "S",
        ))
}

/// A step's ways out and what can be done to them.
pub fn outputs(open: &Settings, on: &OnAction) -> impl IntoElement {
    let caption = || {
        div()
            .text_size(px(CAPTION_SIZE))
            .line_height(px(CAPTION_LINE))
    };
    let listed = open.outputs.iter().map(|(out, to)| {
        caption()
            .text_color(rgb(TEXT_SOFT))
            .child(format!("{out} → {to}"))
    });
    let buttons = open.actions.iter().enumerate().map(|(at, action)| {
        let tip = action.tip.clone();
        let words = div()
            .debug_selector(move || format!("factory-output-{at}"))
            .mt(px(4.0))
            .px(px(10.0))
            .py(px(3.0))
            .border_1()
            .border_color(rgb(if action.focused {
                BORDER_STRONG
            } else {
                BORDER
            }))
            .rounded(px(RADIUS_CONTROL))
            .text_color(rgb(TEXT))
            .child(action.label.clone());
        div()
            .id(("factory-output-tip", at))
            .tooltip(move |_, cx| cx.new(|_| Tip(tip.clone())).into())
            .child(acts(
                ("factory-output", at),
                on,
                ShellAction::Factory(Act::Output(at)),
                Feel::Fitted(RADIUS_CONTROL),
                words,
            ))
    });
    div()
        .flex()
        .flex_col()
        .mt(px(14.0))
        .when(!open.outputs.is_empty(), |all| {
            all.child(caption().text_color(rgb(TEXT_MUTED)).child("Outputs"))
        })
        .children(listed)
        .children(buttons)
}

/// The strip at the YAML panel's left side: dragged, it sets the width; a
/// double click gives the drawn width back.
pub fn handle(on: &OnAction) -> impl IntoElement {
    let reset = on.clone();
    let part = div()
        .id("factory-panel-handle")
        .debug_selector(|| "factory-panel-handle".into())
        .absolute()
        .left_0()
        .top_0()
        .bottom_0()
        .w(px(HANDLE))
        .occlude()
        .on_drag(PanelDrag, |_, _, _, cx| cx.new(|_| PanelDrag))
        .tooltip(|_, cx| {
            cx.new(|_| Tip("Drag to resize ([ and ]). Double-click for the usual width.".into()))
                .into()
        });
    press(part, Feel::Fitted(0.0), move |click, window, cx| {
        if click.click_count() > 1 {
            reset(ShellAction::Factory(Act::ResetPanel), window, cx)
        }
    })
    .cursor_col_resize()
}
