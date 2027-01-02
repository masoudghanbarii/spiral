//! spiral_core::ingest_daemon - daemon records into spans (ADR-0001 F3,
//! issue #13). The issue-agent daemon writes one JSON object per line to
//! `logs/daemon.jsonl` (rotated to `daemon.jsonl.1`) and keeps run history
//! in `state/ledger.json`; this module is the pure record → [`Span`]
//! conversion. The file side (byte-offset cursors, missing files) lives in
//! `spiral_store::ingest` (ADR-0001 D2) - nothing here touches a file.
//!
//! Field routing: `ts` → `ts`, `kind` → `kind`, `repo` + `issue` →
//! `item`, `run_id` → `run`; `attrs` holds every other field unchanged -
//! a field that was not routed (a lone `repo`, an unusable `run_id`)
//! stays in `attrs`, so nothing is lost. The keys `url`, `secret`,
//! `token` and `hook_secret` are dropped at any nesting depth
//! (ADR-0001 D12: spiral never stores tokens; daemon records carry them
//! only to hand them to smee, not to remember them). String values also
//! pass through [`crate::redaction::redact_secrets`], which blanks inline
//! credential assignments without crossing line breaks after an empty
//! label (issue #5940).
//!
//! Stages (ADR-0001 D4): the daemon's own run-lifecycle kinds, plus the
//! in-run discrete-action record `action_failed` (issue #151), are
//! `build`; every other kind, including kinds this code does not know,
//! is `intake`.
//!
//! Failure shapes: `daemon_line_to_span` rejects a non-object line, a
//! record without a usable `kind`, and a record without a usable
//! timestamp (strict - a corrupt log line is a typed error the store
//! counts). `ledger_run_to_span` never errors: a row that cannot become
//! a span returns `None`, and a row with a malformed item ref degrades
//! to `item: None` with the raw keys kept in `attrs`.

use crate::attribution::{self, Attribution};
use crate::cost::COST_SCOPE_WORKSPACE;
use crate::lifecycle::to_epoch;
use crate::span::{span_id, validate_ts, ItemRef, Span, SpanError, Stage};
use crate::untrusted;
use serde_json::{Map, Value};
use std::collections::BTreeSet;

/// Source label of every daemon-record span (ADR-0001 D3).
pub const DAEMON_SOURCE: &str = "daemon";

/// The span kind of every ledger row (ADR-0001 F3).
pub const LEDGER_KIND: &str = "ledger_run";

/// The daemon kinds that are pipeline `build` records; everything else is
/// `intake` (ADR-0001 F3). `action_failed` (issue #151) is the in-run,
/// discrete-agent-action record (file edit, command, tool call): by
/// construction it is a build-stage event - it is emitted inside a run and
/// carries that run's number - so it is classified `build`, not `intake`.
/// `credential_resolved` and `credential_divergence_warning` (issue
/// #357) join the list on the same rule: both are emitted inside a run,
/// carry that run's number, and record what the run's credential
/// resolved to - build-stage records, never intake.
const BUILD_KINDS: [&str; 8] = [
    "run_started",
    "model_retry",
    "agent_exit",
    "run_finished",
    "run_elapsed_warning",
    "action_failed",
    "credential_resolved",
    "credential_divergence_warning",
];

/// Keys never copied into `attrs`, at any nesting depth (ADR-0001 D12).
const REDACTED_KEYS: [&str; 4] = ["url", "secret", "token", "hook_secret"];

