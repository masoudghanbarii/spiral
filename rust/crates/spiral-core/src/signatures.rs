//! spiral_core::signatures - the engine analysis's failure signatures
//! (ADR-0001 D8, issue #37). The hill-climbing loop's analysis step: an
//! agent reads the recurring failures in the traces and proposes the
//! smallest durable fix, which lands as a labelled improvement issue the
//! normal factory flow implements and verifies (H2).
//!
//! The pieces, all pure:
//!
//!   - [`signature`], the `<stage>/<kind>/<detail>` signature of one
//!     failure span, and [`signature_hash`], its 16-hex FNV-1a identity;
//!   - [`top_signatures`], the window's failures counted and ordered, and
//!     [`candidates`], the subset worth an issue under `[improve]`;
//!   - the [`Proposal`] read out of an agent's answer, [`validate_proposal`]
//!     and [`proposal_issue_body`], the issue text with the
//!     `<!-- spiral:signature:<hash> -->` marker line;
//!   - [`render_analysis_prompt`], the `factory/prompts/analysis.md`
//!     rendering with up to five sample spans, attributes cut to 1000
//!     characters each;
//!   - [`analysis_run_span`], the `analysis_run` fact, and
//!     [`analysis_due`], the at-most-once-per-`every_hours` throttle;
//!   - [`window_spans`], the spans of the last `improve.window_items`
//!     items - the analysis window.
//!
//! Pure: takes data and returns data - no I/O, no clock, no spawning
//! (ADR-0001 D2). The GitHub reads (`open_issues_with_label`), the agent
//! call and the effect live in spiral-exec and spiral-cli.

