//! spiral_core::defects — escaped-defect linking (ADR-0001 D8.7, issue
//! #35). The only honest grade for the verifier is what happens after
//! shipping: a reopened issue, a revert PR, or a new issue that references
//! a shipped one is linked back to the item that shipped it.
//!
//!   - [`issue_refs`], the `#<n>` references of a text, without
//!     duplicates;
//!   - [`DefectLink`], one escaped-defect link (`cause`, `kind`,
//!     `evidence`);
//!   - [`link_defects`], the links over one factory's span history, by
//!     the three rules of issue #35: `reopened`, `follow_up`, `reverted`;
//!   - [`escaped_defect_span`], the span one link becomes on its cause
//!     item, stamped by the caller like any core span.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2).

use crate::span::{span_id, ItemRef, Span, Stage};
use crate::state::ItemView;
use std::collections::{BTreeMap, HashSet};

/// One escaped-defect link (ADR-0001 D8.7, issue #35): later evidence of
/// a defect (`evidence`, a GitHub number — the reopened issue's own
/// number, the follow-up issue's number, or the revert PR's number) tied
/// back to the item that shipped it (`cause`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefectLink {
    /// The item whose run shipped the defect.
    pub cause: ItemRef,
    /// The later evidence: its GitHub number on `cause.repo` — a
    /// follow-up issue, a revert PR, or, for [`LinkKind::Reopened`], the
    /// cause issue's own number.
    pub evidence: u64,
    /// How the defect escaped — see [`LinkKind`].
    pub kind: LinkKind,
}

/// How a defect escaped (issue #35).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkKind {
    /// The item's issue was closed and then opened again.
    Reopened,
    /// A later issue on the same repo references the item and names the
    /// regression.
    FollowUp,
    /// A revert PR that references the item was merged.
    Reverted,
}

impl LinkKind {
    /// The canonical lowercase name of the kind (the serde form in a
    /// ledger line and in a link's span id).
    pub fn as_str(&self) -> &'static str {
        match self {
            LinkKind::Reopened => "reopened",
            LinkKind::FollowUp => "follow_up",
            LinkKind::Reverted => "reverted",
        }
    }
}

/// The regression vocabulary of issue #35, matched case-insensitively in
/// a follow-up issue's title or body.
const REGRESSION_WORDS: [&str; 6] = [
    "regression",
    "regressed",
    "broke",
    "broken",
    "bug",
    "revert",
];

/// The numbers this text references, as `#<n>` (issue #35), without
/// duplicates, in first-appearance order. `#` with no digit right behind
/// it (a Markdown heading, `##`) is not a reference; a word before the
/// `#` (`abc#12`) disqualifies one; everything before it that is no
/// word character (`fixes #12`, `(#12)`) may.
pub fn issue_refs(text: &str) -> Vec<u64> {
    let mut refs: Vec<u64> = Vec::new();
    for (byte, ch) in text.char_indices() {
        if ch != '#' {
            continue;
        }
        let preceded_by_word = text[..byte]
            .chars()
            .next_back()
            .is_some_and(|before| before.is_alphanumeric());
        if preceded_by_word {
            continue;
        }
        let digits: String = text[byte + 1..]
            .chars()
            .take_while(|after| after.is_ascii_digit())
            .collect();
        if digits.is_empty() {
            continue;
        }
        if let Ok(number) = digits.parse::<u64>() {
            if !refs.contains(&number) {
                refs.push(number);
            }
        }
    }
    refs
}