/// One daemon JSONL record → one span, or `Ok(None)` for a blank line
/// (padding, not a record). Every other malformed input is a typed
/// [`SpanError`]: not JSON, not an object, no usable `kind`, no usable
/// `ts`, or a `repo`/`issue` pair that does not parse as an item -
/// the ingest pass counts these as parse errors and carries on
/// (ADR-0001 F3). `factory_version` goes to the span's `factory` field.
pub fn daemon_line_to_span(
    raw_line: &str,
    factory_version: &str,
    environment: Option<&str>,
) -> Result<Option<Span>, SpanError> {
    if raw_line.trim().is_empty() {
        return Ok(None);
    }
    let record: Value =
        serde_json::from_str(raw_line).map_err(|e| SpanError::Line(e.to_string()))?;
    let obj = record
        .as_object()
        .ok_or_else(|| SpanError::Line("record is not a JSON object".into()))?;
    let kind = match obj.get("kind") {
        Some(Value::String(kind)) if !kind.is_empty() => kind.clone(),
        _ => return Err(SpanError::Line("record has no usable kind".into())),
    };
    let ts = normalise_ts(obj.get("ts"))?;
    let (item, item_routed) = build_item(obj)?;
    let (run, run_routed) = build_run(obj);

    // Fetch enrichment (issue #1965): extract requested URLs from tool
    // calls BEFORE redaction, storing them distinctly from response URLs.
    let mut requested_urls = Vec::new();
    if let Some(tool_calls) = obj.get("metadata").and_then(|m| m.get("toolCalls")) {
        if let Some(calls) = tool_calls.as_array() {
            for call in calls {
                if let Some(tool_name) = call.get("tool").and_then(Value::as_str) {
                    if tool_name == "fetch" {
                        if let Some(input) = call.get("input") {
                            let urls = crate::fetch_enrichment::extract_requested_urls(input);
                            requested_urls.extend(urls);
                        }
                    }
                }
            }
        }
    }

    let mut attrs = Map::new();
    for (key, value) in obj {
        if key == "ts" || key == "kind" {
            continue;
        }
        if item_routed && (key == "repo" || key == "issue") {
            continue;
        }
        if run_routed && key == "run_id" {
            continue;
        }
        if REDACTED_KEYS.contains(&key.as_str()) {
            continue;
        }
        attrs.insert(key.clone(), redact_value(value));
    }
    if !requested_urls.is_empty() {
        attrs.insert(
            "requested_urls".into(),
            Value::Array(requested_urls.into_iter().map(Value::String).collect()),
        );
    }
    // The model snapshot (issue #256), derived exactly the way the
    // runner derives it: a run record always declares the resolved
    // chain entry its first attempt used (`chain[0]`, `""` = the
    // default-model entry) and names where it came from. Whichever
    // runner produced the line, the fold and every reader read the
    // same snapshot fields off it.
    if kind == "run_started" && !attrs.contains_key("model") {
        let resolved = attrs
            .get("models")
            .and_then(Value::as_array)
            .and_then(|chain| chain.first())
            .and_then(Value::as_str)
            .unwrap_or("");
        attrs.insert("model".into(), Value::String(resolved.to_string()));
        attrs.insert(
            "model_source".into(),
            Value::String(crate::runner::MODEL_SOURCE_FACTORY_CHAIN.into()),
        );
    }
    let stage = if BUILD_KINDS.contains(&kind.as_str()) {
        Stage::Build
    } else {
        Stage::Intake
    };
    // `notify_only … action: closed` is the daemon's no-agent lifecycle
    // record for an issue that closed outside a run (e.g. auto-closed by
    // its linked PR merging). It is the terminal transition the state
    // fold needs (issue #90, "eternal Building"): the line becomes an
    // `issue_closed` span with a distinct id, so the retroactive cursor
    // re-read (schema 2) appends it exactly once - the unsuffixed id the
    // old pass could have stored is never re-emitted.
    let (kind, id) = if kind == "notify_only"
        && attrs.get("action").and_then(Value::as_str) == Some("closed")
        && item.is_some()
    {
        (
            "issue_closed".to_string(),
            span_id(DAEMON_SOURCE, &format!("{raw_line}\u{1}issue_closed")),
        )
    } else {
        (kind, span_id(DAEMON_SOURCE, raw_line))
    };
    let mut span = Span::new(
        id,
        ts,
        item.clone(),
        run,
        stage,
        kind,
        DAEMON_SOURCE,
        factory_version,
        attrs,
    );
    span.environment = environment.map(|s| s.to_string());
    Ok(Some(attributed(
        span,
        &attribution::from_record(obj, item.as_ref()),
    )))
}