use crate::factory::Improve;
use crate::release::glob_match;
use crate::span::{is_hex_id, ts_key, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;

/// The label of every improvement issue (issue #37): how the analysis
/// finds its own open issues and how a human finds them (`gh issue list
/// --label factory-improvement`). The label itself is owner-created (the
/// issue's explicit out of scope).
pub const IMPROVE_LABEL: &str = "factory-improvement";

/// The span kind of one analysis pass (issue #37): the counts of the
/// window, the candidates and what became of them. Its ts is what
/// [`analysis_due`] reads - the at-most-once-per-`every_hours` mark.
pub const ANALYSIS_RUN: &str = "analysis_run";

/// The marker line's prefix, `<!-- spiral:signature:` - the last line of
/// an improvement issue's body (issue #37), parsed back by
/// [`marker_hash`].
pub const MARKER_PREFIX: &str = "<!-- spiral:signature:";
/// The marker line's suffix, ` -->`.
pub const MARKER_SUFFIX: &str = " -->";

/// The characters an attribute's rendered value is cut to in the analysis
/// prompt's samples (issue #37).
pub const SAMPLE_ATTR_LIMIT: usize = 1000;

/// The characters a signature's normalised detail is cut to (issue #37).
const DETAIL_LIMIT: usize = 120;

/// The sample spans the prompt carries (issue #37).
const SAMPLE_LIMIT: usize = 5;

/// The `<stage>/<kind>/<detail>` signature of one failure span (issue
/// #37): `None` for every span that is not a failure -
///
///   - `run_finished` with a `status` other than `success`,
///   - `ci_completed` with `conclusion == "failure"`,
///   - `verdict` with `overall` of `fail` or `error`,
///   - `action_failed`, `parked`, `rolled_back`, `escaped_defect`,
///   - `empty_run` (issue #177), the empty-run gate's no-commits
///     verdict, signing on its `reason` alone,
///   - `anti_churn` (issue #180), the anti-churn gate's rejected-diff
///     verdict, its detail the class's reason the `note` spells,
///   - `run_denied` (issue #208), the dispatch-time refusal - the
///     mid-queue owner re-validation or the fleet's access check -
///     signing on its stable `reason` code alone,
///   - `diff_size_exceeded` (issue #243), the diff-size guardrail's
///     oversized-changeset verdict, signing on its `reason` alone,
///   - `commit_attribution_violation` (issue #203), the commit
///     authorship policy's reject, signing on its `reason` alone,
///   - `delivery_decode_failure` (issue #175), the worker delivery's
///     over-bound refusal, signing on its `reason` alone.
///
/// The detail is the first of `attrs.error`, `attrs.status`,
/// `attrs.note`, `attrs.reason` that exists, normalised (digits, hashes
/// and paths collapsed, whitespace squeezed, cut - see [`normalize`]) so
/// two errors that differ only in numbers, hashes or paths share the
/// signature. A failure span with none of those attributes signs with an
/// empty detail.
pub fn signature(span: &Span) -> Option<String> {
    let failing = match span.kind.as_str() {
        "run_finished" => span
            .attrs
            .get("status")
            .and_then(Value::as_str)
            .map(|status| status != "success")
            .unwrap_or(false),
        "ci_completed" => span.attrs.get("conclusion").and_then(Value::as_str) == Some("failure"),
        "verdict" => matches!(
            span.attrs.get("overall").and_then(Value::as_str),
            Some("fail") | Some("error")
        ),
        "action_failed" | "parked" | "rolled_back" | "escaped_defect" => true,
        "empty_run" => true,
        "anti_churn" => true,
        // The dispatch-time denial (issue #208): the run was refused
        // before it started, on the reason alone - the same refusal
        // always carries the same signature.
        "run_denied" => true,
        "diff_size_exceeded" => true,
        // The commit-attribution policy's reject (issue #203): the
        // run's commits carry an author nothing approved, on the
        // reason alone.
        "commit_attribution_violation" => true,
        // The worker delivery's refusal (issue #175): the attempt's
        // payload the bound measured over, on the reason alone.
        "delivery_decode_failure" => true,
        // Cross-run attachment access (issue #1720): the failure
        // signature signal, never a shadow observation.
        crate::attachment::ATTACHMENT_ISOLATION_KIND => {
            span.attrs.get("disposition").and_then(Value::as_str) != Some("shadow")
        }
        _ => false,
    };
    if !failing {
        return None;
    }
    // A failed action groups by its cause (issue #4988), not by the word
    // `failed`. Signatures travel to improvement issues, so the cause goes
    // as its hash and its words stay with the run.
    let cause = (span.kind == "action_failed")
        .then(|| span.attrs.get("reason").and_then(Value::as_str))
        .flatten()
        .and_then(crate::failure_cause::cause_line)
        .map(|words| format!("cause {}", signature_hash(&normalize(&words))));
    let detail = span
        .attrs
        .get("error")
        .or_else(|| span.attrs.get("status"))
        .or_else(|| span.attrs.get("note"))
        .or_else(|| span.attrs.get("reason"))
        .and_then(Value::as_str)
        .map(normalize)
        .unwrap_or_default();
    let detail = cause.unwrap_or(detail);
    Some(format!(
        "{}/{}/{}",
        stage_name(span.stage),
        span.kind,
        detail
    ))
}

/// The lowercase stage name a signature's first field carries (the
/// serialised form of [`Stage`]).
fn stage_name(stage: Stage) -> &'static str {
    match stage {
        Stage::Intake => "intake",
        Stage::Plan => "plan",
        Stage::Build => "build",
        Stage::Verify => "verify",
        Stage::Merge => "merge",
        Stage::Release => "release",
        Stage::Deploy => "deploy",
        Stage::Run => "run",
        Stage::Improve => "improve",
    }
}

/// The normalised form of a signature's detail (issue #37): lowercased,
/// every path-like token (containing `/`) replaced by `P`, every run of
/// 8 or more hex characters replaced by `H`, every other run of digits
/// replaced by `N`, whitespace collapsed to single spaces, cut to 120
/// characters. The hex runs run before the digits do, so `d1a5c0b3f00d`
/// stays one `H`; the paths run first, so a path is one `P` whatever its
/// halves look like.
///
/// Two errors that differ only in numbers, hashes or paths normalise to
/// the same detail - the recurrence the analysis reads.
pub fn normalize(detail: &str) -> String {
    let mut out = String::new();
    for (n, token) in detail.to_lowercase().split_whitespace().enumerate() {
        if n > 0 {
            out.push(' ');
        }
        out.push_str(&normalize_token(token));
    }
    let cut: String = out.chars().take(DETAIL_LIMIT).collect();
    cut
}