/// One link per escape in the span history (issue #35), deduplicated by
/// `(cause, kind, evidence)` and listed in the factory's canonical item
/// order.
///
/// `views` are the folded views of the store's items; `spans_by_item`
/// holds, per item, that item's spans in the store reader's order (`ts`,
/// then `id`); `fleet_spans` are the item-less spans (the
/// `revert_merged` facts among them). Items absent from `spans_by_item`
/// have no spans and make no links.
///
/// The rules:
/// 1. `reopened` — an item has `issue_reopened` after `pr_merged`; the
///    cause is the item itself.
/// 2. `follow_up` — an `issue_seen` span on another item of the same
///    repo references a shipped item's number, and its title or body
///    names the regression (`regression`, `regressed`, `broke`,
///    `broken`, `bug`, `revert`, case-insensitive); the cause is the
///    referenced item.
/// 3. `reverted` — a `revert_merged` span references a shipped item's
///    issue number or its pull request number; the cause is that item.
pub fn link_defects(
    views: &[(ItemRef, ItemView)],
    spans_by_item: &BTreeMap<ItemRef, Vec<Span>>,
    fleet_spans: &[Span],
) -> Vec<DefectLink> {
    let mut links: Vec<DefectLink> = Vec::new();
    let mut pushed: HashSet<(String, LinkKind, u64)> = HashSet::new();

    // The shipped items, in `views` order: an item whose spans carry a
    // `pr_merged`, with its pull request number when the merge spoke it.
    let shipped: Vec<(&ItemRef, Option<u64>)> = views
        .iter()
        .filter_map(|(item, _)| {
            let spans = spans_by_item.get(item)?;
            latest_merge(spans).map(|merge| (item, merge.1))
        })
        .collect();

    // Rule 1: reopened after the merge.
    for (item, _) in views {
        if reopened_after_merge(item, spans_by_item) {
            push(
                &mut links,
                &mut pushed,
                DefectLink {
                    cause: item.clone(),
                    evidence: item.issue,
                    kind: LinkKind::Reopened,
                },
            );
        }
    }

    // Rule 2: a follow-up issue that references a shipped item and names
    // the regression. A reference to an item that never merged is no
    // link (only `shipped` is iterated).
    for (cause, _) in &shipped {
        for (other, spans) in spans_by_item {
            if other == *cause
                || other.owner != cause.owner
                || other.repo != cause.repo
                || !spans.iter().any(|span| {
                    span.kind == "issue_seen"
                        && refs_of(span).contains(&cause.issue)
                        && names_regression(span)
                })
            {
                continue;
            }
            push(
                &mut links,
                &mut pushed,
                DefectLink {
                    cause: (*cause).clone(),
                    evidence: other.issue,
                    kind: LinkKind::FollowUp,
                },
            );
        }
    }

    // Rule 3: a merged revert that references the shipped item — by
    // issue number, or by the pull request number of its merge.
    for span in fleet_spans {
        if span.kind != "revert_merged" {
            continue;
        }
        let Some(repo) = str_attr(span, "repo") else {
            continue;
        };
        let revert_pr = span.attrs.get("pr").and_then(|value| value.as_u64());
        let refs = refs_of(span);
        for (cause, pr_of_cause) in &shipped {
            let same_repo = cause.owner == owner_of(&repo) && cause.repo == repo_name_of(&repo);
            let referenced = same_repo
                && (pr_of_cause.is_some_and(|pr| refs.contains(&pr))
                    || refs.contains(&cause.issue));
            if referenced {
                push(
                    &mut links,
                    &mut pushed,
                    DefectLink {
                        cause: (*cause).clone(),
                        evidence: revert_pr.unwrap_or(0),
                        kind: LinkKind::Reverted,
                    },
                );
            }
        }
    }
    links
}

/// Record one link unless its `(cause, kind, evidence)` is already
/// linked.
fn push(
    links: &mut Vec<DefectLink>,
    seen: &mut HashSet<(String, LinkKind, u64)>,
    link: DefectLink,
) {
    let key = (link.cause.to_string(), link.kind, link.evidence);
    if seen.insert(key) {
        links.push(link);
    }
}

/// The item's newest `pr_merged` span: `(ts, attrs.pr)` — the facts the
/// revert rule reads against. `None` when the item never merged.
fn latest_merge(spans: &[Span]) -> Option<(&Span, Option<u64>)> {
    spans
        .iter()
        .filter(|span| span.kind == "pr_merged")
        .max_by_key(|span| span.ts_key())
        .map(|span| (span, span.attrs.get("pr").and_then(|value| value.as_u64())))
}

