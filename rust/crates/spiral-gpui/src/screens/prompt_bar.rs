//! The bar at the foot of the Terminal and the conversation: a line of
//! hints, the prompt, and chips that tell where it runs.

use gpui::prelude::*;
use gpui::SharedString;
use gpui::{div, rgb};

use crate::agent_prefs;
use crate::kit::press::Feel;
use crate::kit::{compact_button, mono_chip, ButtonKind};
use crate::look::px;
use crate::prefs::{self, Switch};
use crate::session::{Act, Menu};
use crate::shell::{
    acts, acts_clicked, clicked_on, tipped, Field, OnAction, SearchText, ShellAction,
    WorkingTree,
};
use crate::theme::RADIUS_CONTROL;
use crate::theme::{
    BORDER, CAPTION_SIZE, CODE_SIZE, FONT_MONO, GOLD400, RADIUS_MD, SPACE_S2, SPACE_S4, SURFACE1,
    TEXT, TEXT_MUTED,
};

pub(super) fn prompt_bar(
    hints: [SharedString; 4],
    placeholder: &'static str,
    prompt: &SearchText,
    field: Field,
    chips: impl IntoElement,
    on: &OnAction,
) -> impl IntoElement {
    let hinted = agent_prefs::current().hints;
    let placeholder = if hinted { placeholder } else { "" };
    let tip = match field {
        Field::Command => "Return runs it in your shell; ↑ and ⌃R bring back earlier commands",
        _ => "Return sends it to the agent",
    };
    div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .pt(px(14.0))
        .px(px(48.0))
        .pb(px(18.0))
        .border_t_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .when(hinted, |bar| {
            bar.child(
                div()
                    .debug_selector(|| "prompt-hints".into())
                    .flex()
                    .flex_row()
                    .gap(px(SPACE_S4))
                    .mb(px(10.0))
                    .text_size(px(CAPTION_SIZE))
                    .line_height(px(14.0))
                    .text_color(rgb(TEXT_MUTED))
                    .children(hints),
            )
        })
        .child(
            middle_pastes(field, on).child(tipped(
                "prompt-tip",
                tip,
                {
                    let (prompt, measure) = prompt.measured(placeholder, false);
                    acts_clicked(
                        "prompt",
                        on,
                        measure,
                        clicked_on(field),
                        div()
                            .debug_selector(|| "prompt-line".into())
                            .w_full()
                            .border_l_2()
                            .border_color(rgb(GOLD400))
                            .pl(px(10.0))
                            .font_family(FONT_MONO)
                            .text_size(px(CODE_SIZE))
                            .line_height(px(17.0))
                            .text_color(rgb(TEXT))
                            .child(prompt),
                    )
                },
            )),
        )
        .child(chips)
}

/// The command line's frame, which hears a middle click while that is on.
fn middle_pastes(field: Field, on: &OnAction) -> gpui::Div {
    let pastes = field == Field::Command && prefs::on(Switch::MiddlePaste);
    let on = on.clone();
    div().flex().flex_col().when(pastes, |line| {
        line.on_mouse_down(gpui::MouseButton::Middle, move |_, window, cx| {
            on(ShellAction::MiddlePaste, window, cx)
        })
    })
}

/// A chip that does something when clicked, and says what.
pub(super) fn chip_button(
    id: &'static str,
    tip: &'static str,
    act: Act,
    chip: impl IntoElement,
    on: &OnAction,
) -> impl IntoElement {
    tipped(
        id,
        tip,
        acts(
            id,
            on,
            ShellAction::Session(act),
            Feel::Fitted(RADIUS_CONTROL),
            chip,
        ),
    )
}

/// The row of chips, begun with the folder and its branch.
pub(super) fn tree_chips(tree: Option<&WorkingTree>, on: &OnAction) -> gpui::Div {
    let folder = tree.map_or_else(|| "No folder".into(), |tree| tree.path.clone());
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(SPACE_S2))
        .mt(px(12.0))
        .child(chip_button(
            "folder-chip",
            "Folder: choose where this session works",
            Act::Open(Menu::Folder),
            mono_chip(format!("▣ {folder}").into()),
            on,
        ))
        .when_some(tree, |chips, tree| {
            let branch = match &tree.branch {
                Some(branch) => branch.clone(),
                None if tree.git => "detached".into(),
                None => "no git".into(),
            };
            chips.child(chip_button(
                "branch-chip",
                "Branch: see and switch branches",
                Act::Open(Menu::Branch),
                mono_chip(format!("⎇ {branch}").into()),
                on,
            ))
        })
}

pub(super) fn stop_button(
    id: &'static str,
    label: SharedString,
    action: ShellAction,
    on: &OnAction,
) -> impl IntoElement {
    div().ml_auto().child(tipped(
        id,
        "Stop what is running",
        acts(
            id,
            on,
            action,
            Feel::Fitted(RADIUS_MD),
            compact_button(label, ButtonKind::Secondary, 12.0, 4.0),
        ),
    ))
}