/// One whitespace-separated token, normalised (see [`normalize`]).
fn normalize_token(token: &str) -> String {
    if token.contains('/') {
        return String::from("P");
    }
    let mut out = String::new();
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if run.chars().count() >= 8 {
            out.push('H');
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for ch in token.chars() {
        if ch.is_ascii_hexdigit() {
            run.push(ch);
        } else {
            flush(&mut run, &mut out);
            out.push(ch);
        }
    }
    flush(&mut run, &mut out);
    // Digits collapse after the hashes: the hex runs are gone already,
    // and an `H` never merges two digit runs.
    let mut digits = String::new();
    let mut in_digits = false;
    for ch in out.chars() {
        if ch.is_ascii_digit() {
            if !in_digits {
                digits.push('N');
                in_digits = true;
            }
        } else {
            digits.push(ch);
            in_digits = false;
        }
    }
    digits
}

/// The FNV-1a 64-bit offset basis (the empty hash).
const FNV1A_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
/// The FNV-1a 64-bit prime.
const FNV1A_PRIME: u64 = 0x0100_0000_01b3;

/// The 16-lowercase-hex FNV-1a 64-bit hash of a signature (issue #37):
/// the `hash` field of a [`SignatureCount`], the dedupe token of an
/// improvement issue's key, and the marker line's payload.
pub fn signature_hash(signature: &str) -> String {
    let mut hash = FNV1A_OFFSET;
    for byte in signature.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV1A_PRIME);
    }
    format!("{hash:016x}")
}

/// The window's failure signatures, counted and ordered (issue #37): one
/// entry per distinct signature, ordered by `count` descending, ties by
/// `signature` ascending, cut to `limit` entries (`limit` 0 gives none).
/// The `items` are the signature's work items in sorted order; the
/// `sample_ids` are the span ids of its at most five newest sample
/// spans, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignatureCount {
    /// The `<stage>/<kind>/<detail>` string.
    pub signature: String,
    /// The 16-hex [`signature_hash`] of the signature.
    pub hash: String,
    /// How often the signature occurred in the window.
    pub count: u64,
    /// The signature's work items (`owner/repo#n`), sorted.
    pub items: Vec<String>,
    /// The span ids of at most [`SAMPLE_LIMIT`] sample spans.
    pub sample_ids: Vec<String>,
}

/// [`top_signatures`] over `spans` (issue #37): the failure spans
/// grouped by signature, the counts, the items and the newest samples.
pub fn top_signatures(spans: &[Span], limit: usize) -> Vec<SignatureCount> {
    if limit == 0 {
        return Vec::new();
    }
    // Group in store order; the sample buffer keeps the last
    // [`SAMPLE_LIMIT`] ids.
    struct Entry {
        count: u64,
        items: BTreeSet<String>,
        samples: Vec<String>,
    }
    let mut entries: BTreeMap<String, Entry> = BTreeMap::new();
    for span in spans {
        let Some(sig) = signature(span) else {
            continue;
        };
        let entry = entries.entry(sig).or_insert(Entry {
            count: 0,
            items: BTreeSet::new(),
            samples: Vec::new(),
        });
        entry.count += 1;
        if let Some(item) = &span.item {
            entry.items.insert(item.to_string());
        }
        entry.samples.push(span.id.clone());
        if entry.samples.len() > SAMPLE_LIMIT {
            entry.samples.remove(0);
        }
    }
    let mut rows: Vec<SignatureCount> = entries
        .into_iter()
        .map(|(sig, entry)| SignatureCount {
            hash: signature_hash(&sig),
            count: entry.count,
            items: entry.items.into_iter().collect(),
            sample_ids: entry.samples,
            signature: sig,
        })
        .collect();
    rows.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.signature.cmp(&b.signature))
    });
    rows.truncate(limit);
    rows
}

