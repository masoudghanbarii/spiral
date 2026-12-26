//! What a clickable part answers with (issue #3991): it lights up under the
//! mouse, lights up more the moment it is pressed, and the mouse becomes a
//! pointing hand. Everything that takes a click goes through [`press`], so no
//! screen makes up its own answer; a test holds the crate to it.

use gpui::prelude::*;
use gpui::{px, rgb, App, ClickEvent, Div, Rgba, Stateful, Window};

use crate::theme::{ON_GOLD, RADIUS_SM, TEXT};

/// How much of the text color lies over a part under the mouse, and over one
/// being pressed. No token names these yet.
const HOVERED: f32 = 0.06;
const PRESSED: f32 = 0.14;

/// The same over gold, which is too bright to light up: it darkens.
const GOLD_HOVERED: f32 = 0.12;
const GOLD_PRESSED: f32 = 0.24;

/// The nearest pressable part around an element; parts may stand in parts.
const PART: &str = "pressable";

/// The shape of a part's answer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Feel {
    /// A part with an edge of its own, by its corner radius.
    Fitted(f32),
    /// The same, for a part filled with gold.
    Gold(f32),
    /// Bare words or a sign: the wash reaches a little past them.
    Words,
    /// A text field: the mouse becomes a text cursor, and nothing lights up.
    Field,
}

impl Feel {
    /// What lies over a part of this shape in `state`.
    fn ink(self, state: State) -> Rgba {
        let gold = matches!(self, Feel::Gold(_));
        let share = match state {
            State::Rest => 0.0,
            State::Hovered if gold => GOLD_HOVERED,
            State::Hovered => HOVERED,
            State::Pressed if gold => GOLD_PRESSED,
            State::Pressed => PRESSED,
        };
        rgb(if gold { ON_GOLD } else { TEXT }).opacity(share)
    }
}

/// A part's state, for a picture of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Rest,
    Hovered,
    Pressed,
}

/// Make `part` clickable, and make it answer the mouse. Its content comes
/// first: the wash lies over what is there.
pub fn press(
    part: Stateful<Div>,
    feel: Feel,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let part = part.on_click(on_click);
    if feel == Feel::Field {
        return part.cursor_text();
    }
    part.group(PART).cursor_pointer().child(
        wash(feel)
            .id("wash")
            .group_hover(PART, move |wash| wash.bg(feel.ink(State::Hovered)))
            .group_active(PART, move |wash| wash.bg(feel.ink(State::Pressed))),
    )
}

/// `content` as it looks in `state`: the gallery's still picture of it.
pub fn posed(content: impl IntoElement, feel: Feel, state: State) -> impl IntoElement {
    gpui::div()
        .relative()
        .flex_shrink_0()
        .child(content)
        .child(wash(feel).bg(feel.ink(state)))
}

/// The layer over a part that lights up.
fn wash(feel: Feel) -> Div {
    let wash = gpui::div().absolute();
    match feel {
        Feel::Fitted(radius) | Feel::Gold(radius) => wash.inset_0().rounded(px(radius)),
        _ => wash
            .top(px(-2.0))
            .bottom(px(-2.0))
            .left(px(-5.0))
            .right(px(-5.0))
            .rounded(px(RADIUS_SM)),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// Every source file of the crate, tests cut off.
    fn sources(dir: &Path, found: &mut Vec<(String, String)>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                sources(&path, found)?;
            } else if path.extension().is_some_and(|kind| kind == "rs") {
                let text = std::fs::read_to_string(&path)?;
                let code = text.split("#[cfg(test)]\nmod tests").next().unwrap_or("");
                found.push((path.display().to_string(), code.to_string()));
            }
        }
        Ok(())
    }

    #[test]
    fn everything_that_takes_a_click_answers_the_mouse() -> std::io::Result<()> {
        let mut found = Vec::new();
        sources(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut found,
        )?;
        assert!(found.len() > 10, "the sources were not found");
        for (path, code) in found {
            if path.ends_with("kit/press.rs") {
                continue;
            }
            for call in [".on_click(", ".cursor_pointer()"] {
                assert!(
                    !code.contains(call),
                    "{path} uses {call} by itself; use kit::press::press"
                );
            }
        }
        Ok(())
    }
}
