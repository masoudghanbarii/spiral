//! spiral_core::verify - the acceptance-criteria contract (ADR-0001 D6,
//! issue #25). The verifier checks a change against an implementation
//! issue's `## Acceptance criteria` checklist. This module is the pure
//! half of that loop:
//!
//!   - [`Criterion`], one checklist item, and [`parse_criteria`], the
//!     reader that picks the items out of an issue body;
//!   - [`CriterionResult`], [`Overall`] and [`Verdict`], the verifier's
//!     structured output, and [`parse_verdict`], which reads that output
//!     out of an agent's (mostly prose) reply;
//!   - [`render_verifier_prompt`], the prompt the verifier agent runs on
//!     (issue #29), with the diff truncated to a character budget;
//!   - [`verdict_span`], the verdict as a D4 span, and the readers that
//!     rebuild a verdict and its criteria from such a span;
//!   - [`feedback_comment`] / [`park_comment`], the D6/D8 report comments.
//!
//! Pure: takes data and returns data - no I/O, no clock, no spawning;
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

    /// The [`Overall`] named by its lowercase string form (issue #29):
    /// the reader for `attrs.overall`. `None` for any other string.
    pub fn from_name(name: &str) -> Option<Overall> {
        match name {
            "pass" => Some(Overall::Pass),
            "fail" => Some(Overall::Fail),
            "skipped" => Some(Overall::Skipped),
            "error" => Some(Overall::Error),
            _ => None,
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
/// `(checked, text)` for `[x]` / `[ ]` (the `x` in either case) after any
/// Markdown list marker (`-`, `*`, `+`, `1.`, `1)`), or `None` for
/// anything else.
fn task_item(line: &str) -> Option<(bool, &str)> {
    let body = after_list_marker(line.trim_start())?.strip_prefix('[')?;
    let (mark, rest) = body.split_once(']')?;
    let checked = match mark {
        " " => false,
        mark if mark.eq_ignore_ascii_case("x") => true,
        _ => return None,
    };
    Some((checked, rest.trim()))
}

/// What follows a list marker and its space.
fn after_list_marker(line: &str) -> Option<&str> {
    let rest = line.strip_prefix(['-', '*', '+']).or_else(|| {
        let number = line.trim_start_matches(|c: char| c.is_ascii_digit());
        (number.len() < line.len())
            .then(|| number.strip_prefix(['.', ')']))
            .flatten()
    })?;
    rest.strip_prefix([' ', '\t']).map(str::trim_start)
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

/// The span kind of an item's frozen criteria (issue #5071).
pub const FROZEN_CRITERIA_KIND: &str = "criteria_frozen";

/// The `criteria_frozen` span: the checklist as the issue body carried it
/// before an agent ran. The id of an item's first freeze names the item
/// alone, so the store keeps it whatever later runs read. A person's retry
/// (`refresh`) writes a newer one under its own id.
pub fn criteria_frozen_span(
    item: &ItemRef,
    run: u64,
    refresh: bool,
    criteria: &[Criterion],
    ts: &str,
    factory_version: &str,
) -> Span {
    let attrs = [("criteria".to_string(), serde_json::json!(criteria))]
        .into_iter()
        .collect();
    let key = if refresh {
        format!("{FROZEN_CRITERIA_KIND}:{item}:{run}:{ts}")
    } else {
        format!("{FROZEN_CRITERIA_KIND}:{item}")
    };
    Span::new(
        span_id("spiral", &key),
        ts.to_string(),
        Some(item.clone()),
        Some(run),
        Stage::Build,
        FROZEN_CRITERIA_KIND,
        "spiral",
        factory_version,
        attrs,
    )
}

/// The newest frozen criteria on an item's trail; `None` when no run froze
/// any.
pub fn frozen_criteria(spans: &[Span]) -> Option<Vec<Criterion>> {
    spans
        .iter()
        .filter(|span| span.kind == FROZEN_CRITERIA_KIND)
        .max_by_key(|span| (span.ts.as_str(), span.run))
        .map(criteria_from_span)
}

// ----------------------------------------------------------------- verdict

/// The default character budget of the rendered verifier prompt (issue
/// #29): the diff is truncated so the whole prompt stays within this.
pub const VERIFIER_PROMPT_MAX_CHARS: usize = 60_000;

/// The daemon's run marker (issue #29): report comments that end with it
/// start no new builder run. The feedback comment carries no marker - the
/// daemon treats that comment as a new event and re-runs the builder.
pub const DAEMON_MARKER: &str = "<!-- issue-agent:autonomous-run -->";

/// Render the verifier prompt (issue #29): `template` with the
/// `{{issue_title}}`, `{{criteria}}`, `{{diff}}` and `{{ci}}` placeholders
/// filled. The criteria render as a numbered list; `ci_summary` lines go
/// in as given. The diff is truncated so the whole prompt stays within
/// `max_chars` characters ([`VERIFIER_PROMPT_MAX_CHARS`] is the shipped
/// budget); when characters of the diff were omitted, a final line right
/// after the diff states how many. A prompt whose other material alone
/// exceeds `max_chars` still renders (the budget is a diff budget), but a
/// missing `{{diff}}` placeholder renders nothing in its place.
pub fn render_verifier_prompt(
    template: &str,
    issue_title: &str,
    criteria: &[Criterion],
    diff: &str,
    ci_summary: &str,
    max_chars: usize,
) -> String {
    // CI output, diffs, titles and criteria text are diagnostic material
    // that can echo rejected credentials: scrub each through the shared
    // redactor before it enters the prompt (issue #5633).
    let issue_title = crate::redact::redact_diagnostic(issue_title);
    let ci_summary = crate::redact::redact_diagnostic(ci_summary);
    let diff = crate::redact::redact_diagnostic(diff);
    let criteria_block = criteria
        .iter()
        .map(|criterion| {
            format!(
                "{}. {}",
                criterion.index,
                crate::redact::redact_diagnostic(&criterion.text)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let filled = |diff_slot: &str| {
        template
            .replace("{{issue_title}}", &issue_title)
            .replace("{{criteria}}", &criteria_block)
            .replace("{{ci}}", &ci_summary)
            .replace("{{diff}}", diff_slot)
    };

    let Some((_before, _after)) = template.split_once("{{diff}}") else {
        // No diff placeholder: the other material is all there is.
        return filled("");
    };

    // The budget for the diff slot is what is left of `max_chars` once
    // the rest of the prompt is rendered. The omission note itself counts
    // in, and its own length depends on the number it states, so the cut
    // point is found by starting from the full budget and shrinking until
    // kept diff plus note fit together (issue #29: the prompt never
    // exceeds `max_chars`).
    let rest = filled("");
    let budget = max_chars.saturating_sub(rest.chars().count());
    let diff_chars = diff.chars().count();
    if diff_chars <= budget {
        // The whole diff fits; nothing was omitted, nothing to state.
        return filled(&diff);
    }

    // The note always renders; the diff gets what is left after it.
    let mut kept =
        budget.saturating_sub("[diff truncated: 12345678901234567890 characters omitted]".len());
    let (kept, note) = loop {
        let omitted = diff_chars - kept;
        let note = format!("[diff truncated: {omitted} characters omitted]");
        let total = kept + note.chars().count() + 2; // blank line before the note
        if total <= budget || kept == 0 {
            break (kept, note);
        }
        kept = kept.saturating_sub(total - budget);
    };
    let kept_diff: String = diff.chars().take(kept).collect();
    let mut slot = String::with_capacity(kept + note.len() + 2);
    slot.push_str(&kept_diff);
    slot.push_str("\n\n");
    slot.push_str(&note);
    filled(&slot)
}

/// The byte offset of the brace closing the object opened at `start`,
/// honouring strings and escapes inside.
fn object_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (end, &byte) in bytes.iter().enumerate().skip(start) {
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
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(end);
                }
            }
            _ => {}
        }
    }
    None
}

/// The verdict's keys alone: a derived reader refuses a repeated field,
/// which [`Value`] would settle silently by taking the last one.
#[derive(Deserialize)]
struct VerdictKeys {
    #[serde(rename = "results")]
    _results: Option<Vec<ResultKeys>>,
}

#[derive(Deserialize)]
struct ResultKeys {
    #[serde(rename = "index")]
    _index: Option<Value>,
    #[serde(rename = "pass")]
    _pass: Option<Value>,
    #[serde(rename = "evidence")]
    _evidence: Option<Value>,
}

/// The one verdict in `text`, tolerating prose and code fences around it: a
/// brace inside a prose sentence must not eat the real verdict after it.
/// With no object carrying `results`, the first valid object is returned so
/// the caller can name what it lacks. `Err` says why there is no single
/// answer: two verdicts that differ (an echoed example before the real
/// one), a repeated key, a verdict that does not parse, or no object.
fn verdict_object(text: &str) -> Result<Value, &'static str> {
    const INVALID: &str = "invalid JSON in the output";
    let mut verdict: Option<Value> = None;
    let mut other: Option<Value> = None;
    let (mut invalid, mut unreadable) = (false, false);
    let mut next = 0;
    for (start, _) in text.match_indices('{') {
        if start < next {
            continue;
        }
        let end = object_end(text.as_bytes(), start);
        let slice = &text[start..=end.unwrap_or(text.len() - 1)];
        let parsed = end.and_then(|end| {
            let value = serde_json::from_str::<Value>(slice).ok()?;
            Some((end, value))
        });
        let Some((end, value)) = parsed else {
            invalid |= end.is_some();
            // It opens as a verdict and judges something, so it cannot be
            // passed over as prose.
            unreadable |=
                slice[1..].trim_start().starts_with("\"results\"") && slice.contains("\"pass\"");
            continue;
        };
        next = end + 1;
        if value.get("results").is_none() {
            other.get_or_insert(value);
            continue;
        }
        if serde_json::from_str::<VerdictKeys>(slice)
            .is_err_and(|error| error.to_string().starts_with("duplicate field"))
        {
            return Err("duplicate key in the verdict");
        }
        if verdict.as_ref().is_some_and(|first| *first != value) {
            return Err("more than one verdict in the output");
        }
        verdict = Some(value);
    }
    match verdict.or(other) {
        _ if unreadable => Err(INVALID),
        Some(value) => Ok(value),
        None if invalid => Err(INVALID),
        None => Err("no JSON object in the output"),
    }
}

/// Parse an issue body into its acceptance-criteria verdict (ADR-0001
/// D6.3). `agent_output` may carry the JSON verdict object (the shape
/// `{"results": [{"index": 1, "pass": true, "evidence": "…"}]}`) inside
/// prose or a fenced code block; [`verdict_object`] digs it out. With
/// an empty `criteria` list there is nothing to check: `Skipped`. An
/// unreadable output - no JSON object, invalid JSON, two differing
/// verdicts, a repeated key, a missing or duplicated index, an index
/// outside `criteria` - is `Error`, with the problem named in the note. A criterion left without a result is named in
/// the note too: any answered failure still gives `Fail`, otherwise it is
/// `Error`. With every criterion answered, all passing gives `Pass`,
/// anything else `Fail`.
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
    let value = match verdict_object(agent_output) {
        Ok(value) => value,
        Err(problem) => return common(Overall::Error, Vec::new(), problem.into()),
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
    // `all` over nothing is true, so an unanswered criterion must not reach it.
    let missing: Vec<String> = criteria
        .iter()
        .filter(|criterion| !seen.contains(&criterion.index))
        .map(|criterion| criterion.index.to_string())
        .collect();
    let note = if missing.is_empty() {
        String::new()
    } else {
        format!("no result for index {}", missing.join(", "))
    };
    // An answered failure stands: an `Error` would let a retry drop it.
    if results.iter().any(|result| !result.pass) {
        return common(Overall::Fail, results, note);
    }
    if !missing.is_empty() {
        return common(Overall::Error, Vec::new(), note);
    }
    common(Overall::Pass, results, note)
}

/// The verdict as a D4 span: kind `verdict`, stage `verify`, source
/// `spiral`, the judgement and its context in `attrs`. The id
/// distinguishes verdicts by item, SHA, overall and `attempt`
/// (`verdict:<item>:<sha>:<overall>:<attempt>`), so re-ingesting the same
/// verdict is idempotent while distinct attempts for one SHA - a retry
/// after an `error`, say - stay separate spans. `attempt` counts the
/// verdicts that came before this one for the SHA (0-based); the caller
/// does the counting, since it is the one reading the store. The criteria
/// the verdict judged ride along in `attrs.criteria`, so the report
/// comments (issue #29) can be rebuilt from the span alone.
pub fn verdict_span(
    verdict: &Verdict,
    criteria: &[Criterion],
    attempt: u64,
    ts: &str,
    factory_version: &str,
) -> Span {
    let raw = format!(
        "verdict:{}:{}:{}:{}",
        verdict.item,
        verdict.sha,
        verdict.overall.as_str(),
        attempt
    );
    let attrs: Map<String, Value> = [
        ("overall", Value::from(verdict.overall.as_str())),
        (
            "results",
            serde_json::to_value(&verdict.results).unwrap_or_default(),
        ),
        (
            "criteria",
            serde_json::to_value(criteria).unwrap_or_default(),
        ),
        ("pr", serde_json::to_value(verdict.pr).unwrap_or_default()),
        ("sha", Value::from(verdict.sha.as_str())),
        ("model", Value::from(verdict.model.as_str())),
        ("note", Value::from(verdict.note.as_str())),
        ("attempt", Value::from(attempt)),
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

/// The check run's output summary (issue #4976): the status line, then how
/// many criteria the latest verdict on `sha` found met, which it did not,
/// and the run it followed. Numbers only: criterion and evidence text never
/// reach the check. The line alone when there is no judged verdict.
#[must_use]
pub fn check_summary(line: &str, spans: &[Span], item: &ItemRef, sha: &str) -> String {
    let found = spans.iter().enumerate().rfind(|(_, span)| {
        span.kind == "verdict"
            && span.item.as_ref() == Some(item)
            && span.attrs.get("sha").and_then(Value::as_str) == Some(sha)
    });
    let Some((at, span)) = found else {
        return line.to_string();
    };
    let criteria = criteria_from_span(span);
    let Some(verdict) = verdict_from_span(span)
        .filter(|verdict| matches!(verdict.overall, Overall::Pass | Overall::Fail))
    else {
        return line.to_string();
    };
    if criteria.is_empty() {
        return line.to_string();
    }
    let unmet: Vec<String> = criteria
        .iter()
        .filter(|criterion| {
            let mut answers = verdict
                .results
                .iter()
                .filter(|result| result.index == criterion.index)
                .peekable();
            answers.peek().is_none() || answers.any(|result| !result.pass)
        })
        .map(|criterion| criterion.index.to_string())
        .collect();
    let mut summary = format!(
        "{line}\n\n{} of {} acceptance criteria met.",
        criteria.len() - unmet.len(),
        criteria.len()
    );
    if !unmet.is_empty() {
        summary.push_str(&format!(" Not met: {}.", unmet.join(", ")));
    }
    if let Some(run) = spans[..at]
        .iter()
        .rev()
        .filter(|span| span.kind == "run_started")
        .find_map(|span| span.run)
    {
        summary.push_str(&format!("\nVerdict on {item}, after Spiral run {run}."));
    }
    summary
}

/// The criteria a `verdict` span judged, read back from its
/// `attrs.criteria` ([`verdict_span`] writes them). An empty list when
/// the span carries none - a span without criteria has nothing for the
/// report comments to quote.
pub fn criteria_from_span(span: &Span) -> Vec<Criterion> {
    match span.attrs.get("criteria") {
        Some(Value::Array(_)) => {
            serde_json::from_value(span.attrs["criteria"].clone()).unwrap_or_default()
        }
        _ => Vec::new(),
    }
}

/// Rebuild the [`Verdict`] a `verdict` span recorded (issue #29), so the
/// decide step can build the report comments from the stored span alone.
/// `Some` only for a span of kind `verdict` whose overall reads back.
pub fn verdict_from_span(span: &Span) -> Option<Verdict> {
    if span.kind != "verdict" {
        return None;
    }
    let attrs = &span.attrs;
    let overall = attrs
        .get("overall")
        .and_then(Value::as_str)
        .and_then(Overall::from_name)?;
    let results: Vec<CriterionResult> = attrs
        .get("results")
        .and_then(|value| serde_json::from_value(value.clone()).ok())
        .unwrap_or_default();
    let mut note: String = attrs
        .get("note")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .into();
    // A pass stored before every criterion had to be answered (issue
    // #4949) is no pass.
    let partial = overall == Overall::Pass
        && criteria_from_span(span).iter().any(|criterion| {
            !results
                .iter()
                .any(|result| result.index == criterion.index && result.pass)
        });
    let overall = if partial {
        note = "the stored pass does not cover every criterion".into();
        Overall::Error
    } else {
        overall
    };
    Some(Verdict {
        item: span.item.clone()?,
        pr: attrs.get("pr").and_then(attr_u64),
        sha: attrs
            .get("sha")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        model: attrs
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        overall,
        results,
        note,
    })
}

/// An attribute as a run/pr number: a JSON number, or a numeric string
/// (the same reading the state fold applies).
fn attr_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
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
    // A non-empty note names what the evidence gates missed (issue
    // #248): the criteria above may all pass while the visual or
    // failure-mode evidence fails, so the note is the actionable part.
    if !verdict.note.is_empty() {
        comment.push_str(&format!("\nNote: {}\n", verdict.note));
    }
    comment.push_str("Please fix the failing criteria and push to the same branch.");
    comment
}

/// The park comment for an item the verifier could not judge at all
/// (issue #29, rule 6's side exit): states the "verifier unavailable"
/// problem with the commit and the attempt count, names the last error
/// when one is known, and ends with `marker` on its own line so the park
/// comment starts no new builder run.
pub fn unavailable_park_comment(
    sha: &str,
    attempts: usize,
    last_error: &str,
    marker: &str,
) -> String {
    let mut comment = format!(
        "**Parked.** The independent verifier could not judge this change (commit `{sha}`). \
Attempts: {attempts}. Reason: {reason}\n",
        reason = VERIFIER_UNAVAILABLE_NOTE,
    );
    if !last_error.is_empty() {
        comment.push_str(&format!("\nLast verifier error: {last_error}\n"));
    }
    comment.push_str(
        "\nPlease re-run the factory, or open a new issue to retry the verification.\n\n",
    );
    comment.push_str(marker);
    comment
}

/// The reason line of the unavailable park comment: the fixed note
/// [`crate::decide::VERIFIER_UNAVAILABLE`] names, kept here so the
/// wording lives beside the comment builders.
const VERIFIER_UNAVAILABLE_NOTE: &str = "verifier unavailable";

/// The park comment (ADR-0001 D6.6): Markdown stating the item is parked
/// after `retries` failed verdicts, listing the criteria still failing,
/// and ending with `marker` on its own line - the marker keeps the park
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

#[cfg(test)]
mod check_summary_tests {
    use super::*;

    #[test]
    fn the_check_tallies_the_latest_verdict_without_its_text() {
        let item = ItemRef {
            owner: "o".into(),
            repo: "r".into(),
            issue: 1,
        };
        let criteria: Vec<Criterion> = (1..=3)
            .map(|index| Criterion {
                index,
                text: "secret criterion".into(),
                checked: false,
            })
            .collect();
        let answer = |index, pass| CriterionResult {
            index,
            pass,
            evidence: "secret evidence".into(),
        };
        let mut verdict = Verdict {
            item: item.clone(),
            pr: Some(2),
            sha: "abc".into(),
            model: "m".into(),
            overall: Overall::Fail,
            results: vec![answer(1, true), answer(2, false)],
            note: "secret note".into(),
        };
        let spans = [verdict_span(&verdict, &criteria, 1, "t", "v")];
        let summary = check_summary("verification failed", &spans, &item, "abc");
        assert_eq!(
            summary,
            "verification failed\n\n1 of 3 acceptance criteria met. Not met: 2, 3."
        );
        assert_eq!(check_summary("line", &spans, &item, "other"), "line");
        verdict.overall = Overall::Error;
        let spans = [verdict_span(&verdict, &criteria, 2, "t", "v")];
        assert_eq!(check_summary("line", &spans, &item, "abc"), "line");
    }
}
