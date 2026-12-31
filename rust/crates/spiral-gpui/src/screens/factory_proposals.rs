//! The approval view of proposed lines, on the factory overview (#4959 W91,
//! W93): why `spiral analyze` asks for a change, what would change, what the
//! checks before apply say, and who decided what.

use gpui::prelude::*;
use gpui::{div, rgb, Div, FontWeight, SharedString};
use spiral_core::factory_line::proposal::{diff, Mark, Proposal, Status};

use crate::look::px;
use crate::screens::factory::Act;
use crate::screens::factory_overview::{ago, button, panel, words};
use crate::shell::{OnAction, ShellAction};
use crate::theme::{
    BORDER, CAPTION_LINE, CAPTION_SIZE, FONT_MONO, HEADING_WEIGHT, LABEL_SIZE, RADIUS_MD, SUCCESS,
    SURFACE2, TEXT, TEXT_MUTED, TEXT_SOFT, WARNING,
};

/// How many decided ones are listed.
const PAST: usize = 5;
/// Unchanged lines shown round a change.
const ROUND: usize = 2;

/// One proposal that waits, and why it may not be applied.
#[derive(Debug, Clone)]
pub struct Proposed {
    pub one: Proposal,
    pub blocked: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Proposals {
    pub open: Vec<Proposed>,
    pub past: Vec<Proposal>,
    pub unreadable: usize,
}

impl Proposals {
    /// The one that is shown in full: the chosen one, else the newest.
    pub fn shown(&self, chosen: Option<&str>) -> Option<&Proposed> {
        self.open
            .iter()
            .find(|open| Some(open.one.id.as_str()) == chosen)
            .or_else(|| self.open.first())
    }
}

/// The changed lines of a diff with a few around them; `None` stands for
/// lines left out.
pub fn hunks<'a>(all: &[(Mark, &'a str)]) -> Vec<Option<(Mark, &'a str)>> {
    let near = |at: usize| {
        let to = (at + ROUND + 1).min(all.len());
        all[at.saturating_sub(ROUND)..to]
            .iter()
            .any(|(mark, _)| *mark != Mark::Same)
    };
    let mut out = Vec::new();
    for (at, line) in all.iter().enumerate() {
        if near(at) {
            out.push(Some(*line));
        } else if out.last().is_some_and(Option::is_some) || out.is_empty() {
            out.push(None);
        }
    }
    out
}

fn changes(one: &Proposal) -> Div {
    let rows = hunks(&diff(&one.base, &one.text)).into_iter().map(|row| {
        let (color, text) = match row {
            None => (TEXT_MUTED, "⋯".to_string()),
            Some((Mark::Same, line)) => (TEXT_MUTED, format!("  {line}")),
            Some((Mark::Gone, line)) => (WARNING, format!("- {line}")),
            Some((Mark::New, line)) => (SUCCESS, format!("+ {line}")),
        };
        div().text_color(rgb(color)).child(text)
    });
    div()
        .debug_selector(|| "proposal-diff".into())
        .flex()
        .flex_col()
        .p(px(10.0))
        .rounded(px(RADIUS_MD))
        .bg(rgb(SURFACE2))
        .font_family(FONT_MONO)
        .text_size(px(CAPTION_SIZE))
        .line_height(px(CAPTION_LINE))
        .children(rows)
}

