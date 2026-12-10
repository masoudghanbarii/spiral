//! spiral_core::verify — the acceptance-criteria contract (ADR-0001 D6,
//! issue #25). The verifier checks a change against an implementation
//! issue's `## Acceptance criteria` checklist. This module is the pure
//! half of that loop:
//!
//!   - [`Criterion`], one checklist item, and [`parse_criteria`], the
//!     reader that picks the items out of an issue body;
//!   - [`CriterionResult`], [`Overall`] and [`Verdict`], the verifier's
//!     structured output, and [`parse_verdict`], which reads that output
//!     out of an agent's (mostly prose) reply;
//!   - [`verdict_span`], the verdict as a D4 span;
//!   - [`feedback_comment`] / [`park_comment`], the D6/D8 report comments.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning;
//! time is passed in (ADR-0001 D2). Running the agent and posting the
//! comments is V3 work, outside this module.

use crate::span::{span_id, ItemRef, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

// ---------------------------------------------------------------- criteria

/// One acceptance criterion from an issue body (ADR-0001 D6.2): a
/// task-list item under the `## Acceptance criteria` heading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Criterion {
    /// 1-based position under the heading.
    pub index: u64,
    /// The item text, with any continuation lines joined in.
    pub text: String,
    /// Whether the checkbox was ticked (`[x]`) in the body.
    pub checked: bool,
}

/// One per-criterion result of the verifier agent (ADR-0001 D6.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CriterionResult {
    /// The [`Criterion::index`] the result answers.
    pub index: u64,
    /// The agent judged the change to meet the criterion.
    pub pass: bool,
    /// The agent's evidence for its judgement.
    pub evidence: String,
}

/// The overall verdict (ADR-0001 D6.3), serialised in lowercase:
/// `pass`, `fail`, `skipped`, `error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Overall {
    /// Every criterion passes.
    Pass,
    /// At least one criterion fails.
    Fail,
    /// No criteria to check against.
    Skipped,
    /// The agent's output could not be read against the criteria.
    Error,
}

impl Overall {
    /// The lowercase string form, as it lands in a span's `attrs.overall`
    /// (the state fold reads `"fail"` from there, ADR-0001 D5).
    pub fn as_str(self) -> &'static str {
        match self {
            Overall::Pass => "pass",
            Overall::Fail => "fail",
            Overall::Skipped => "skipped",
            Overall::Error => "error",
        }
    }
}

/// A verifier verdict (ADR-0001 D6.3): the agent's overall judgement, the
/// per-criterion results behind it, and where the judgement applies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    /// The work item the verdict is about.
    pub item: ItemRef,
    /// The pull request that was checked, if any.
    pub pr: Option<u64>,
    /// The commit SHA that was checked.
    pub sha: String,
    /// The model that produced the verdict.
    pub model: String,
    /// The overall judgement.
    pub overall: Overall,
    /// One result per criterion the agent answered.
    pub results: Vec<CriterionResult>,
    /// A human-readable note; names the problem for [`Overall::Error`].
    pub note: String,
}

/// The first heading whose level is 2, 3 or 4 and whose trimmed,
/// lowercased text matches `name`, as `(level, byte offset of the
/// heading line)`.
fn find_heading(body: &str, name: &str) -> Option<(usize, usize)> {
    const LEVELS: std::ops::RangeInclusive<usize> = 2..=4;
    let mut start = 0usize;
    for piece in body.split_inclusive('\n') {
        let line = piece.trim_end_matches(['\n', '\r']);
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            let level = trimmed.bytes().take_while(|b| *b == b'#').count();
            if LEVELS.contains(&level) && heading_text(trimmed).eq_ignore_ascii_case(name) {
                return Some((level, start));
            }
        }
        start += piece.len();
    }
    None
}

/// The text of a heading line: the `#`s dropped, any closing `#`s
/// dropped, the rest trimmed.
fn heading_text(line: &str) -> String {
    let text = line.trim_start_matches('#');
    let text = text.trim().trim_end_matches('#').trim();
    text.to_string()
}

/// Is this line a task-list item, and what does it say? Returns
/// `(checked, text)` for `- [x] item` / `* [ ] item` shapes (the `x` in
/// either case), or `None` for anything else.
fn task_item(line: &str) -> Option<(bool, &str)> {
    let trimmed = line.trim_start();
    let body = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))?;
    let body = body.strip_prefix('[')?;
    let (mark, rest) = body.split_once(']')?;
    let checked = match mark {
        " " => false,
        mark if mark.eq_ignore_ascii_case("x") => true,
        _ => return None,
    };
    Some((checked, rest.trim()))
}

