//! The frame's Improve layer over the blueprint (#4959 K9): the traces of the
//! line's runs, the changes `spiral analyze` proposes and the checks before
//! one is applied. Every box says what is recorded, and leads to the overview.

use gpui::prelude::*;
use gpui::{div, rgb, SharedString};

use crate::kit::press::Feel;
use crate::kit::Tip;
use crate::look::px;
use crate::screens::factory::Act;
use crate::shell::{acts, OnAction, ShellAction};
use crate::theme::{
    BORDER, BORDER_STRONG, CAPTION_LINE, CAPTION_SIZE, LABEL_LINE, LABEL_SIZE, RADIUS_LG,
    RADIUS_MD, TEXT, TEXT_MUTED,
};

/// The line's runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Traced {
    pub runs: usize,
    /// Runs that ended, and did not end done.
    pub failed: usize,
    pub unreadable: usize,
}

/// The line's proposals.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Asked {
    /// Decided and waiting, all of them.
    pub proposed: usize,
    pub open: usize,
    /// Of the open ones, those the checks before apply stop.
    pub blocked: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    /// `None` until read.
    pub traced: Option<Result<Traced, String>>,
    pub asked: Option<Result<Asked, String>>,
}

/// A box: its id, its kind and name, what it says and what its tooltip says.
pub type Stage = (
    &'static str,
    &'static str,
    &'static str,
    String,
    &'static str,
);

fn said<T>(read: &Option<Result<T, String>>, words: impl FnOnce(&T) -> String) -> String {
    match read {
        None => "Reading…".into(),
        Some(Err(why)) => format!("⚠ Did not read: {why}"),
        Some(Ok(read)) => words(read),
    }
}

pub fn stages(facts: &Facts) -> [Stage; 4] {
    let traced = said(&facts.traced, |read| {
        let unread = match read.unreadable {
            0 => String::new(),
            count => format!(" · {count} do not read"),
        };
        match read.runs {
            0 => "No run of this line yet".into(),
            1 => format!("1 run · {} not done{unread}", read.failed),
            runs => format!("{runs} runs · {} not done{unread}", read.failed),
        }
    });
    let analysis = said(&facts.asked, |read| match read.proposed {
        0 => "No change proposed yet".into(),
        1 => "1 change proposed".into(),
        count => format!("{count} changes proposed"),
    });
    let proposal = said(&facts.asked, |read| match read.open {
        0 => "None waits".into(),
        1 => "1 waits for you".into(),
        count => format!("{count} wait for you"),
    });
    let gate = said(&facts.asked, |read| match (read.open, read.blocked) {
        (0, _) => "Nothing to check".into(),
        (open, 0) => format!("{open} passing the checks"),
        (open, blocked) => format!("{blocked} of {open} blocked"),
    });
    [
        (
            "improve-traces",
            "IMPROVE",
            "Trace collector",
            traced,
            "What the runs of this line recorded, in the overview (O)",
        ),
        (
            "improve-analysis",
            "IMPROVE",
            "Analysis agent",
            analysis,
            "What spiral analyze has proposed for this line, in the overview (O)",
        ),
        (
            "improve-proposal",
            "IMPROVE",
            "Proposal",
            proposal,
            "The changes that wait for your approval, in the overview (O)",
        ),
        (
            "improve-gate",
            "GATE",
            "Eval gate",
            gate,
            "The checks a change passes before it is applied, in the overview (O)",
        ),
    ]
}

fn small(color: u32) -> gpui::Div {
    div()
        .truncate()
        .text_size(px(CAPTION_SIZE))
        .line_height(px(CAPTION_LINE))
        .text_color(rgb(color))
}

pub fn layer(facts: &Facts, on: &OnAction) -> impl IntoElement {
    let boxes = stages(facts)
        .into_iter()
        .map(|(id, kind, name, words, tip)| {
            let face = div()
                .debug_selector(move || id.into())
                .w_full()
                .px(px(12.0))
                .py(px(6.0))
                .border_1()
                .border_dashed()
                .border_color(rgb(BORDER))
                .rounded(px(RADIUS_MD))
                .child(small(TEXT_MUTED).child(kind))
                .child(
                    div()
                        .truncate()
                        .text_size(px(LABEL_SIZE))
                        .line_height(px(LABEL_LINE))
                        .text_color(rgb(TEXT))
                        .child(name),
                )
                .child(small(TEXT_MUTED).child(words));
            let open = ShellAction::Factory(Act::Overview);
            div()
                .id(SharedString::from(format!("tip-{id}")))
                .flex_1()
                .min_w(px(0.0))
                .tooltip(move |_, cx| cx.new(|_| Tip(tip.into())).into())
                .child(acts(id, on, open, Feel::Fitted(RADIUS_MD), face))
        });
    div()
        .debug_selector(|| "improve-layer".into())
        .flex()
        .flex_col()
        .flex_shrink_0()
        .gap(px(6.0))
        .mx(px(20.0))
        .mt(px(8.0))
        .p(px(10.0))
        .border_1()
        .border_dashed()
        .border_color(rgb(BORDER_STRONG))
        .rounded(px(RADIUS_LG))
        .child(
            small(TEXT_MUTED).child(
                "IMPROVE LAYER · HILL CLIMB · traces improve the line, proposals need approval",
            ),
        )
        .child(div().flex().flex_row().gap(px(8.0)).children(boxes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(facts: &Facts) -> [String; 4] {
        stages(facts).map(|stage| stage.3)
    }

    #[test]
    fn each_box_says_what_is_recorded() {
        let none = Facts {
            traced: Some(Ok(Traced::default())),
            asked: Some(Ok(Asked::default())),
        };
        assert_eq!(
            words(&none),
            [
                "No run of this line yet",
                "No change proposed yet",
                "None waits",
                "Nothing to check"
            ]
        );
        let some = Facts {
            traced: Some(Ok(Traced {
                runs: 5,
                failed: 2,
                unreadable: 1,
            })),
            asked: Some(Ok(Asked {
                proposed: 3,
                open: 2,
                blocked: 1,
            })),
        };
        assert_eq!(
            words(&some),
            [
                "5 runs · 2 not done · 1 do not read",
                "3 changes proposed",
                "2 wait for you",
                "1 of 2 blocked"
            ]
        );
        let unread = Facts {
            traced: Some(Err("no runs".into())),
            asked: None,
        };
        assert_eq!(words(&unread)[0], "⚠ Did not read: no runs");
        assert_eq!(words(&unread)[3], "Reading…");
    }
}
