//! The sheet that connects one service, as the Kite frame "Connect GitHub
//! sheet" draws it, over the Settings window.

use gpui::prelude::*;
use gpui::{div, rgb, InteractiveText, StyledText, UnderlineStyle};
use spiral_core::connectors::sheet::{Does, Field, Sheet, Words};

use super::connectors::Act;
use super::listed::hint;
use super::Cursor;
use crate::kit::press::Feel;
use crate::kit::text_box;
use crate::look::px;
use crate::shell::{acts, OnAction, SearchText, ShellAction};
use crate::theme::{
    BORDER, BORDER_STRONG, CAPTION_SIZE, CONTROL_SIZE, FONT_DISPLAY, GOLD400, HEADING_WEIGHT,
    LABEL_SIZE, ON_GOLD, RADIUS_LG, RADIUS_MD, SPACE_S2, SPACE_S3, SUCCESS, SURFACE1, SURFACE2,
    TEXT, TEXT_MUTED, TEXT_SOFT, TITLE_WEIGHT, WARNING,
};

const TITLE: f32 = 20.0;
/// Where the frame puts it in the window.
const PLACE: (f32, f32) = (228.0, 68.0);

fn action(does: Does) -> ShellAction {
    ShellAction::Connectors(Act::Sheet(does))
}

/// The sheet's stops for Tab: its fields, the reach link and its buttons.
pub fn stops(sheet: &Sheet) -> Vec<Act> {
    let fields = sheet.fields().into_iter().map(Act::Type);
    let reach = (!sheet.words().link.is_empty()).then_some(Act::Sheet(Does::Reach));
    let buttons = sheet.buttons().into_iter().map(|one| Act::Sheet(one.1));
    fields.chain(reach).chain(buttons).collect()
}

fn tip(does: Does) -> &'static str {
    match does {
        Does::Close => "Close the sheet (esc)",
        Does::Authorize => "Sign in, or allow it",
        Does::MakeKey => "Open the page where a key is made",
        Does::UseToken => "Write a key in place of signing in (Tab)",
        Does::SaveToken => "Check the key and keep it (Enter)",
        Does::Disconnect => "Take the key and the grant away",
        Does::Reach => "Choose which projects may use it",
    }
}