/// Parse an issue body into its acceptance criteria (ADR-0001 D6.2): the
/// task-list items under the first heading of level 2, 3 or 4 whose text
/// (trimmed, lowercased) is `acceptance criteria`, collected until the
/// next heading of the same or a higher level, or the end of the body. A
/// line indented under an item that is not itself a task-list item
/// continues that item's text, joined with a single space. A body without
/// the heading, or with no items under it, yields an empty list.
pub fn parse_criteria(body: &str) -> Vec<Criterion> {
    const HEADING: &str = "acceptance criteria";
    let Some((level, start)) = find_heading(body, HEADING) else {
        return Vec::new();
    };
    let mut criteria: Vec<Criterion> = Vec::new();
    for piece in body[start..].split_inclusive('\n').skip(1) {
        let line = piece.trim_end_matches(['\n', '\r']);
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            // A Markdown heading. The section ends at the same or a
            // higher level; a deeper heading does not.
            let level_here = trimmed.bytes().take_while(|b| *b == b'#').count();
            if level_here <= level {
                break;
            }
            continue;
        }
        if let Some((checked, text)) = task_item(line) {
            criteria.push(Criterion {
                index: criteria.len() as u64 + 1,
                text: text.to_string(),
                checked,
            });
        } else if !criteria.is_empty() && !trimmed.is_empty() && line.starts_with([' ', '\t']) {
            // An indented continuation line: append with one space.
            let last = criteria.last_mut().expect("criteria is non-empty");
            last.text.push(' ');
            last.text.push_str(trimmed);
        }
    }
    criteria
}

// ----------------------------------------------------------------- verdict

