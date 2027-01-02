//! The About page, as the Kite frame "Settings - About"
//! (`5e839170-6290-4a36-9d78-bb9653907c13`) draws it.

use std::sync::{Arc, LazyLock};

use gpui::prelude::*;
use gpui::{div, img, rgb, FontWeight, Image, ImageFormat, ObjectFit, SharedString};

use super::listed::hint;
use super::{Cursor, FRAME_VERSION};
use crate::kit::letters::Letters;
use crate::kit::logo;
use crate::kit::press::Feel;
use crate::look::px;
use crate::shell::{acts, OnAction, ShellAction};
use crate::theme::{
    BODY_SIZE, FONT_DISPLAY, FONT_MONO, FONT_UI, LABEL_SIZE, RADIUS_CONTROL, TEXT, TEXT_MUTED,
    TEXT_SOFT, TITLE_WEIGHT,
};

const NAME_SIZE: f32 = 56.0;
const MOTTO_SIZE: f32 = 17.0;
const MOTTO_WEIGHT: f32 = 600.0;
const LEAD_SIZE: f32 = 15.0;
const MEDIUM: f32 = 500.0;

/// Amsterdam in white lines on nothing, at twice the size it is drawn.
static SKETCH: LazyLock<Arc<Image>> = LazyLock::new(|| {
    let bytes = include_bytes!("../../../assets/images/amsterdam.png");
    Arc::new(Image::from_bytes(ImageFormat::Png, bytes.to_vec()))
});

/// `version` is the app's own; `None` leaves what the frame prints.
pub(super) fn about(version: Option<&str>, cursor: &Cursor, on: &OnAction) -> impl IntoElement {
    let version: SharedString = version.unwrap_or(FRAME_VERSION).to_string().into();
    div()
        .flex()
        .flex_col()
        .items_center()
        .pt(px(34.0))
        .font_family(FONT_UI)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(18.0))
                .child(logo::large())
                .child(
                    div()
                        .font_family(FONT_DISPLAY)
                        .font_weight(FontWeight(TITLE_WEIGHT as f32))
                        .text_size(px(NAME_SIZE))
                        .line_height(px(NAME_SIZE))
                        .text_color(rgb(TEXT))
                        .child("spiral"),
                ),
        )
        .child(
            div().mt(px(18.0)).child(hint(
                ("copy-version-tip", 0),
                "Copy the version",
                cursor.ring(
                    ShellAction::Copy(version.clone()),
                    acts(
                        "copy-version",
                        on,
                        ShellAction::Copy(version.clone()),
                        Feel::Fitted(RADIUS_CONTROL),
                        div()
                            .font_family(FONT_MONO)
                            .text_size(px(LABEL_SIZE))
                            .line_height(px(16.0))
                            .text_color(rgb(TEXT_SOFT))
                            .child(format!("{version} ⧉")),
                    ),
                ),
            )),
        )
        .child(
            div()
                .mt(px(10.0))
                .text_size(px(LABEL_SIZE))
                .line_height(px(15.0))
                .text_color(rgb(TEXT_MUTED))
                .child("Copyright 2026 Spiral"),
        )
        .child(
            div().w_full().mt(px(26.0)).child(
                Letters {
                    family: FONT_DISPLAY,
                    size: MOTTO_SIZE,
                    weight: MOTTO_WEIGHT,
                    color: TEXT,
                    line: 22.0,
                    spacing: 0.4,
                    centered: true,
                }
                .set("The herd is linear. Spiral out."),
            ),
        )
        .child(
            div()
                .mt(px(12.0))
                .max_w(px(580.0))
                .text_center()
                .font_family(FONT_DISPLAY)
                .font_weight(FontWeight(MEDIUM))
                .text_size(px(LEAD_SIZE))
                .line_height(px(22.0))
                .text_color(rgb(TEXT_SOFT))
                .child("Improvement is identity, the differentiator. Others ship software, Spiral ships software and improves how it ships.")
                .child("Spiral is built for humans and agents as co-authors."),
        )
        .child(
            div()
                // The heart makes the frame's line taller than its words.
                .mt(px(10.0))
                .text_size(px(BODY_SIZE))
                .line_height(px(21.0))
                .text_color(rgb(TEXT_SOFT))
                .child("Built with Rust and Love 🤍"),
        )
        .child(
            img(SKETCH.clone())
                .mt(px(28.0))
                .w(px(658.0))
                .h(px(282.0))
                .flex_shrink_0()
                .object_fit(ObjectFit::Cover),
        )
}