/// The attribution of issue #106 applied to a finished span, once, in
/// one place - daemon log records and ledger rows arrive here.
fn attributed(mut span: Span, attribution: &Attribution) -> Span {
    attribution.apply_to(&mut span);
    // Issue #5208: the record came from outside this process. Redacted
    // before cleaning, because removing a control character can glue a
    // word onto a token; redacted again after it, because a control
    // character can split one.
    crate::redact::redact_span_in_place(&mut span);
    let mut cleaned = untrusted::clean_attrs(&mut span.attrs);
    let fields = [
        &mut span.source_identity,
        &mut span.source_label,
        &mut span.creator_identity,
        &mut span.origin_ticket,
        &mut span.cost_scope,
        &mut span.created_by_automation,
    ];
    for field in fields.into_iter().flatten().chain([&mut span.kind]) {
        let clean = untrusted::display_safe(field);
        cleaned |= clean != *field;
        *field = clean;
    }
    if cleaned {
        span.attrs
            .insert(untrusted::POLICY_ATTR.into(), untrusted::POLICY.into());
    }
    // Issue #304: the last stop before either conversion returns. The
    // attribution labels exist (so they are scrubbed too) and both ids
    // were committed above from the raw records, so the free-form
    // fields can now be redacted without moving a span's identity;
    // running it again (as the store does) is a no-op.
    crate::redact::redact_span_in_place(&mut span);
    span
}

/// One `state/ledger.json` run row → one span, or `None` when the row
/// cannot become one: not an object, or no usable timestamp - `ts_epoch`
/// (epoch seconds) first, then the `ts` string (ADR-0001 F3). Kind
/// [`LEDGER_KIND`], stage `build`, source [`DAEMON_SOURCE`]. The id comes
/// from the canonical JSON of the row (object keys sorted), so a row
/// re-recorded with the same content maps to the same span id and the
/// store drops the duplicate (ADR-0001 D4).
pub fn ledger_run_to_span(
    run_object: &Value,
    factory_version: &str,
    environment: Option<&str>,
) -> Option<Span> {
    let obj = run_object.as_object()?;
    let ts_key = if usable_epoch(obj.get("ts_epoch")) {
        "ts_epoch"
    } else if usable_epoch(obj.get("ts")) {
        "ts"
    } else {
        return None;
    };
    let ts = normalise_ts(obj.get(ts_key)).ok()?;
    // A malformed repo/issue pair never fails a whole ledger row: the
    // rest of the record is fine, so the item degrades to None and the
    // raw keys stay in attrs.
    let (item, item_routed) = build_item(obj).unwrap_or((None, false));
    let (run, run_routed) = build_run(obj);
    let mut attrs = Map::new();
    for (key, value) in obj {
        if key == ts_key || (item_routed && (key == "repo" || key == "issue")) {
            continue;
        }
        if run_routed && key == "run_id" {
            continue;
        }
        if REDACTED_KEYS.contains(&key.as_str()) {
            continue;
        }
        attrs.insert(key.clone(), redact_value(value));
    }
    let id = span_id(DAEMON_SOURCE, &canonical_json(run_object));
    let mut span = Span::new(
        id,
        ts,
        item.clone(),
        run,
        Stage::Build,
        LEDGER_KIND,
        DAEMON_SOURCE,
        factory_version,
        attrs,
    );
    span.environment = environment.map(|s| s.to_string());
    // The ledger row is the run record (issue #106): it declares the
    // scope its usage costs are accounted at - the row's `cost_scope`
    // when the daemon spells one, the `workspace` default otherwise.
    // The row's own `usage_cost` figure stays in `attrs`, where the
    // cost queries read it; `cost_scope` becomes a first-class field.
    span.cost_scope = Some(cost_scope_of_row(obj).to_string());
    Some(attributed(
        span,
        &attribution::from_record(obj, item.as_ref()),
    ))
}

/// The `cost_scope` a ledger row spells (issue #106): any non-empty
/// string the row carries, `workspace` - the run-record default -
/// otherwise. Unreadable values keep records consistent, never invent
/// an `item` scope a row did not declare.
fn cost_scope_of_row(obj: &Map<String, Value>) -> &str {
    match obj.get("cost_scope") {
        Some(Value::String(scope)) if !scope.trim().is_empty() => scope.trim(),
        _ => COST_SCOPE_WORKSPACE,
    }
}

/// Canonical compact JSON of a value: object keys sorted (serde_json's
/// `preserve_order` keeps insertion order, which must not leak into an
/// identity), arrays in order, scalars verbatim. Deterministic across
/// runs, which is what the ledger-row id needs.
fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: BTreeSet<&String> = BTreeSet::new();
            for key in map.keys() {
                keys.insert(key);
            }
            let mut out = String::from("{");
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(
                    &serde_json::to_string(*key).expect("string serialisation is infallible"),
                );
                out.push(':');
                out.push_str(&canonical_json(
                    map.get(*key).expect("key comes from this same map"),
                ));
            }
            out.push('}');
            out
        }
        Value::Array(items) => {
            let mut out = String::from("[");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json(item));
            }
            out.push(']');
            out
        }
        other => serde_json::to_string(other).expect("scalar serialisation is infallible"),
    }
}