/// Extract the first complete JSON object from `text`, tolerating prose
/// and code fences around it: the candidate regions are scanned in text
/// order, and the first one that is valid JSON wins (a brace inside a
/// prose sentence must not eat the real verdict after it). When no
/// candidate is valid JSON, the first complete candidate is returned so
/// the caller can name "invalid JSON"; `None` only when the text holds
/// no balanced object at all.
fn first_json_object(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut first_balanced: Option<&str> = None;
    for (start, &byte) in bytes.iter().enumerate() {
        if byte != b'{' {
            continue;
        }
        // Scan forward for the matching close brace, honouring strings
        // and escapes inside.
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        for (offset, &byte) in bytes[start..].iter().enumerate() {
            let end = start + offset;
            if in_string {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    in_string = false;
                }
                continue;
            }
            match byte {
                b'"' => in_string = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        let slice = &text[start..=end];
                        if serde_json::from_str::<Value>(slice).is_ok() {
                            return Some(slice);
                        }
                        first_balanced.get_or_insert(slice);
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    first_balanced
}

/// Parse an issue body into its acceptance-criteria verdict (ADR-0001
/// D6.3). `agent_output` may carry the JSON verdict object (the shape
/// `{"results": [{"index": 1, "pass": true, "evidence": "…"}]}`) inside
/// prose or a fenced code block; [`first_json_object`] digs it out. With
/// an empty `criteria` list there is nothing to check: `Skipped`. A
/// unreadable output — no JSON object, invalid JSON, a missing or
/// duplicated index, an index outside `criteria` — is `Error`, with the
/// problem named in the note. Otherwise every passing result gives
/// `Pass`, anything else `Fail`.
pub fn parse_verdict(
    agent_output: &str,
    criteria: &[Criterion],
    item: &ItemRef,
    pr: Option<u64>,
    sha: &str,
    model: &str,
) -> Verdict {
    let common = |overall, results, note| Verdict {
        item: item.clone(),
        pr,
        sha: sha.into(),
        model: model.into(),
        overall,
        results,
        note,
    };
    if criteria.is_empty() {
        return common(
            Overall::Skipped,
            Vec::new(),
            "no acceptance criteria".into(),
        );
    }
    let Some(json) = first_json_object(agent_output) else {
        return common(
            Overall::Error,
            Vec::new(),
            "no JSON object in the output".into(),
        );
    };
    let Ok(value) = serde_json::from_str::<Value>(json) else {
        return common(
            Overall::Error,
            Vec::new(),
            "invalid JSON in the output".into(),
        );
    };
    let Some(values) = value
        .get("results")
        .and_then(Value::as_array)
        .map(|array| array.to_vec())
    else {
        return common(
            Overall::Error,
            Vec::new(),
            "no \"results\" array in the JSON".into(),
        );
    };

    let mut results: Vec<CriterionResult> = Vec::new();
    let mut seen: Vec<u64> = Vec::new();
    for value in &values {
        let Some(index) = value.get("index").and_then(Value::as_u64) else {
            return common(
                Overall::Error,
                Vec::new(),
                "a result is missing its \"index\"".into(),
            );
        };
        if seen.contains(&index) {
            return common(
                Overall::Error,
                Vec::new(),
                format!("duplicate index {index}"),
            );
        }
        if !criteria.iter().any(|criterion| criterion.index == index) {
            return common(Overall::Error, Vec::new(), format!("unknown index {index}"));
        }
        seen.push(index);
        results.push(CriterionResult {
            index,
            pass: value.get("pass").and_then(Value::as_bool).unwrap_or(false),
            evidence: value
                .get("evidence")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into(),
        });
    }
    let overall = if results.iter().all(|result| result.pass) {
        Overall::Pass
    } else {
        Overall::Fail
    };
    common(overall, results, String::new())
}

/// The verdict as a D4 span: kind `verdict`, stage `verify`, source
/// `spiral`, the judgement and its context in `attrs`. The id
/// distinguishes verdicts by item, SHA and overall
/// (`verdict:<item>:<sha>:<overall>`), so re-ingesting the same verdict
/// is idempotent.
pub fn verdict_span(verdict: &Verdict, ts: &str, factory_version: &str) -> Span {
    let raw = format!(
        "verdict:{}:{}:{}",
        verdict.item,
        verdict.sha,
        verdict.overall.as_str()
    );
    let attrs: Map<String, Value> = [
        ("overall", Value::from(verdict.overall.as_str())),
        (
            "results",
            serde_json::to_value(&verdict.results).unwrap_or_default(),
        ),
        ("pr", serde_json::to_value(verdict.pr).unwrap_or_default()),
        ("sha", Value::from(verdict.sha.as_str())),
        ("model", Value::from(verdict.model.as_str())),
        ("note", Value::from(verdict.note.as_str())),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value))
    .collect();
    Span::new(
        span_id("spiral", &raw),
        ts.into(),
        Some(verdict.item.clone()),
        None,
        Stage::Verify,
        "verdict",
        "spiral",
        factory_version,
        attrs,
    )
}

// ---------------------------------------------------------------- comments

/// Every failed criterion the verdict mentions, as `(index, text,
/// evidence)`, in verdict order. The feedback and park comments are
/// built from this list.
fn failed_parts<'a>(
    verdict: &'a Verdict,
    criteria: &'a [Criterion],
) -> Vec<(u64, &'a str, &'a str)> {
    verdict
        .results
        .iter()
        .filter(|result| !result.pass)
        .filter_map(|result| {
            let text = criteria
                .iter()
                .find(|criterion| criterion.index == result.index)
                .map(|criterion| criterion.text.as_str())?;
            Some((result.index, text, result.evidence.as_str()))
        })
        .collect()
}

/// The retry comment (ADR-0001 D6.5): Markdown listing each failed
/// criterion with its text and the agent's evidence, then one line asking
/// for a fix on the same branch. Contains no HTML comment, so the daemon
/// treats the comment as a new event and re-runs the builder.
pub fn feedback_comment(verdict: &Verdict, criteria: &[Criterion]) -> String {
    let mut comment = String::from("**Verifier rejected this change.** Failed criteria:\n\n");
    for (index, text, evidence) in failed_parts(verdict, criteria) {
        comment.push_str(&format!("- Criteria {index}: {text}\n"));
        if evidence.is_empty() {
            comment.push_str("  Evidence: (none given)\n");
        } else {
            comment.push_str(&format!("  Evidence: {evidence}\n"));
        }
    }
    comment.push_str("Please fix the failing criteria and push to the same branch.");
    comment
}

/// The park comment (ADR-0001 D6.6): Markdown stating the item is parked
/// after `retries` failed verdicts, listing the criteria still failing,
/// and ending with `marker` on its own line — the marker keeps the park
/// comment from re-triggering the daemon.
pub fn park_comment(
    verdict: &Verdict,
    criteria: &[Criterion],
    retries: usize,
    marker: &str,
) -> String {
    let mut comment = format!(
        "**Parked.** This item is parked after {retries} failed verdict(s). Still failing:\n\n"
    );
    for (index, text, evidence) in failed_parts(verdict, criteria) {
        comment.push_str(&format!("- Criteria {index}: {text}\n"));
        comment.push_str(&format!("  Evidence: {evidence}\n"));
    }
    comment.push('\n');
    comment.push_str(marker);
    comment
}