fn full(open: &Proposed, now: u64, on: &OnAction) -> Div {
    let one = &open.one;
    let status = match (&one.decision, one.status()) {
        (Some(by), Status::Approved) => format!("● Approved by {}, not applied", by.by),
        _ => "○ Waits for you".into(),
    };
    let act = |act: Act| ShellAction::Factory(act);
    let may = open.blocked.is_empty();
    let approve = (may && one.status() == Status::Pending).then(|| {
        button(
            "proposal-approve",
            "Approve · A",
            "Say yes; nothing is written until you apply (A)",
            on,
            act(Act::Decide(one.id.clone(), true)),
            true,
        )
    });
    let apply = (may && one.status() == Status::Approved).then(|| {
        button(
            "proposal-apply",
            "Apply · A",
            "Write spiral.factory.yaml and commit it as a new version (A)",
            on,
            act(Act::ApplyProposal(one.id.clone())),
            true,
        )
    });
    let checks = match may {
        true => words(SUCCESS).child("✓ Passes the checks before apply."),
        false => div().flex().flex_col().children(
            open.blocked
                .iter()
                .map(|why| words(WARNING).child(format!("⚠ {why}"))),
        ),
    };
    div()
        .debug_selector(|| "proposal-shown".into())
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(8.0))
                .child(
                    words(TEXT)
                        .flex_1()
                        .min_w(px(0.0))
                        .font_weight(FontWeight(HEADING_WEIGHT as f32))
                        .child(one.title.clone()),
                )
                .child(words(TEXT_SOFT).child(status))
                .child(words(TEXT_MUTED).child(ago(now, one.created))),
        )
        .child(
            div()
                .debug_selector(|| "proposal-reasoning".into())
                .flex()
                .flex_col()
                .children(
                    one.reasoning
                        .lines()
                        .map(|line| words(TEXT_SOFT).child(SharedString::from(line.to_string()))),
                ),
        )
        .child(changes(one))
        .child(checks)
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(8.0))
                .children(approve)
                .children(apply)
                .child(button(
                    "proposal-reject",
                    "Reject · R",
                    "Say no; this failure is not proposed again (R)",
                    on,
                    act(Act::Decide(one.id.clone(), false)),
                    false,
                )),
        )
}

fn past(one: &Proposal, now: u64) -> Div {
    let said = match (&one.applied, &one.decision) {
        (Some(applied), _) => {
            let version = match (&applied.commit, &applied.note) {
                (Some(hash), _) => format!("commit {}", hash.get(..7).unwrap_or(hash)),
                (None, note) => format!(
                    "written, not committed: {}",
                    note.as_deref().unwrap_or("no reason")
                ),
            };
            let approved = one.decision.as_ref().map_or("", |d| d.by.as_str());
            format!(
                "✓ Applied · approved by {approved} · {version} · {} · {}",
                ago(now, applied.at),
                one.title
            )
        }
        (None, Some(no)) => format!(
            "✕ Rejected by {} · {} · {}",
            no.by,
            ago(now, no.at),
            one.title
        ),
        (None, None) => one.title.clone(),
    };
    words(TEXT_MUTED).child(said)
}

pub fn proposals(
    read: &Result<Proposals, String>,
    chosen: Option<&str>,
    now: u64,
    on: &OnAction,
) -> Div {
    let page = panel().debug_selector(|| "proposals".into()).child(
        words(TEXT_MUTED)
            .text_size(px(LABEL_SIZE))
            .child("PROPOSALS · changes of this line that spiral analyze asks for"),
    );
    let all = match read {
        Ok(all) => all,
        Err(why) => {
            return page
                .child(words(WARNING).child(format!("⚠ The proposals cannot be read: {why}")))
        }
    };
    let shown = all.shown(chosen);
    let others = all
        .open
        .iter()
        .enumerate()
        .filter(|(_, open)| shown.is_some_and(|shown| shown.one.id != open.one.id))
        .map(|(at, open)| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .pt(px(9.0))
                .border_t_1()
                .border_color(rgb(BORDER))
                .child(
                    words(TEXT_SOFT)
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .child(open.one.title.clone()),
                )
                .child(button(
                    format!("proposal-show-{at}"),
                    "Show",
                    "Read this one (N)",
                    on,
                    ShellAction::Factory(Act::ShowProposal(open.one.id.clone())),
                    false,
                ))
        });
    page.children(
        (all.unreadable > 0)
            .then(|| words(WARNING).child(format!("⚠ {} proposals do not read.", all.unreadable))),
    )
    .children(shown.map(|open| full(open, now, on)))
    .children(shown.is_none().then(|| {
        words(TEXT_MUTED).child(
            "No proposal waits. spiral analyze writes one when a failure keeps coming back and \
             a change of the line would stop it.",
        )
    }))
    .children(others)
    .children(all.past.iter().take(PAST).map(|one| past(one, now)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_lines_round_a_change_are_shown() {
        let base = "1\n2\n3\n4\n5\n6\n7\n8";
        let text = base.replace('5', "five");
        let rows = hunks(&diff(base, &text));
        let text: Vec<&str> = rows.iter().map(|row| row.map_or("⋯", |r| r.1)).collect();
        assert_eq!(text, ["⋯", "3", "4", "5", "five", "6", "7", "⋯"]);
    }
}