/// The signatures of `top` worth an improvement issue (issue #37): every
/// entry with `count >= improve.min_count` whose hash is not one of the
/// still-open improvement issue hashes, cut so `open_hashes.len()` plus
/// the entries kept stays at or below `improve.max_open`. The order
/// follows `top`'s (count, then signature).
pub fn candidates(
    top: &[SignatureCount],
    open_hashes: &[String],
    improve: &Improve,
) -> Vec<SignatureCount> {
    let open: HashSet<&String> = open_hashes.iter().collect();
    let mut out = Vec::new();
    for entry in top {
        if entry.count < improve.min_count {
            continue;
        }
        if open.contains(&entry.hash) {
            continue;
        }
        if open.len() + out.len() >= improve.max_open as usize {
            break;
        }
        out.push(entry.clone());
    }
    out
}

/// The engine analysis's proposal, read out of one JSON object (issue
/// #37): the agent's answer to `factory/prompts/analysis.md`. The field
/// order here is the JSON key order the prompt asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposal {
    /// The proposed issue title, one line.
    pub title: String,
    /// Why this fix would stop the failures, from the signature's
    /// evidence.
    pub hypothesis: String,
    /// One of `test`, `tool`, `prompt`, `prose` - the preference order
    /// the prompt states.
    pub fix_kind: String,
    /// The repository the change belongs to, `owner/name`.
    pub target_repo: String,
    /// The file paths the change would touch (possibly none).
    pub paths: Vec<String>,
    /// The change, concretely.
    pub proposed_change: String,
    /// At least one criterion the verifier can check.
    pub acceptance_criteria: Vec<String>,
}

/// Whether the proposal may become an improvement issue (issue #37):
/// `target_repo` is a factory target, `fix_kind` is one of `test`,
/// `tool`, `prompt`, `prose`, at least one acceptance criterion, and no
/// entry of `paths` matches a frozen path (ADR-0001 D11 - the glob
/// match, `**` any number of segments, `*` one).
pub fn validate_proposal(
    proposal: &Proposal,
    factory: &crate::factory::Factory,
) -> Result<(), String> {
    if factory.target(&proposal.target_repo).is_none() {
        return Err(format!(
            "target_repo {} is not a factory target",
            proposal.target_repo
        ));
    }
    if !matches!(
        proposal.fix_kind.as_str(),
        "test" | "tool" | "prompt" | "prose"
    ) {
        return Err(format!(
            "fix_kind {} is not one of test/tool/prompt/prose",
            proposal.fix_kind
        ));
    }
    if proposal.acceptance_criteria.is_empty() {
        return Err(format!(
            "proposal {} has no acceptance criterion",
            proposal.title
        ));
    }
    if let Some((path, frozen)) = frozen_match(proposal, factory) {
        return Err(format!(
            "path {path} is under the frozen path {frozen} (ADR-0001 D11)"
        ));
    }
    Ok(())
}

/// The first path of `proposal` under a frozen one - the boundary no
/// proposal may cross.
pub fn frozen_path<'a>(
    proposal: &'a Proposal,
    factory: &crate::factory::Factory,
) -> Option<&'a str> {
    frozen_match(proposal, factory).map(|(path, _)| path)
}

/// A frozen path of `proposal` and the rule it is under. The paths are a
/// model's words, so the match errs toward refusing: case, spaces,
/// backticks, backslashes and a line number do not count, nor does what
/// stands before the frozen part. A wildcard, and a folder that holds a
/// frozen file, are refused too.
fn frozen_match<'a, 'f>(
    proposal: &'a Proposal,
    factory: &'f crate::factory::Factory,
) -> Option<(&'a str, &'f str)> {
    proposal.paths.iter().find_map(|path| {
        let named = named(path);
        let wild = named.iter().any(|part| part.contains(['*', '?', '{', '[']));
        let frozen = factory.frozen.paths.iter().find(|frozen| {
            let rule = frozen.to_lowercase();
            wild || (0..named.len()).any(|from| {
                let tail = named[from..].join("/");
                glob_match(&rule, &tail) || rule.starts_with(&format!("{tail}/"))
            })
        })?;
        Some((path.as_str(), frozen.as_str()))
    })
}