/// A click outside closes it.
pub(super) fn connect_sheet(
    sheet: &Sheet,
    written: &[SearchText; 3],
    cursor: &Cursor,
    on: &OnAction,
) -> impl IntoElement {
    let close = on.clone();
    let line = |size: f32, height: f32, color| {
        div()
            .text_size(px(size))
            .line_height(px(height))
            .text_color(rgb(color))
    };
    let scopes = sheet.manifest.scopes.iter().map(|scope| {
        let has = sheet.has(&scope.id);
        div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .py(px(9.0))
            .px(px(11.0))
            .rounded(px(RADIUS_MD))
            .border_1()
            .border_color(rgb(BORDER))
            .bg(rgb(SURFACE1))
            .child(match has {
                true => line(CONTROL_SIZE, 16.0, SUCCESS).child("✓"),
                false => line(CONTROL_SIZE, 16.0, TEXT_MUTED).child("○"),
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .gap(px(1.0))
                    .child(
                        line(LABEL_SIZE, 15.0, TEXT)
                            .font_weight(gpui::FontWeight(HEADING_WEIGHT as f32))
                            .child(scope.name.clone()),
                    )
                    .child(line(CAPTION_SIZE, 14.0, TEXT_MUTED).child(scope.about.clone())),
            )
    });
    let fields = sheet.fields().into_iter().map(|field: Field| {
        let at = field.at();
        let words = match field {
            Field::Key => "Write or paste it; Enter connects",
            _ => "Tab goes to the next field",
        };
        hint(
            ("connect-sheet-tip", at),
            words,
            cursor.ring(
                ShellAction::Connectors(Act::Type(field)),
                acts(
                    ("connect-sheet-field", at),
                    on,
                    ShellAction::Connectors(Act::Type(field)),
                    Feel::Field,
                    text_box("".into()).child(
                        line(LABEL_SIZE, 16.0, TEXT)
                            .child(written[at].element(sheet.asks(field), true)),
                    ),
                ),
            ),
        )
    });
    let (foot, wrong) = sheet.foot();
    let buttons = sheet.buttons();
    let gold = buttons.len().checked_sub(1).filter(|last| *last > 0);
    let buttons = buttons.into_iter().enumerate().map(|(at, (label, does))| {
        let button = div()
            .py(px(SPACE_S2))
            .rounded(px(RADIUS_MD))
            .whitespace_nowrap()
            .text_size(px(LABEL_SIZE))
            .line_height(px(15.0));
        let (feel, button) = match gold == Some(at) {
            true => (
                Feel::Gold(RADIUS_MD),
                button
                    // As high as its neighbor with an edge.
                    .py(px(9.0))
                    .px(px(16.0))
                    .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                    .bg(rgb(GOLD400))
                    .text_color(rgb(ON_GOLD)),
            ),
            false => (
                Feel::Fitted(RADIUS_MD),
                button
                    .px(px(14.0))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .text_color(rgb(TEXT_SOFT)),
            ),
        };
        let button = button.child(label);
        hint(
            ("connect-sheet-button", at),
            tip(does),
            cursor.ring(
                action(does),
                acts(("connect-sheet", at), on, action(does), feel, button),
            ),
        )
    });
    gpui::deferred(
        div()
            .absolute()
            .inset_0()
            .occlude()
            .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
                close(action(Does::Close), window, cx)
            })
            .child(
                div()
                    .id("connect-sheet-body")
                    .absolute()
                    .left(px(PLACE.0))
                    .top(px(PLACE.1))
                    .w(px(440.0))
                    .p(px(22.0))
                    .flex()
                    .flex_col()
                    .gap(px(SPACE_S3))
                    .rounded(px(RADIUS_LG))
                    .border_1()
                    .border_color(rgb(BORDER_STRONG))
                    .bg(rgb(SURFACE2))
                    .shadow(vec![gpui::BoxShadow {
                        color: gpui::black().opacity(0.55),
                        offset: gpui::point(px(0.0), px(24.0)),
                        blur_radius: px(64.0),
                        spread_radius: px(0.0),
                        inset: false,
                    }])
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        line(TITLE, 25.5, TEXT)
                            .font_family(FONT_DISPLAY)
                            .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                            .child(sheet.title()),
                    )
                    .child(match sheet.words().link.is_empty() {
                        true => line(LABEL_SIZE, 18.0, TEXT_SOFT)
                            .child(paragraph(sheet.words(), on))
                            .into_any_element(),
                        false => hint(
                            ("connect-sheet-reach-tip", 0),
                            tip(Does::Reach),
                            cursor.ring(
                                action(Does::Reach),
                                line(LABEL_SIZE, 18.0, TEXT_SOFT)
                                    .child(paragraph(sheet.words(), on)),
                            ),
                        )
                        .into_any_element(),
                    })
                    .children(scopes)
                    .children(fields)
                    .child(
                        line(CAPTION_SIZE, 16.0, if wrong { WARNING } else { TEXT_MUTED })
                            .child(foot),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(SPACE_S2))
                            .mt(px(2.0))
                            .children(buttons),
                    ),
            ),
    )
}

/// The words, with the part to press underlined.
fn paragraph(words: Words, on: &OnAction) -> impl IntoElement {
    let link = words.before.len()..words.before.len() + words.link.len();
    let text = format!("{}{}{}", words.before, words.link, words.after);
    let line = gpui::HighlightStyle {
        underline: Some(UnderlineStyle {
            thickness: px(1.0),
            color: Some(rgb(BORDER_STRONG).into()),
            wavy: false,
        }),
        ..Default::default()
    };
    let marks = (!link.is_empty()).then(|| (link.clone(), line));
    let text = StyledText::new(text).with_highlights(marks);
    let on = on.clone();
    InteractiveText::new("connect-sheet-reach", text).on_click(vec![link], move |_, window, cx| {
        on(action(Does::Reach), window, cx)
    })
}