/// The item is a `reopened` defect: an `issue_reopened` span after a
/// `pr_merged` span (by timestamp; a span without a usable timestamp is
/// no ordered evidence).
fn reopened_after_merge(item: &ItemRef, spans_by_item: &BTreeMap<ItemRef, Vec<Span>>) -> bool {
    let Some(spans) = spans_by_item.get(item) else {
        return false;
    };
    let merges: Vec<_> = spans
        .iter()
        .filter(|span| span.kind == "pr_merged")
        .filter_map(|span| span.ts_key())
        .collect();
    if merges.is_empty() {
        return false;
    }
    spans
        .iter()
        .filter(|span| span.kind == "issue_reopened")
        .filter_map(|span| span.ts_key())
        .any(|reopen| merges.iter().any(|merge| reopen > *merge))
}

/// The `#<n>` references of a span's `issue_seen`-shaped attrs: the
/// references of the title, then of the body, without duplicates.
fn refs_of(span: &Span) -> Vec<u64> {
    let mut refs = Vec::new();
    let mut extend = |text: Option<String>| {
        if let Some(text) = text {
            for number in issue_refs(&text) {
                if !refs.contains(&number) {
                    refs.push(number);
                }
            }
        }
    };
    extend(str_attr(span, "title"));
    extend(str_attr(span, "body"));
    refs
}

/// The span's title or body names the regression.
fn names_regression(span: &Span) -> bool {
    [str_attr(span, "title"), str_attr(span, "body")]
        .into_iter()
        .flatten()
        .any(|text| {
            let lowered = text.to_lowercase();
            REGRESSION_WORDS.iter().any(|word| lowered.contains(word))
        })
}

/// One attr as a non-empty string.
fn str_attr(span: &Span, key: &str) -> Option<String> {
    span.attrs
        .get(key)
        .and_then(|value| value.as_str())
        .filter(|text| !text.is_empty())
        .map(|text| text.to_string())
}

/// The `owner`/`repo` of a `owner/repo` string, the two halves the
/// `revert_merged` attrs carry. A repo without a `/` has no owner:
/// `("", repo)`.
fn owner_of(repo: &str) -> &str {
    match repo.split_once('/') {
        Some((owner, _)) => owner,
        None => "",
    }
}

fn repo_name_of(repo: &str) -> &str {
    match repo.split_once('/') {
        Some((_, name)) => name,
        None => repo,
    }
}

/// The span of one escaped-defect link (issue #35): kind
/// `escaped_defect`, stage `improve`, source `spiral`, on the cause
/// item, stamped `ts` and `factory_version` by the caller (the core
/// takes no clock), carrying `evidence` in `attrs`, with `id` equal to
/// `span_id("spiral", "escaped:<cause>:<kind>:<evidence>")`.
pub fn escaped_defect_span(link: &DefectLink, ts: &str, factory_version: &str) -> Span {
    let id_seed = format!(
        "escaped:{}:{}:{}",
        link.cause,
        link.kind.as_str(),
        link.evidence
    );
    let mut attrs = serde_json::Map::new();
    attrs.insert(
        String::from("kind"),
        serde_json::Value::String(link.kind.as_str().into()),
    );
    attrs.insert(
        String::from("evidence"),
        serde_json::Value::Number(link.evidence.into()),
    );
    Span::new(
        span_id("spiral", &id_seed),
        ts.to_string(),
        Some(link.cause.clone()),
        None,
        Stage::Improve,
        "escaped_defect",
        "spiral",
        factory_version,
        attrs,
    )
}

/// The merged SHA of an item: `attrs.sha` of its newest `pr_merged`
/// span, the commit the shipping run landed. The regression ledger
/// rides on it (issue #35).
pub fn merged_sha(spans: &[Span]) -> Option<String> {
    latest_merge(spans).and_then(|(span, _)| str_attr_of_field(span, "sha"))
}

/// The acceptance-criteria body of an item: `attrs.body` of its newest
/// `issue_seen` span — the issue's own body, as the ingest cut it
/// (issue #35).
pub fn issue_body(spans: &[Span]) -> Option<String> {
    spans
        .iter()
        .filter(|span| span.kind == "issue_seen")
        .max_by_key(|span| span.ts_key())
        .and_then(|span| str_attr_of_field(span, "body"))
}

/// One attr as a non-empty string (the shared shape of the helpers
/// above).
fn str_attr_of_field(span: &Span, key: &str) -> Option<String> {
    span.attrs
        .get(key)
        .and_then(|value| value.as_str())
        .filter(|text| !text.is_empty())
        .map(|text| text.to_string())
}
