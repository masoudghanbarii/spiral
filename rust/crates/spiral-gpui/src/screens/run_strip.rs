//! The strip of active runs along the window's foot (issue #4906). No Kite
//! frame draws it; it is built from the tokens alone. It paints what it is
//! given: which runs are live comes from `spiral_core::live_runs`.

use gpui::prelude::*;
use gpui::{div, rgb, SharedString};
use spiral_core::live_runs::LiveRunRow;

use crate::kit::press::Feel;
use crate::kit::{compact_button, ButtonKind};
use crate::look::px;
use crate::shell::{acts, OnAction, ShellAction};
use crate::theme::{
    BORDER, FONT_UI, LABEL_SIZE, RADIUS_MD, SURFACE1, TEXT_MUTED, TEXT_SOFT, WARNING,
};

/// The strip's height, the same with no run and with many.
const HEIGHT: f32 = 36.0;

/// `stale` says why the runs shown may be old. The count stays put and the
/// runs scroll sideways, so a narrow window keeps the strip.
pub fn run_strip(rows: &[LiveRunRow], stale: Option<String>, on: &OnAction) -> impl IntoElement {
    let count = match rows.len() {
        1 => "1 active run".to_string(),
        count => format!("{count} active runs"),
    };
    div()
        .debug_selector(|| "run-strip".into())
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(10.0))
        .h(px(HEIGHT))
        .px(px(12.0))
        .bg(rgb(SURFACE1))
        .border_t_1()
        .border_color(rgb(BORDER))
        .font_family(FONT_UI)
        .text_size(px(LABEL_SIZE))
        .text_color(rgb(TEXT_SOFT))
        .child(div().flex_none().child(SharedString::from(count)))
        .when_some(stale, |strip, stale| {
            strip.child(
                div()
                    .debug_selector(|| "run-strip-stale".into())
                    .flex_none()
                    .text_color(rgb(WARNING))
                    .child(SharedString::from(format!("⚠ {stale}"))),
            )
        })
        .child(
            div()
                .id("run-strip-runs")
                .flex()
                .flex_row()
                .flex_1()
                .min_w(px(0.0))
                .gap(px(8.0))
                .overflow_x_scroll()
                .text_color(rgb(TEXT_MUTED))
                .children(rows.iter().enumerate().map(|(at, row)| {
                    let words = format!(
                        "{}#{} · run {} · {}",
                        row.item.repo,
                        row.item.issue,
                        row.run,
                        row.health.word()
                    );
                    let open = ShellAction::OpenItem(row.item.clone());
                    let button = compact_button(words.into(), ButtonKind::Secondary, 10.0, 3.0);
                    div()
                        .flex_none()
                        .debug_selector(move || format!("run-strip-{at}"))
                        .child(acts(
                            ("run-strip-open", at),
                            on,
                            open,
                            Feel::Fitted(RADIUS_MD),
                            button,
                        ))
                })),
        )
}