/// The segments of the file a proposal's words name, in lower case.
fn named(path: &str) -> Vec<String> {
    let plain = path.replace(['`', '"', '\''], "").replace('\\', "/");
    let plain = plain.to_lowercase();
    let mut plain = plain.trim();
    // What follows the file is not part of its name: `file (edit)`,
    // `file#L12`, `file:12`, `file:12-20`.
    for mark in [" (", "#l"] {
        if let Some((file, _)) = plain.split_once(mark) {
            plain = file;
        }
    }
    while let Some((file, line)) = plain.rsplit_once(':') {
        let numbers = |c: char| c.is_ascii_digit() || c == '-';
        if line.is_empty() || !line.chars().all(numbers) {
            break;
        }
        plain = file;
    }
    let mut named: Vec<String> = Vec::new();
    for part in plain.split('/') {
        match part.trim() {
            "" | "." => {}
            ".." => {
                named.pop();
            }
            part => named.push(part.to_string()),
        }
    }
    named
}

/// The fact that a proposal was stopped at the boundary (matrix W84): a
/// fleet span with the target repository, the title and the path.
pub fn proposal_blocked_span(
    proposal: &Proposal,
    path: &str,
    now: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("repo".into(), Value::from(proposal.target_repo.clone()));
    attrs.insert(
        "title".into(),
        Value::from(crate::redact::redact(&proposal.title)),
    );
    attrs.insert("path".into(), Value::from(crate::redact::redact(path)));
    let kind = crate::dashboard::PROPOSAL_BLOCKED;
    Span::new(
        crate::span::span_id("spiral", &format!("{kind}:{now}:{}", proposal.title)),
        now.to_string(),
        None,
        None,
        Stage::Improve,
        kind,
        "spiral",
        factory_version,
        attrs,
    )
}

/// The improvement issue's body (issue #37): the `## Context` section
/// (the signature, its count and hypothesis), `## Scope` (the proposed
/// change), `## Acceptance criteria` as a task list, and the marker line
/// [`marker_hash`] reads back as the final line.
pub fn proposal_issue_body(proposal: &Proposal, counted: &SignatureCount) -> String {
    let items = if counted.items.is_empty() {
        String::from("(none)")
    } else {
        counted.items.join(", ")
    };
    let mut body = String::new();
    let _ = writeln!(
        body,
        "## Context\n\nRecurring failure signature: `{sig}` (hash `{hash}`, {count} occurrence(s) in the analysis window).\n\nWork items: {items}\n\nHypothesis: {hypothesis}\n",
        sig = counted.signature,
        hash = counted.hash,
        count = counted.count,
        items = items,
        hypothesis = proposal.hypothesis
    );
    let paths = if proposal.paths.is_empty() {
        String::from("(no paths)")
    } else {
        proposal.paths.join(", ")
    };
    let _ = writeln!(
        body,
        "## Scope\n\n- Target repo: {}\n- Fix kind: {}\n- Paths: {}\n\n{}",
        proposal.target_repo, proposal.fix_kind, paths, proposal.proposed_change
    );
    let _ = writeln!(body, "\n## Acceptance criteria\n");
    for criterion in &proposal.acceptance_criteria {
        let _ = writeln!(body, "- [ ] {criterion}");
    }
    let _ = write!(body, "\n{}{}{}", MARKER_PREFIX, counted.hash, MARKER_SUFFIX);
    body
}

/// The signature hash of an improvement issue body (issue #37): the
/// payload of its last marker line of the shape
/// `<!-- spiral:signature:<hash> -->`, as 16 lowercase hex characters;
/// `None` when no line of that shape carries one.
pub fn marker_hash(body: &str) -> Option<String> {
    let mut found = None;
    for line in body.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix(MARKER_PREFIX) else {
            continue;
        };
        let Some(end) = rest.rfind("-->") else {
            continue;
        };
        let hash = rest[..end].trim();
        if is_hex_id(hash) {
            found = Some(hash.to_string());
        }
    }
    found
}

