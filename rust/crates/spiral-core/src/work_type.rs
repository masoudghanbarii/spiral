//! spiral_core::work_type - what kind of work an item is (issue #4972):
//! a closed set, proposed from the issue's labels and overridden by a
//! `work_classified` record.
//!
//! Pure: takes data and returns data - no I/O, no clock (ADR-0001 D2).

use crate::span::{ItemRef, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// The span kind of one classification decision.
pub const WORK_CLASSIFIED: &str = "work_classified";

/// The spelling that removes an item's category.
pub const NONE: &str = "none";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkType {
    Feature,
    Fix,
    Refactor,
    Docs,
    Test,
    Chore,
}

impl WorkType {
    pub const ALL: [WorkType; 6] = [
        WorkType::Feature,
        WorkType::Fix,
        WorkType::Refactor,
        WorkType::Docs,
        WorkType::Test,
        WorkType::Chore,
    ];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            WorkType::Feature => "feature",
            WorkType::Fix => "fix",
            WorkType::Refactor => "refactor",
            WorkType::Docs => "docs",
            WorkType::Test => "test",
            WorkType::Chore => "chore",
        }
    }

    /// Strict: the canonical spellings only.
    #[must_use]
    pub fn parse(text: &str) -> Option<WorkType> {
        WorkType::ALL.into_iter().find(|kind| kind.as_str() == text)
    }
}

/// The proposal the issue's labels make; `None` when they name no
/// category or two different ones.
fn proposed(spans: &[Span]) -> Option<WorkType> {
    let labels = spans
        .iter()
        .filter(|span| span.kind == "queued")
        .filter_map(|span| Some((span.ts_key(), span.attrs.get("labels")?.as_array()?)))
        .max_by_key(|(ts, _)| *ts)?
        .1;
    let mut named = labels.iter().filter_map(|label| match label.as_str()? {
        "bug" => Some(WorkType::Fix),
        "enhancement" => Some(WorkType::Feature),
        "documentation" => Some(WorkType::Docs),
        _ => None,
    });
    let first = named.next()?;
    named.all(|other| other == first).then_some(first)
}

fn revision(span: &Span) -> u64 {
    span.attrs
        .get("revision")
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// The item's one current category. The highest revision decides
/// (whole-second stamps do not order two decisions); a decision naming
/// no known category leaves the item unclassified.
#[must_use]
pub fn current(spans: &[Span]) -> Option<WorkType> {
    let decided = spans
        .iter()
        .filter(|span| span.kind == WORK_CLASSIFIED)
        .max_by_key(|span| (revision(span), span.ts_key()));
    match decided {
        Some(span) => span
            .attrs
            .get("work_type")
            .and_then(Value::as_str)
            .and_then(WorkType::parse),
        None => proposed(spans),
    }
}

/// The record of one decision superseding every earlier one in `spans`;
/// `None` removes the category.
#[must_use]
pub fn classification_span(
    item: &ItemRef,
    spans: &[Span],
    work_type: Option<WorkType>,
    source: &str,
    ts: &str,
    factory_version: &str,
) -> Span {
    let next = spans
        .iter()
        .filter(|span| span.kind == WORK_CLASSIFIED)
        .map(revision)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    let mut attrs = Map::new();
    attrs.insert(
        "work_type".into(),
        json!(work_type.map_or(NONE, WorkType::as_str)),
    );
    attrs.insert("revision".into(), json!(next));
    Span::new(
        crate::span::span_id("spiral", &format!("{WORK_CLASSIFIED}:{item}:{next}:{ts}")),
        ts.to_string(),
        Some(item.clone()),
        None,
        Stage::Plan,
        WORK_CLASSIFIED,
        source,
        factory_version,
        attrs,
    )
}
