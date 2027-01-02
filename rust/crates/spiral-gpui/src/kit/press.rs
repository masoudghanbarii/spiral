//! What a clickable part answers with (issue #3991): it lights up under the
//! mouse, lights up more the moment it is pressed, and the mouse becomes a
//! pointing hand. Everything that takes a click goes through [`press`], so no
//! screen makes up its own answer; a test holds the crate to it.

use gpui::prelude::*;
use std::ops::Range;

use gpui::{
    canvas, fill, point, rgb, App, Bounds, ClickEvent, CursorStyle, DispatchPhase, Div,
    HitboxBehavior, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Rgba,
    Stateful, StyledText, TextLayout, Window,
};

use crate::look::px;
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

/// `text` with the words at `link` clickable: they alone answer the mouse,
/// not the text around them nor the empty rest of the line.
pub fn link_text(
    id: usize,
    text: StyledText,
    link: Range<usize>,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let layout = text.layout().clone();
    let answer = canvas(
        move |_, window, cx| {
            let pressed = window.use_keyed_state(("link", id), cx, |_, _| false);
            let parts: Vec<_> = link_bounds(&layout, link)
                .into_iter()
                .map(|bounds| window.insert_hitbox(bounds, HitboxBehavior::Normal))
                .collect();
            (pressed, parts)
        },
        move |_, (pressed, parts), window, cx| {
            let over = {
                let parts = parts.clone();
                move |window: &Window| parts.iter().any(|part| part.is_hovered(window))
            };
            let hovered = over(window);
            let state = match (*pressed.read(cx), hovered) {
                (true, _) => State::Pressed,
                (false, true) => State::Hovered,
                (false, false) => State::Rest,
            };
            for part in &parts {
                let wash = fill(part.bounds, Feel::Words.ink(state)).corner_radii(px(RADIUS_SM));
                window.paint_quad(wash);
                window.set_cursor_style(CursorStyle::PointingHand, part);
            }
            window.on_mouse_event({
                let over = over.clone();
                move |_: &MouseMoveEvent, phase, window, _| {
                    if phase == DispatchPhase::Capture && over(window) != hovered {
                        window.refresh();
                    }
                }
            });
            window.on_mouse_event({
                let (over, pressed) = (over.clone(), pressed.clone());
                move |event: &MouseDownEvent, phase, window, cx| {
                    let left = event.button == MouseButton::Left;
                    if phase == DispatchPhase::Bubble && left && over(window) {
                        pressed.write(cx, true);
                        window.refresh();
                    }
                }
            });
            window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                let left = event.button == MouseButton::Left;
                if phase == DispatchPhase::Capture && left && *pressed.read(cx) {
                    pressed.write(cx, false);
                    window.refresh();
                    if over(window) {
                        on_click(window, cx);
                    }
                }
            });
        },
    );
    gpui::div().child(text).child(answer.absolute().inset_0())
}

/// Where the words at `link` stand: one box for each line they reach. A line
/// breaks after a space, so its last box ends where that space begins.
fn link_bounds(layout: &TextLayout, link: Range<usize>) -> Vec<Bounds<Pixels>> {
    let mut lines: Vec<Bounds<Pixels>> = Vec::new();
    let height = layout.line_height();
    for at in link.start..=link.end {
        let Some(place) = layout.position_for_index(at) else {
            continue;
        };
        match lines.last_mut().filter(|line| line.top() == place.y) {
            Some(line) => line.size.width = place.x - line.origin.x,
            None => {
                // The break's own place counts to the line before it, so a
                // further line begins where the text does.
                let left = match lines.is_empty() {
                    true => place.x,
                    false => layout.bounds().left(),
                };
                let start = point(left, place.y);
                lines.push(Bounds::new(start, gpui::size(place.x - left, height)));
            }
        }
    }
    lines.retain(|line| line.size.width > px(0.0));
    for line in &mut lines {
        line.origin -= point(px(3.0), px(0.0));
        line.size.width += px(6.0);
    }
    lines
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
    use std::cell::Cell;
    use std::path::Path;
    use std::rc::Rc;

    use gpui::prelude::*;
    use gpui::{div, point, px, Modifiers, StyledText, TestAppContext, Window};

    /// "see docs" on a wide line, "docs" the link.
    struct Line(Rc<Cell<usize>>);

    impl Render for Line {
        fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
            let clicks = self.0.clone();
            div()
                .text_size(px(crate::theme::BODY_SIZE))
                .line_height(px(20.0))
                .child(super::link_text(
                    0,
                    StyledText::new("see docs"),
                    4..8,
                    move |_, _| clicks.set(clicks.get() + 1),
                ))
        }
    }

    #[gpui::test]
    fn only_the_words_of_a_link_take_the_click(cx: &mut TestAppContext) {
        let clicks = Rc::new(Cell::new(0));
        let (_, cx) = cx.add_window_view(|_, _| Line(clicks.clone()));
        let mut hits = Vec::new();
        for x in (0..400).step_by(4) {
            let before = clicks.get();
            cx.simulate_click(point(px(x as f32), px(10.0)), Modifiers::default());
            if clicks.get() > before {
                hits.push(x);
            }
        }
        assert!(!hits.is_empty(), "the link can be clicked");
        assert!(hits[0] > 0, "the words before it cannot");
        assert!(hits[hits.len() - 1] < 200, "nor the empty rest of the line");
        assert!(hits.windows(2).all(|pair| pair[1] - pair[0] == 4));
    }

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
            // A press by itself is for what is no part to click: the zones
            // that take the focus, the window's drag, and the backdrops of
            // the palette, the logo's menu, the Connect sheet and a panel
            // opened over the content, and the mouse's back and forward
            // buttons, and the command line's middle-click paste, and the
            // factory canvas's empty ground. A new one is
            // weighed here.
            let presses =
                code.matches(".on_mouse_down(").count() + code.matches(".on_mouse_up(").count();
            let known = match path.rsplit('/').next() {
                Some("main.rs") => 7,
                Some("shell.rs") => 9,
                // The picker's backdrop, and the card that keeps a press.
                Some("session_controls.rs") => 2,
                Some("connect_sheet.rs") => 2,
                Some("prompt_bar.rs") => 1,
                // The canvas's empty ground.
                Some("factory.rs") => 1,
                _ => 0,
            };
            assert_eq!(presses, known, "{path} answers a bare mouse press");
            // A link inside a paragraph has the text's own hand cursor.
            let code = code.replace(".on_click(vec![", "");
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
