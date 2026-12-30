//! A line of text with space between its letters. GPUI has no letter spacing,
//! so each letter is painted where the line would put it, and that much
//! further.

use crate::look::px;
use gpui::prelude::*;
use gpui::{canvas, font, point, rgb, FontWeight, TextAlign, TextRun};

/// How a line is set.
#[derive(Debug, Clone, Copy)]
pub struct Letters {
    pub family: &'static str,
    pub size: f32,
    pub weight: f32,
    pub color: u32,
    /// The height of the line.
    pub line: f32,
    /// How far apart the letters stand.
    pub spacing: f32,
    /// In the middle of its place, not at its left.
    pub centered: bool,
}

impl Letters {
    /// The line, as wide as its place.
    pub fn set(self, words: &'static str) -> impl IntoElement {
        canvas(
            |_, _, _| (),
            move |bounds, (), window, cx| {
                let shape = |text: &str| {
                    let mut face = font(self.family);
                    face.weight = FontWeight(self.weight);
                    let run = TextRun {
                        len: text.len(),
                        font: face,
                        color: rgb(self.color).into(),
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    };
                    window.text_system().shape_line(
                        text.to_string().into(),
                        px(self.size),
                        &[run],
                        None,
                    )
                };
                let whole = shape(words);
                let letters: Vec<_> = words
                    .char_indices()
                    .enumerate()
                    .map(|(place, (at, letter))| {
                        let x = whole.x_for_index(at) + px(self.spacing * place as f32);
                        (x, shape(&letter.to_string()))
                    })
                    .collect();
                // The frames count the space after the last letter too.
                let width = whole.width() + px(self.spacing * letters.len() as f32);
                let left = if self.centered {
                    (bounds.size.width - width) / 2.0
                } else {
                    px(0.0)
                };
                for (x, letter) in letters {
                    // A letter that cannot be painted is left out.
                    let _ = letter.paint(
                        bounds.origin + point(left + x, px(0.0)),
                        px(self.line),
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    );
                }
            },
        )
        .w_full()
        .h(px(self.line))
    }
}
