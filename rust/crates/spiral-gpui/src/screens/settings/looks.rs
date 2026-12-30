//! The Appearance controls that change how the app looks
//! ([`crate::look`]): four switches and the zoom's list of sizes.

use gpui::prelude::*;
use gpui::{div, rgb, AnyElement};

use crate::kit::press::Feel;
use crate::kit::{menu_panel, select, switch};
use crate::look::{self, px, Look, ZOOMS};
use crate::shell::{acts, tipped, OnAction, ShellAction};
use crate::theme::{CAPTION_SIZE, GOLD400, RADIUS_CONTROL, RADIUS_LG, RADIUS_MD, TEXT_MUTED};

use super::{Node, Page, Part};

/// One of the wired controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Zoom,
    Compact,
    Jump,
    Dividers,
    Blink,
}

/// What a click or a key on one of them asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    /// Turn a switch over, or open or close the list of sizes.
    Press(Control),
    /// Take this size.
    Zoom(u16),
}

/// Where the keyboard stands among them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct View {
    pub cursor: Option<Control>,
    /// The list of sizes is open.
    pub sizes: bool,
}

/// In the order the Appearance tab shows them.
pub const ORDER: [Control; 5] = [
    Control::Zoom,
    Control::Compact,
    Control::Jump,
    Control::Dividers,
    Control::Blink,
];

/// The size the frame prints in the zoom's list.
const DRAWN_ZOOM: &str = "100%";

impl Control {
    fn id(self) -> &'static str {
        match self {
            Control::Zoom => "setting-zoom",
            Control::Compact => "setting-compact",
            Control::Jump => "setting-jump",
            Control::Dividers => "setting-dividers",
            Control::Blink => "setting-blink",
        }
    }

    fn tip(self) -> &'static str {
        match self {
            Control::Zoom => "Size of everything in the app (⌘=, ⌘-, ⌘0)",
            Control::Compact => "Less space around and inside the Terminal's blocks",
            Control::Jump => "A button to the end of a block that runs out of sight",
            Control::Dividers => "A rule between one block and the next",
            Control::Blink => "Whether the text caret blinks",
        }
    }

    /// Turn the switch over. The zoom is not a switch.
    pub fn toggle(self, look: &mut Look) {
        match self {
            Control::Compact => look.compact = !look.compact,
            Control::Jump => look.jump = !look.jump,
            Control::Dividers => look.dividers = !look.dividers,
            Control::Blink => look.blink = !look.blink,
            Control::Zoom => {}
        }
    }

    fn on(self, look: Look) -> bool {
        match self {
            Control::Compact => look.compact,
            Control::Jump => look.jump,
            Control::Dividers => look.dividers,
            Control::Blink => look.blink,
            Control::Zoom => false,
        }
    }
}

/// The wired switch a frame's toggle stands for.
pub(super) fn of_toggle(id: &str) -> Option<Control> {
    Some(match id {
        "appearance-input/compact-mode" => Control::Compact,
        "appearance-input/show-jump-to-bottom-of-block-button" => Control::Jump,
        "appearance-input/show-block-dividers" => Control::Dividers,
        "appearance-tabs/blinking-cursor" => Control::Blink,
        _ => return None,
    })
}

pub(super) fn is_zoom(choice: &str) -> bool {
    choice == DRAWN_ZOOM
}

/// The top part of the Appearance tab that holds `control`, to scroll to.
pub fn part_of(pages: &[&Page], control: Control) -> Option<usize> {
    fn holds(node: &Node, control: Control) -> bool {
        match &node.part {
            Part::Toggle { id, .. } => of_toggle(id) == Some(control),
            Part::Select(choice) => control == Control::Zoom && is_zoom(choice),
            Part::Group { nodes, .. } => nodes.iter().any(|node| holds(node, control)),
            _ => false,
        }
    }
    let mut parts = pages.iter().flat_map(|page| page.nodes.iter());
    parts.position(|node| holds(node, control))
}

/// Draw the keyboard's ring around a control, over it, so nothing moves.
fn ringed(view: View, control: Control, content: AnyElement) -> gpui::Div {
    let ring = (view.cursor == Some(control)).then(|| {
        div()
            .absolute()
            .top(px(-3.0))
            .bottom(px(-3.0))
            .left(px(-3.0))
            .right(px(-3.0))
            .rounded(px(RADIUS_LG))
            .border_2()
            .border_color(rgb(GOLD400))
            .debug_selector(move || format!("{}-focused", control.id()))
    });
    div().relative().child(content).children(ring)
}

/// A wired switch, showing what is in force.
pub(super) fn toggle(view: View, control: Control, on: &OnAction) -> AnyElement {
    let now = control.on(look::current());
    let feel = if now {
        Feel::Gold(RADIUS_LG)
    } else {
        Feel::Fitted(RADIUS_LG)
    };
    let press = ShellAction::Look(Act::Press(control));
    let content = acts(control.id(), on, press, feel, switch(now));
    ringed(
        view,
        control,
        tipped(control.id(), control.tip(), content).into_any_element(),
    )
    .into_any_element()
}

/// The zoom: the size in force, and under it the sizes while they are open.
pub(super) fn zoom(view: View, on: &OnAction) -> AnyElement {
    let control = Control::Zoom;
    let now = look::current().zoom;
    let press = ShellAction::Look(Act::Press(control));
    let closed = acts(
        control.id(),
        on,
        press,
        Feel::Fitted(RADIUS_MD),
        select(format!("{now}%").into()),
    );
    let sizes = view.sizes.then(|| {
        menu_panel()
            .debug_selector(|| "setting-zoom-sizes".into())
            .children(ZOOMS.iter().map(|size| {
                let chosen = *size == now;
                let line = div()
                    .px(px(10.0))
                    .py(px(4.0))
                    .text_size(px(CAPTION_SIZE))
                    .when(!chosen, |line| line.text_color(rgb(TEXT_MUTED)))
                    .child(match chosen {
                        true => format!("✓ {size}%"),
                        false => format!("{size}%"),
                    });
                acts(
                    ("setting-zoom-size", usize::from(*size)),
                    on,
                    ShellAction::Look(Act::Zoom(*size)),
                    Feel::Fitted(RADIUS_CONTROL),
                    line,
                )
            }))
    });
    let content = div()
        .flex()
        .flex_col()
        .child(tipped(control.id(), control.tip(), closed))
        .children(sizes);
    ringed(view, control, content.into_any_element()).into_any_element()
}