/// Drop the redacted keys at any nesting depth and run string values
/// through [`crate::redaction::redact_secrets`]; everything else passes
/// through unchanged (ADR-0001 D12).
fn redact_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                if REDACTED_KEYS.contains(&key.as_str()) {
                    continue;
                }
                out.insert(key.clone(), redact_value(item));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_value).collect()),
        Value::String(text) => Value::String(crate::redaction::redact_secrets(text)),
        other => other.clone(),
    }
}

/// The record's `ts` normalised to RFC 3339 UTC with a `Z` suffix. A
/// timestamp that already validates keeps its digits (only the UTC
/// suffix is rewritten, so `+00:00` input round-trips exactly); anything
/// else goes through the epoch conversion. Missing or unusable input is
/// a typed [`SpanError::BadTs`]/[`SpanError::Line`].
fn normalise_ts(raw: Option<&Value>) -> Result<String, SpanError> {
    let raw = match raw {
        Some(value) => value,
        None => return Err(bad_ts("(missing)", "record has no ts field")),
    };
    if let Value::String(text) = raw {
        if validate_ts(text).is_ok() {
            if text.ends_with('Z') {
                return Ok(text.clone());
            }
            // validate_ts admits only `Z` and the `±00:00` spellings
            // after the seconds, so the suffix is exactly 6 characters.
            return Ok(format!("{}Z", &text[..text.len() - 6]));
        }
    }
    match to_epoch(raw) {
        Some(epoch) => format_epoch_utc(epoch),
        None => Err(bad_ts(&raw.to_string(), "not a usable timestamp")),
    }
}

fn bad_ts(text: &str, reason: &str) -> SpanError {
    SpanError::BadTs {
        text: text.into(),
        reason: reason.into(),
    }
}

/// Epoch seconds → `YYYY-MM-DDTHH:MM:SS[.frac]Z` (UTC). Years outside
/// `0000..=9999` are rejected: the span schema is a 4-digit-date format.
/// The fractional digits come from the shortest round-trip text of the
/// epoch - the same spelling the daemon wrote - not from a padded
/// conversion, so `1796769875.7210948` keeps `.7210948` exactly.
fn format_epoch_utc(epoch: f64) -> Result<String, SpanError> {
    let secs = epoch.floor() as i64;
    let days = secs.div_euclid(86_400);
    let (y, mo, d) = civil_from_days(days);
    if !(0..=9999).contains(&y) {
        return Err(bad_ts(
            &epoch.to_string(),
            "year out of the 0000..=9999 span-schema range",
        ));
    }
    let rem = secs.rem_euclid(86_400);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let mut out = format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}");
    if let Some(frac) = format!("{epoch}").split('.').nth(1) {
        let digits: String = frac.chars().take(9).collect();
        let digits = digits.trim_end_matches('0');
        if !digits.is_empty() {
            out.push('.');
            out.push_str(digits);
        }
    }
    out.push('Z');
    Ok(out)
}

/// Days since 1970-01-01 → civil (year, month, day) - Howard Hinnant's
/// algorithm, the same date math `lifecycle::iso` uses.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = ((mp + 2) % 12 + 1) as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Is this value a timestamp `to_epoch` can read? (The default only
/// applies when the other spelling cannot be read at all.)
fn usable_epoch(raw: Option<&Value>) -> bool {
    matches!(raw, Some(value) if to_epoch(value).is_some())
}

/// `item` from `repo` and `issue`: present and usable together → the
/// parsed item ref (routed out of attrs); anything short of that →
/// `None`, keys left in attrs. A pair that is present-but-unparseable is
/// a [`SpanError::BadItem`] (strict for log lines; see the module docs).
fn build_item(obj: &Map<String, Value>) -> Result<(Option<ItemRef>, bool), SpanError> {
    match (repo_of(obj), issue_of(obj)) {
        (Some(repo), Some(issue)) => {
            let item = ItemRef::parse(&format!("{repo}#{issue}"))?;
            Ok((Some(item), true))
        }
        _ => Ok((None, false)),
    }
}

