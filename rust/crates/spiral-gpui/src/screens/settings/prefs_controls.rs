//! The controls of the Spiral Agent tab that change how the app behaves
//! ([`crate::agent_prefs`]): three switches and what a prompt does during a reply.

use gpui::prelude::*;
use gpui::AnyElement;

use crate::agent_prefs::{self, Prefs};
use crate::kit::press::Feel;
use crate::kit::{select, switch};
use crate::shell::{acts, tipped, OnAction, ShellAction};
use crate::theme::{RADIUS_LG, RADIUS_MD};

/// One of the wired controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Hints,
    Tips,
    Changelog,
    Submission,
}

/// The choice the frame prints in the submission list.
const DRAWN_SUBMISSION: &str = "Interrupt response";

impl Control {
    fn id(self) -> &'static str {
        match self {
            Control::Hints => "setting-hints",
            Control::Tips => "setting-tips",
            Control::Changelog => "setting-changelog",
            Control::Submission => "setting-submission",
        }
    }

    fn tip(self) -> &'static str {
        match self {
            Control::Hints => "The hints and the placeholder of the prompt bar",
            Control::Tips => "The keys a new conversation tells about",
            Control::Changelog => "The latest updates card of a new conversation",
            Control::Submission => "Press to change what a prompt does during a reply",
        }
    }

    pub fn press(self, prefs: &mut Prefs) {
        match self {
            Control::Hints => prefs.hints = !prefs.hints,
            Control::Tips => prefs.tips = !prefs.tips,
            Control::Changelog => prefs.changelog = !prefs.changelog,
            Control::Submission => prefs.interrupt = !prefs.interrupt,
        }
    }
}

/// The wired switch a frame's toggle stands for.
pub(super) fn of_toggle(id: &str) -> Option<Control> {
    Some(match id {
        "spiral-agent/show-input-hint-text" => Control::Hints,
        "spiral-agent/show-agent-tips" => Control::Tips,
        "spiral-agent-attribution/show-spiral-agent-changelog-in-new-conversation-view" => {
            Control::Changelog
        }
        _ => return None,
    })
}

pub(super) fn is_submission(choice: &str) -> bool {
    choice == DRAWN_SUBMISSION
}

pub(super) fn control(control: Control, on: &OnAction) -> AnyElement {
    let now = agent_prefs::current();
    let press = ShellAction::Prefs(control);
    let (content, radius) = match control {
        Control::Submission => {
            let words = if now.interrupt {
                DRAWN_SUBMISSION
            } else {
                "Wait for the reply"
            };
            (select(words.into()).into_any_element(), RADIUS_MD)
        }
        _ => {
            let lit = match control {
                Control::Hints => now.hints,
                Control::Tips => now.tips,
                _ => now.changelog,
            };
            (switch(lit).into_any_element(), RADIUS_LG)
        }
    };
    tipped(
        control.id(),
        control.tip(),
        acts(control.id(), on, press, Feel::Fitted(radius), content),
    )
    .into_any_element()
}