/// `factory/prompts/analysis.md` rendered for one candidate (issue #37):
/// `{{signature}}`, `{{count}}`, `{{samples}}` (the sample spans, up
/// to [`SAMPLE_LIMIT`], attributes cut to [`SAMPLE_ATTR_LIMIT`]
/// characters each, one JSON array) and `{{targets}}` (the factory's
/// target repositories, one JSON array). Placeholders absent from the
/// template leave no trace; unknown placeholders are left alone.
pub fn render_analysis_prompt(
    template: &str,
    signature_text: &str,
    count: u64,
    samples: &[Span],
    targets: &[String],
) -> String {
    template
        .replace(
            "{{signature}}",
            &crate::redact::redact_diagnostic(signature_text),
        )
        .replace("{{count}}", &count.to_string())
        .replace("{{samples}}", &samples_json(samples))
        .replace("{{targets}}", &targets_json(targets))
}

/// The samples as one JSON array (issue #37): each span a compact
/// object, its `attrs` values cut to [`SAMPLE_ATTR_LIMIT`] characters.
fn samples_json(samples: &[Span]) -> String {
    let value: Vec<Value> = samples.iter().map(sample_json).collect();
    serde_json::to_string(&value).unwrap_or_else(|_| String::from("[]"))
}

/// The targets as one JSON array (issue #37).
fn targets_json(targets: &[String]) -> String {
    serde_json::to_string(targets).unwrap_or_else(|_| String::from("[]"))
}

/// One span as the prompt's compact sample object (issue #37), its
/// `attrs` values cut to [`SAMPLE_ATTR_LIMIT`] characters each.
fn sample_json(span: &Span) -> Value {
    // Span attributes and kinds can carry raw failure logs: run them
    // through the shared span redactor (same routine as the store write
    // and prompt builders) before embedding them in the prompt (#5633).
    let clean = crate::redact::redact_span(span);
    let mut attrs = Map::new();
    for (key, value) in &clean.attrs {
        attrs.insert(key.clone(), cut_value(value));
    }
    json!({
        "id": span.id,
        "ts": span.ts,
        "item": span.item,
        "run": span.run,
        "stage": stage_name(span.stage),
        "kind": clean.kind,
        "source": span.source,
        "factory": span.factory,
        "attrs": attrs,
    })
}

/// One attribute value cut to [`SAMPLE_ATTR_LIMIT`] characters (issue
/// #37): a string cut in place, a nested array or object kept unless its
/// rendering is over the limit, when it is replaced by the cut rendering.
fn cut_value(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(cut(text)),
        Value::Array(_) | Value::Object(_) => {
            let rendered = serde_json::to_string(value).unwrap_or_default();
            if rendered.chars().count() > SAMPLE_ATTR_LIMIT {
                Value::String(cut(&rendered))
            } else {
                value.clone()
            }
        }
        _ => value.clone(),
    }
}

/// The first `SAMPLE_ATTR_LIMIT` characters of `text`.
fn cut(text: &str) -> String {
    text.chars().take(SAMPLE_ATTR_LIMIT).collect()
}

/// The counts of one analysis pass (issue #37), as the `analysis_run`
/// span's `attrs` carry them - flat, in the report order.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct AnalysisCounts {
    /// The window's work items.
    pub items: usize,
    /// The window's spans.
    pub spans: usize,
    /// The distinct signatures in the window.
    pub signatures: usize,
    /// The candidates the selection kept.
    pub candidates: usize,
    /// Issues the executor opened (mode on).
    pub opened: u64,
    /// Issues the executor shadowed (mode shadow).
    pub shadow: u64,
    /// Issue effects that failed.
    pub failed: u64,
    /// Agent answers that could not be read or parsed.
    pub unusable: usize,
    /// Proposals that parsed but failed validation.
    pub rejected: usize,
    /// True when the pass was a dry run (no effect, no span).
    pub dry_run: bool,
}