/// `run` from `run_id`: a u64 number (or a numeric string) → Some, else
/// None with the key left in attrs (ADR-0001 F3: lossless).
fn build_run(obj: &Map<String, Value>) -> (Option<u64>, bool) {
    match obj.get("run_id") {
        Some(Value::Number(n)) => match n.as_u64() {
            Some(run) => (Some(run), true),
            None => (None, false),
        },
        Some(Value::String(text)) => match text.trim().parse::<u64>() {
            Ok(run) => (Some(run), true),
            Err(_) => (None, false),
        },
        _ => (None, false),
    }
}

/// The record's `repo`: a non-empty string.
fn repo_of(obj: &Map<String, Value>) -> Option<&str> {
    match obj.get("repo") {
        Some(Value::String(repo)) if !repo.is_empty() => Some(repo),
        _ => None,
    }
}

/// The record's `issue`: a u64 number, or a numeric string.
fn issue_of(obj: &Map<String, Value>) -> Option<u64> {
    match obj.get("issue") {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(text)) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;

    /// Issue #5208: a hostile record ships cleaned and marked; a clean
    /// path with a space and an apostrophe ships unchanged and unmarked.
    #[test]
    fn a_hostile_record_is_cleaned_at_ingest() -> Result<(), SpanError> {
        let span_of = |worktree: &str, status: &str| {
            let line = json!({
                "ts": "2026-12-12T21:06:24+00:00",
                "kind": "run_failed",
                "repo": "o/r",
                "issue": 5,
                "worktree": worktree,
                "host": "box\u{1b}[2K",
                "status": status,
                "detail": {"lines": ["a\u{202e}\u{200e}\u{200f}\u{061c}b\u{7}"]},
            })
            .to_string();
            daemon_line_to_span(&line, "test", None)?
                .ok_or_else(|| SpanError::Line("no span".into()))
        };
        let hostile = span_of("wt\nforged", "\u{1b}[31mok\u{1b}[0m\rdone")?;
        assert!(!hostile.attrs.contains_key("worktree"));
        assert!(!hostile.attrs.contains_key("host"));
        assert_eq!(hostile.attrs["status"], "okdone");
        assert_eq!(hostile.attrs["detail"]["lines"][0], "ab");
        assert_eq!(hostile.attrs[untrusted::POLICY_ATTR], untrusted::POLICY);

        let path = "/Users/a b/it's here";
        let line = json!({
            "ts": "2026-12-12T21:06:24+00:00",
            "kind": "run_failed",
            "repo": "o/r",
            "issue": 5,
            "worktree": path,
        })
        .to_string();
        let clean = daemon_line_to_span(&line, "test", None)?
            .ok_or_else(|| SpanError::Line("no span".into()))?;
        assert_eq!(clean.attrs["worktree"], path);
        assert!(!clean.attrs.contains_key(untrusted::POLICY_ATTR));
        Ok(())
    }

    /// Issue #5208: a token is redacted whether a control character
    /// keeps it apart from a word or splits it.
    #[test]
    fn a_control_character_never_hides_a_token() -> Result<(), SpanError> {
        let token = "sk-Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6";
        let (head, tail) = token.split_at(10);
        let line = json!({
            "ts": "2026-12-12T21:06:24+00:00",
            "kind": "run_failed",
            "repo": "o/r",
            "issue": 5,
            "glued": format!("done\r{token}"),
            "split": format!("{head}\u{7}{tail}"),
        })
        .to_string();
        let span = daemon_line_to_span(&line, "test", None)?
            .ok_or_else(|| SpanError::Line("no span".into()))?;
        assert_eq!(
            span.attrs["glued"],
            format!("done{}", crate::redact::REDACTED)
        );
        assert_eq!(span.attrs["split"], crate::redact::REDACTED);
        Ok(())
    }

    /// Issue #304: free-form prose in the record's attrs carries a
    /// secret-shaped token - the returned span ships it as the
    /// placeholder, the id (computed from the raw line before
    /// redaction) stays byte-identical and clean attribution labels
    /// pass through.
    #[test]
    fn a_record_with_a_secret_ships_it_redacted() {
        use crate::redact::REDACTED;

        let line = json!({
            "ts": "2026-12-12T21:06:24+00:00",
            "kind": "run_failed",
            "repo": "masoudghanbarii/NyxProtocol",
            "issue": 50,
            "log_excerpt": "auth refused for sk-Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6",
            "sender": {"login": "ci-bot", "id": 42, "type": "Bot"},
        })
        .to_string();
        let span = match daemon_line_to_span(&line, "test", None) {
            Ok(Some(span)) => span,
            _ => panic!("the record must become a span"),
        };
        let excerpt = span
            .attrs
            .get("log_excerpt")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(excerpt.contains(REDACTED), "the excerpt: {excerpt:?}");
        assert!(
            !excerpt.contains("Q1w2E3r4T5y6"),
            "the excerpt: {excerpt:?}"
        );
        assert_eq!(
            span.source_label.as_deref(),
            Some("ci-bot"),
            "clean labels pass through"
        );
        assert_eq!(span.id, span_id(DAEMON_SOURCE, &line), "the id is stable");
    }

    /// A `notify_only` close line becomes an `issue_closed` span (issue
    /// #90): kind folded, item routed, id distinct from the unsuffixed
    /// id the pre-#90 pass could have stored.
    #[test]
    fn notify_only_close_becomes_issue_closed_span() {
        let line = json!({
            "ts": "2026-12-12T21:06:24+00:00",
            "kind": "notify_only",
            "repo": "masoudghanbarii/NyxProtocol",
            "issue": 50,
            "action": "closed"
        })
        .to_string();
        let span = daemon_line_to_span(&line, "test", None)
            .expect("parses")
            .expect("becomes a span");
        assert_eq!(span.kind, "issue_closed");
        let item = span.item.expect("item routed");
        assert_eq!(item.owner, "masoudghanbarii");
        assert_eq!(item.repo, "NyxProtocol");
        assert_eq!(item.issue, 50);
        let bare = span_id(DAEMON_SOURCE, &line);
        assert_ne!(span.id, bare, "suffixed id must differ");
    }

    /// A plain lifecycle line keeps its kind and the unsuffixed id.
    #[test]
    fn other_kinds_keep_their_kind_and_bare_id() {
        let line = json!({
            "ts": "2026-12-12T21:06:23+00:00",
            "kind": "queued",
            "repo": "masoudghanbarii/NyxProtocol",
            "issue": 50,
            "action": "created"
        })
        .to_string();
        let span = daemon_line_to_span(&line, "test", None)
            .expect("parses")
            .expect("becomes a span");
        assert_eq!(span.kind, "queued");
        assert_eq!(span.id, span_id(DAEMON_SOURCE, &line));
    }

    /// A record whose sender carries an id attributes the span: the
    /// stable `github-<kind>-<id>` identity, the login as the label, the
    /// event's author as the creator and the routed item as the origin
    /// ticket (issue #106).
    #[test]
    fn a_record_with_a_sender_attributes_the_span() {
        let line = json!({
            "ts": "2026-12-12T21:06:24+00:00",
            "kind": "queued",
            "repo": "masoudghanbarii/NyxProtocol",
            "issue": 50,
            "action": "created",
            "sender": {"login": "ci-bot", "id": 42, "type": "Bot"},
            "issue_user": "someone"
        })
        .to_string();
        let span = daemon_line_to_span(&line, "test", None)
            .expect("parses")
            .expect("becomes a span");
        assert_eq!(span.source_identity.as_deref(), Some("github-bot-42"));
        assert_eq!(span.source_label.as_deref(), Some("ci-bot"));
        assert_eq!(
            span.origin_ticket.as_deref(),
            Some("masoudghanbarii/NyxProtocol#50"),
            "the routed item is the origin ticket"
        );
        // The id does not move when attribution arrives: the span id
        // hashes the raw record, so re-ingesting the same line still
        // dedupes to one span.
        assert_eq!(span.id, span_id(DAEMON_SOURCE, &line));
    }

    /// A record without a sender - the legacy shape - produces exactly
    /// the same span shape as before #106: no attribution fields, and
    /// the id unchanged (issue #106: graceful legacy records).
    #[test]
    fn a_record_without_a_sender_has_no_attribution() {
        let line = json!({
            "ts": "2026-12-12T21:06:24+00:00",
            "kind": "queued",
            "repo": "masoudghanbarii/NyxProtocol",
            "issue": 50,
            "action": "created"
        })
        .to_string();
        let span = daemon_line_to_span(&line, "test", None)
            .expect("parses")
            .expect("becomes a span");
        assert!(span.source_identity.is_none());
        assert!(span.source_label.is_none());
        assert!(span.creator_identity.is_none());
        // issue #106: the routed item is still the origin ticket - the
        // one attribution a legacy record carries.
        assert_eq!(
            span.origin_ticket.as_deref(),
            Some("masoudghanbarii/NyxProtocol#50")
        );
    }

    /// A ledger run row is the run record: it carries the `cost_scope`
    /// its usage costs are accounted at - the row's own spelling when it
    /// declares one, `workspace` (the run-record default) otherwise
    /// (issue #106) - plus the sender attribution a row carried.
    #[test]
    fn a_ledger_row_declares_its_cost_scope() {
        let default_row = json!({
            "ts_epoch": 1765577184.0,
            "run_id": 5,
            "kind": "run_finished",
            "repo": "masoudghanbarii/NyxProtocol",
            "issue": 50
        });
        let span = ledger_run_to_span(&default_row, "test", None).expect("a row becomes a span");
        assert_eq!(span.cost_scope.as_deref(), Some("workspace"));

        let item_scoped = json!({
            "ts_epoch": 1765577184.0,
            "run_id": 6,
            "kind": "run_finished",
            "repo": "masoudghanbarii/NyxProtocol",
            "issue": 50,
            "cost_scope": "item"
        });
        let span = ledger_run_to_span(&item_scoped, "test", None).expect("a row becomes a span");
        assert_eq!(
            span.cost_scope.as_deref(),
            Some("item"),
            "the row's own scope wins"
        );
    }

    /// Fetch enrichment (issue #1965): extract requested URLs from tool
    /// call metadata and store them distinctly from response URLs.
    #[test]
    fn fetch_tool_urls_are_extracted_into_requested_urls() {
        let line = json!({
            "ts": "2026-12-12T21:06:24+00:00",
            "kind": "action_failed",
            "repo": "masoudghanbarii/spiral",
            "issue": 1965,
            "metadata": {
                "toolCalls": [
                    {
                        "tool": "fetch",
                        "status": "completed",
                        "input": {"url": "https://docs.rs/toml/latest/toml/"}
                    },
                    {
                        "tool": "fetch",
                        "status": "completed",
                        "input": {"url": "https://api.github.com/repos/test/repo/contents/file.txt"}
                    }
                ]
            }
        })
        .to_string();
        let span = daemon_line_to_span(&line, "test", None)
            .expect("parses")
            .expect("becomes a span");

        let urls = span
            .attrs
            .get("requested_urls")
            .and_then(Value::as_array)
            .expect("requested_urls field exists");

        assert_eq!(urls.len(), 2, "both URLs should be extracted");
        assert_eq!(
            urls[0].as_str().unwrap(),
            "https://docs.rs/toml/latest/toml/"
        );
        assert_eq!(
            urls[1].as_str().unwrap(),
            "https://api.github.com/repos/test/repo/contents/file.txt"
        );
    }

    /// Fetch enrichment filters non-HTTP schemes and redacts credentials.
    #[test]
    fn fetch_tool_urls_are_sanitized() {
        let line = json!({
            "ts": "2026-12-12T21:06:24+00:00",
            "kind": "action_failed",
            "repo": "masoudghanbarii/spiral",
            "issue": 1965,
            "metadata": {
                "toolCalls": [
                    {
                        "tool": "fetch",
                        "input": {"url": "https://user:pass@example.com/path?query=1#frag"}
                    },
                    {
                        "tool": "fetch",
                        "input": {"url": "ftp://example.com/file"}
                    }
                ]
            }
        })
        .to_string();
        let span = daemon_line_to_span(&line, "test", None)
            .expect("parses")
            .expect("becomes a span");

        let urls = span
            .attrs
            .get("requested_urls")
            .and_then(Value::as_array)
            .expect("requested_urls field exists");

        // Only the HTTPS URL should be extracted; FTP is filtered out
        assert_eq!(urls.len(), 1, "only HTTP/HTTPS URLs should be extracted");
        // Credentials and query/fragment should be stripped
        assert_eq!(urls[0].as_str().unwrap(), "https://example.com/path");
    }
}