/// The `analysis_run` span of one analysis pass (issue #37): kind
/// [`ANALYSIS_RUN`], stage `improve`, source `spiral`, no item - a fleet
/// span - and the [`AnalysisCounts`] flattened into `attrs`. The id is
/// unique per pass moment, so an explicit second run appends.
pub fn analysis_run_span(counts: &AnalysisCounts, now: &str, factory_version: &str) -> Span {
    let value = serde_json::to_value(counts).unwrap_or_default();
    let mut attrs = Map::new();
    if let Some(object) = value.as_object() {
        attrs.extend(object.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    Span::new(
        crate::span::span_id("spiral", &format!("{ANALYSIS_RUN}:{now}")),
        now.to_string(),
        None,
        None,
        Stage::Improve,
        ANALYSIS_RUN,
        "spiral",
        factory_version,
        attrs,
    )
}

/// Whether an analysis pass is due (issue #37): `spiral run` starts the
/// analysis at most once per `every_hours`, read from the newest
/// [`ANALYSIS_RUN`] span of `spans` - the pass is due when there is none,
/// or when `now` sits `every_hours` hours or more after it. An unreadable
/// `now` disarms the throttle (never due): a broken clock must not start
/// a loop that cannot place when it last ran.
pub fn analysis_due(spans: &[Span], now: &str, every_hours: u64) -> bool {
    let Some(now_e) = ts_key(now).map(crate::release::epoch_seconds) else {
        return false;
    };
    let every = i64::try_from(every_hours).unwrap_or(i64::MAX / 3_600) * 3_600;
    let last = spans
        .iter()
        .filter(|span| span.kind == ANALYSIS_RUN)
        .filter_map(|span| span.ts_key().map(crate::release::epoch_seconds))
        .max();
    match last {
        Some(last) => now_e.checked_sub(last).is_some_and(|age| age >= every),
        None => true,
    }
}

/// The spans of the last `window_items` work items (issue #37): an
/// item's recency is the newest ts of its own spans; every span of a
/// selected item is kept, in the input order. Spans that belong to no
/// item - the fleet file's - are not selectable and not kept: the
/// window is the spans of the last items, the same shape the metrics
/// The chronological sort key [`Span::ts_key`] hands out, named so the
/// window's ranking tables stay readable.
type TsKey = (u64, u64, u64, u64, u64, u64, u64);

/// The spans of the last `window_items` work items (issue #37): an
/// item's recency is the newest ts of its own spans; every span of a
/// selected item is kept, in the input order. Spans that belong to no
/// item - the fleet file's - are not selectable and not kept: the
/// window is the spans of the last items, the same shape the metrics
/// window reads (issue #36). `window_items` 0 gives none.
pub fn window_spans(spans: &[Span], window_items: usize) -> Vec<Span> {
    if window_items == 0 {
        return Vec::new();
    }
    // The newest ts per item label.
    let mut latest: BTreeMap<String, Option<TsKey>> = BTreeMap::new();
    for span in spans {
        let Some(item) = &span.item else {
            continue;
        };
        let entry = latest.entry(item.to_string()).or_insert(None);
        if let Some(key) = span.ts_key() {
            if entry.map(|seen| key > seen).unwrap_or(true) {
                *entry = Some(key);
            }
        }
    }
    let mut ranked: Vec<(TsKey, String)> = latest
        .into_iter()
        .filter_map(|(item, ts)| ts.map(|key| (key, item)))
        .collect();
    // Newest item first; ties by item label for a stable order.
    ranked
        .sort_by(|(a_ts, a_item), (b_ts, b_item)| b_ts.cmp(a_ts).then_with(|| a_item.cmp(b_item)));
    let selected: HashSet<String> = ranked
        .into_iter()
        .take(window_items)
        .map(|(_, item)| item)
        .collect();
    spans
        .iter()
        .filter(|span| {
            span.item
                .as_ref()
                .is_some_and(|item| selected.contains(&item.to_string()))
        })
        .cloned()
        .collect()
}
