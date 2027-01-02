//! spiral_core::span - the span record of ADR-0001 D4 (issue #12, F2).
//!
//! A span is one event in the factory's memory: a webhook delivery, a run
//! start, a CI result, a verifier verdict, a release, a probe, a human
//! comment (ADR-0001 D3). This module is the schema and its codec:
//!
//!   - [`Stage`], the pipeline stage, serialised in lowercase;
//!   - [`ItemRef`], `owner/repo#issue`, parsed and displayed in one form;
//!   - [`Span`], schema version 1, `serde` round-trip stable;
//!   - [`span_id`], the FNV-1a 64-bit identity of a source record;
//!   - [`parse_line`] / [`to_line`], the JSONL line codec.
//!
//! Pure: takes data and returns data. The codec never rejects input with a
//! panic - every malformed line is a typed [`SpanError`], so trace readers
//! can skip and count bad lines.

use serde::de::{self, Deserializer};
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};
use serde_json::Map;
use std::fmt;
use std::str::FromStr;

use crate::factory::RunContext;

/// Schema version of the span record (ADR-0001 D4). A reader sees a line
/// from any future schema as `SpanError::UnknownVersion` instead of
/// silently mis-reading it.
pub const SCHEMA_VERSION: u64 = 1;

/// The pipeline stage of a span (ADR-0001 D4), serialised in lowercase:
/// `intake`, `plan`, `build`, `verify`, `merge`, `release`, `deploy`,
/// `run`, `improve`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    Intake,
    Plan,
    Build,
    Verify,
    Merge,
    Release,
    Deploy,
    Run,
    Improve,
}

/// A work item: `owner/repo#issue` (ADR-0001 D4). Serialised as that exact
/// string form, both bare and as the `item` field of a span; the
/// `Ord` order is owner, repo, issue.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ItemRef {
    pub owner: String,
    pub repo: String,
    pub issue: u64,
}

impl ItemRef {
    /// `owner/repo#12` → `ItemRef`. Requires exactly one `/` and exactly
    /// one `#`, a numeric issue, and non-empty owner and repo; everything
    /// else is rejected (`a#1`, `a/b`, `a/b#x`, `a/b/c#1`, `a/#1`).
    pub fn parse(text: &str) -> Result<ItemRef, SpanError> {
        if text.matches('/').count() != 1 {
            return Err(bad_item(text, "exactly one '/' required"));
        }
        if text.matches('#').count() != 1 {
            return Err(bad_item(text, "exactly one '#' required"));
        }
        let (owner, rest) = match text.split_once('/') {
            Some(parts) => parts,
            None => return Err(bad_item(text, "exactly one '/' required")),
        };
        let (repo, issue) = match rest.split_once('#') {
            Some(parts) => parts,
            None => return Err(bad_item(text, "exactly one '#' required")),
        };
        if owner.is_empty() {
            return Err(bad_item(text, "empty owner"));
        }
        if repo.is_empty() {
            return Err(bad_item(text, "empty repo"));
        }
        let issue = match issue.parse::<u64>() {
            Ok(issue) => issue,
            Err(_) => return Err(bad_item(text, "issue must be an integer")),
        };
        // The slug rules (issue #225): the `owner/repo` pair must be a
        // valid repository slug - the same judgement every other entry
        // point applies. The dot-prefixed special repositories
        // (`.github` among them) are valid; traversal, all-dot names
        // and off-alphabet text are refused with the slug's own reason.
        if let Err(e) = crate::repo_slug::parse(&format!("{owner}/{repo}")) {
            return Err(bad_item(text, e.reason()));
        }
        Ok(ItemRef {
            owner: owner.into(),
            repo: repo.into(),
            issue,
        })
    }
}

fn bad_item(text: &str, reason: &str) -> SpanError {
    SpanError::BadItem {
        text: text.into(),
        reason: reason.into(),
    }
}

impl std::str::FromStr for ItemRef {
    type Err = SpanError;
    fn from_str(text: &str) -> Result<ItemRef, SpanError> {
        ItemRef::parse(text)
    }
}

impl fmt::Display for ItemRef {
    /// The canonical string form: `owner/repo#issue`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}#{}", self.owner, self.repo, self.issue)
    }
}

impl Serialize for ItemRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ItemRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<ItemRef, D::Error> {
        let text: &str = Deserialize::deserialize(deserializer)?;
        ItemRef::parse(text).map_err(de::Error::custom)
    }
}

/// One span, schema version 1 (ADR-0001 D4, issue #12). Field order here
/// is the serialisation order - the ADR example's ten fields
/// `v, id, ts, item, run, stage, kind, source, factory, attrs`, then the
/// five optional fields of issue #106 (`source_identity`, `source_label`,
/// `creator_identity`, `origin_ticket` on every span; `cost_scope` on run
/// records) and the two optional fields of issue #113 (`created_by_run`,
/// `created_by_automation`, the task-to-run provenance stamp), each
/// omitted entirely when unset (`skip_serializing_if`, so a span without
/// them serialises exactly as before) and read as `None` when absent -
/// pre-#106 and pre-#113 lines round-trip unchanged.
///
/// `to_line` always emits all ten fields, optional ones as `null`, so a
/// line round-trips byte-identical. Readers are lenient in the other
/// direction: an absent `item` or `run` field reads as `null` (ADR-0001
/// D4: readers never fail on one line they could still use).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Span {
    /// Schema version; [`SCHEMA_VERSION`] today.
    pub v: u64,
    /// 16 lowercase hex characters, from [`span_id`].
    pub id: String,
    /// RFC 3339 UTC timestamp (`…Z`).
    pub ts: String,
    /// The work item, string form or `null` for fleet-level spans.
    pub item: Option<ItemRef>,
    /// The agent run, if the span belongs to one.
    pub run: Option<u64>,
    /// Pipeline stage.
    pub stage: Stage,
    /// Open kind string (`run_started`, `ci_finished`, …).
    pub kind: String,
    /// Event source (`daemon`, `github`, `ci`, `deploy`, `runtime`,
    /// `spiral`, `human`) - an open set (ADR-0001 D3).
    pub source: String,
    /// Factory version (ADR-0001 D9): first 12 hex of the factory hash.
    pub factory: String,
    /// Free-form JSON object.
    pub attrs: Map<String, serde_json::Value>,
    /// Intake source attribution (issue #106): the stable, immutable
    /// identity of the automation or intake channel that produced the
    /// work item - a GitHub sender id (`github-<kind>-<id>`), never a
    /// mutable display name. `None` on spans predating the field; those
    /// read as unknown (the migration backfills the literal "unknown").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_identity: Option<String>,
    /// The source's display name recorded at ingestion time
    /// (`source_label` of the same event); mutable by design and never
    /// the classification key (issue #106).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_label: Option<String>,
    /// Who or what created the work item at intake (the event's author
    /// or trigger) - independent of `source_identity` (issue #106).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator_identity: Option<String>,
    /// The originating event or issue, canonical `owner/repo#issue` -
    /// independent of `creator_identity` (issue #106).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_ticket: Option<String>,
    /// The scope usage costs of this record are accounted at (issue
    /// #106): `workspace` - the default, read wherever this is `None` on
    /// a run record - or `item`. Only run records carry it (the ledger
    /// run row, the runner's `run_started` span): a run's costs are never
    /// split across the work items the run touched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_scope: Option<String>,
    /// Task-to-run provenance (issue #113): the run that created the
    /// work item this span belongs to - the in-flight run whose work
    /// produced it, stamped on the task's first span (see
    /// `crate::provenance`). `None` on spans with no provenance; a
    /// span's own `run` field above stays the run the span itself is
    /// part of (on a stamped task's intake spans the two name
    /// different runs, and that is the point).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by_run: Option<u64>,
    /// The automation that executed the creating run (issue #113): the
    /// pinned rotation member (issue #107), or the name the
    /// automation's own marker carries. `None` when unstamped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by_automation: Option<String>,
    /// The run context (issue #185): where the run executed -
    /// `worktree`, `isolated` or `shared` ([`RunContext`]). The
    /// definition's agent settings declare it; the run's spans carry
    /// it, so the folded work-item view answers "where did this run
    /// execute" from the record, not from the runner's code position.
    /// `None` on spans predating the field and on non-run records -
    /// those round-trip unchanged, and [`crate::state`] folds a
    /// `run_context` found anywhere else into
    /// [`crate::state::ItemView::run_context_misplaced`], the drift
    /// never silently swallowed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_context: Option<RunContext>,
    /// The keys a future schema version names beyond this build's field
    /// set (issue #292): captured verbatim on parse, re-emitted on
    /// write - an older build reading a newer trace round-trips the
    /// fields it does not know, never silently dropping one into a
    /// rewrite. Empty (and not serialized) on every record this build
    /// wrote: the field is the forward-compatibility gate, not an
    /// extension point for request bodies (those ride `attrs`).
    /// The acting principal (user identity) that produced this span
    /// (issue #1818). `None` for spans predating the field; those read
    /// as unattributed. When present, this is the stable, immutable
    /// identity of the human or service that drove the run - never a
    /// mutable display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    /// The environment (daemon endpoint) this span was ingested from
    /// (issue #1816): a stable environment name qualifying the run
    /// identity. `None` for spans predating the field or single-environment
    /// deployments; those read as unqualified (the local environment).
    /// When present, this is the stable, immutable environment identifier
    /// never a mutable display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    #[serde(default, flatten, skip_serializing_if = "Map::is_empty")]
    pub extensions: Map<String, serde_json::Value>,
}

/// The FNV-1a 64-bit offset basis; `span_id("", "")` is this value.
const FNV1A_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
/// The FNV-1a 64-bit prime.
const FNV1A_PRIME: u64 = 0x0100_0000_01b3;

/// The identity of a source record: FNV-1a 64-bit over the bytes of
/// `source`, one `0x00` byte, then the bytes of `raw` - except when both
/// inputs are empty, where the empty record is the offset basis itself
/// (no bytes hashed: `cbf29ce484222325`). The separator makes the hash
/// prefix-free in every other case, so `("a", "bc")` and `("ab", "c")`
/// never collide. Output is 16 lowercase hex characters. Ingesting the
/// same record twice yields the same id, and the store drops the
/// duplicate, so ingest is idempotent (ADR-0001 D4).
pub fn span_id(source: &str, raw: &str) -> String {
    if source.is_empty() && raw.is_empty() {
        return format!("{FNV1A_OFFSET:016x}");
    }
    let mut hash = FNV1A_OFFSET;
    let mut step = |byte: u8| {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV1A_PRIME);
    };
    for byte in source.bytes() {
        step(byte);
    }
    step(0x00);
    for byte in raw.bytes() {
        step(byte);
    }
    format!("{hash:016x}")
}

/// One span as one JSONL line - no trailing newline.
pub fn to_line(span: &Span) -> String {
    serde_json::to_string(span).expect("span serialisation is infallible")
}

/// One JSONL line as one span. Malformed input (not a JSON object, a
/// missing or wrongly-shaped field, a future schema version, a bad id or
/// timestamp) is a typed [`SpanError`]; trace readers skip such lines and
/// count them.
pub fn parse_line(line: &str) -> Result<Span, SpanError> {
    let span: Span = serde_json::from_str(line).map_err(|e| SpanError::Line(e.to_string()))?;
    span.validate()?;
    Ok(span)
}

impl Span {
    /// A v1 span ready for the store: `v` preset, empty attrs. Time,
    /// identity and factory version are the caller's - the core takes no
    /// clock (ADR-0001 D2). Pass [`span_id`] output as `id`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        ts: String,
        item: Option<ItemRef>,
        run: Option<u64>,
        stage: Stage,
        kind: impl Into<String>,
        source: impl Into<String>,
        factory: impl Into<String>,
        attrs: Map<String, serde_json::Value>,
    ) -> Span {
        Span {
            v: SCHEMA_VERSION,
            id,
            ts,
            item,
            run,
            stage,
            kind: kind.into(),
            source: source.into(),
            factory: factory.into(),
            attrs,
            source_identity: None,
            source_label: None,
            creator_identity: None,
            origin_ticket: None,
            cost_scope: None,
            created_by_run: None,
            created_by_automation: None,
            run_context: None,
            principal: None,
            environment: None,
            extensions: Map::new(),
        }
    }

    /// Stamp the secret identifiers in scope for this run (issue #470).
    /// Identifiers only, never values. Written both as a top-level
    /// `secret_scope` field (via `extensions`, so existing `Span`
    /// literals and pre-#470 JSONL round-trip unchanged) and as
    /// `attrs.secret_scope` for folds and scorecards that read attrs.
    pub fn set_secret_scope(&mut self, ids: &[String]) {
        let sorted: Vec<String> = ids
            .iter()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let value =
            serde_json::Value::Array(sorted.into_iter().map(serde_json::Value::String).collect());
        self.extensions.insert(
            crate::secret_scope::SECRET_SCOPE_FIELD.to_string(),
            value.clone(),
        );
        self.attrs
            .insert(crate::secret_scope::SECRET_SCOPE_FIELD.to_string(), value);
    }

    /// The secret identifiers recorded in scope on this span, if any.
    pub fn secret_scope(&self) -> Option<Vec<String>> {
        self.extensions
            .get(crate::secret_scope::SECRET_SCOPE_FIELD)
            .or_else(|| self.attrs.get(crate::secret_scope::SECRET_SCOPE_FIELD))
            .and_then(|value| {
                value.as_array().map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_string))
                        .collect()
                })
            })
    }

    /// Schema-level checks beyond serde: `v` must be [`SCHEMA_VERSION`],
    /// the id 16 lowercase hex characters, the timestamp RFC 3339 UTC. The
    /// serde layer already covers the shapes (stage is an enum, item a
    /// parsed [`ItemRef`], attrs a map).
    ///
    /// The checks live once, in [`crate::schema::span_shape`] (issue
    /// #3914): the declaration is the single authority, the direct check
    /// and the derived JSON Schema document are the same rules, and the
    /// reason texts below are today's, verbatim - the declaration's
    /// matchers delegate to the very validators this method used to
    /// carry.
    pub fn validate(&self) -> Result<(), SpanError> {
        let value = serde_json::json!({
            "v": self.v,
            "id": self.id,
            "ts": self.ts,
            "item": self.item.as_ref().map(|item| item.to_string()),
            "run": self.run,
            "stage": &self.stage,
            "kind": self.kind,
            "source": self.source,
            "factory": self.factory,
            "attrs": self.attrs,
        });
        let shape = crate::schema::span_shape();
        match shape.validate(&value) {
            Ok(()) => Ok(()),
            Err(crate::schema::SchemaError::Mismatch { field, reason, .. }) => {
                match field.as_str() {
                    // The first-failure order and the error texts of the
                    // former hand-written checks, exactly.
                    "v" => Err(SpanError::UnknownVersion(self.v)),
                    "id" => Err(SpanError::BadId {
                        text: self.id.clone(),
                        reason,
                    }),
                    "ts" => Err(SpanError::BadTs {
                        text: self.ts.clone(),
                        reason,
                    }),
                    other => Err(SpanError::Line(format!(
                        "the span shape refused its {other:?} field: {reason}"
                    ))),
                }
            }
            Err(crate::schema::SchemaError::Unrepresentable { field, rule, .. }) => {
                Err(SpanError::Line(format!(
                    "the span shape refused to derive ({rule:?} on {field:?})"
                )))
            }
        }
    }

    /// Chronological sort key of the span's `ts` - see [`ts_key`], the
    /// free function this delegates to.
    pub fn ts_key(&self) -> Option<(u64, u64, u64, u64, u64, u64, u64)> {
        ts_key(&self.ts)
    }
}

/// Chronological sort key of an RFC 3339 UTC timestamp - (y, m, d, h,
/// min, s, nanoseconds of the fractional part). Lexicographic comparing of
/// the strings is not chronological once fractional seconds mix in
/// (`…06.5Z` sorts before `…06Z`), so trace readers and the work-item API
/// sort on this key, then on `id`. `None` for a ts without a usable sort
/// key.
pub fn ts_key(ts: &str) -> Option<(u64, u64, u64, u64, u64, u64, u64)> {
    let year: u64 = ts.get(0..4)?.parse().ok()?;
    let month: u64 = ts.get(5..7)?.parse().ok()?;
    let day: u64 = ts.get(8..10)?.parse().ok()?;
    let hour: u64 = ts.get(11..13)?.parse().ok()?;
    let minute: u64 = ts.get(14..16)?.parse().ok()?;
    let second: u64 = ts.get(17..19)?.parse().ok()?;
    let rest = ts.get(19..)?;
    let without_utc = rest
        .strip_suffix('Z')
        .or_else(|| rest.strip_suffix("+00:00"))
        .or_else(|| rest.strip_suffix("-00:00"))?;
    let nanos = if without_utc.is_empty() {
        0
    } else {
        let digits = without_utc.strip_prefix('.')?;
        if digits.is_empty() || digits.len() > 9 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        format!("{digits:0<9}").parse().ok()?
    };
    Some((year, month, day, hour, minute, second, nanos))
}

/// True when `id` is 16 lowercase hex characters.
pub fn is_hex_id(id: &str) -> bool {
    id.len() == 16
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// RFC 3339 UTC: `YYYY-MM-DDTHH:MM:SS`, an optional fractional part, and a
/// `Z` suffix (the `+00:00` / `-00:00` UTC spellings also pass).
pub fn validate_ts(ts: &str) -> Result<(), SpanError> {
    let bad = |reason: &str| {
        Err(SpanError::BadTs {
            text: ts.into(),
            reason: reason.into(),
        })
    };
    let bytes = ts.as_bytes();
    if bytes.len() < 20 {
        return bad("too short for YYYY-MM-DDTHH:MM:SSZ");
    }
    if !bytes[..19].iter().all(u8::is_ascii) {
        return bad("non-ASCII date part");
    }
    for (i, byte) in bytes[..19].iter().enumerate() {
        let expected = match i {
            4 | 7 => b'-',
            10 => b'T',
            13 | 16 => b':',
            _ => continue,
        };
        if *byte != expected {
            return bad("expected separator '-'/'T'/':' missing");
        }
    }
    for (i, byte) in bytes[..19].iter().enumerate() {
        if !matches!(i, 4 | 7 | 10 | 13 | 16) && !byte.is_ascii_digit() {
            return bad("non-digit in date or time");
        }
    }
    let month = u16::from_str(&ts[5..7]).unwrap_or(0);
    let day = u16::from_str(&ts[8..10]).unwrap_or(0);
    let hour = u16::from_str(&ts[11..13]).unwrap_or(0);
    let minute = u16::from_str(&ts[14..16]).unwrap_or(0);
    let second = u16::from_str(&ts[17..19]).unwrap_or(0);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return bad("impossible date");
    }
    if hour > 23 || minute > 59 || second > 60 {
        return bad("time out of range (second 60 is a leap second)");
    }
    let rest = &ts[19..];
    if let Some(frac) = rest.strip_suffix('Z') {
        return check_fraction(frac, ts);
    }
    if rest.len() >= 6 {
        let (head, tail) = rest.split_at(rest.len() - 6);
        if tail == "+00:00" || tail == "-00:00" {
            return check_fraction(head, ts);
        }
    }
    bad("must end in 'Z' (UTC)")
}

fn check_fraction(frac: &str, ts: &str) -> Result<(), SpanError> {
    if frac.is_empty() {
        return Ok(());
    }
    if let Some(digits) = frac.strip_prefix('.') {
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            return Ok(());
        }
    }
    Err(SpanError::BadTs {
        text: ts.into(),
        reason: "malformed fractional seconds".into(),
    })
}

/// Why a line is not a v1 span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpanError {
    /// The line is not a JSON object with the v1 field set.
    Line(String),
    /// The line claims a schema version this reader does not know.
    UnknownVersion(u64),
    /// The `id` field is not 16 lowercase hex characters.
    BadId { text: String, reason: String },
    /// The `ts` field is not an RFC 3339 UTC timestamp.
    BadTs { text: String, reason: String },
    /// The `item` field is not `owner/repo#issue`.
    BadItem { text: String, reason: String },
}

impl fmt::Display for SpanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SpanError::Line(detail) => write!(f, "not a v1 span line: {detail}"),
            SpanError::UnknownVersion(v) => {
                write!(
                    f,
                    "unknown span schema version {v} (reader knows {SCHEMA_VERSION})"
                )
            }
            SpanError::BadId { text, reason } => write!(f, "bad span id {text:?}: {reason}"),
            SpanError::BadTs { text, reason } => write!(f, "bad span ts {text:?}: {reason}"),
            SpanError::BadItem { text, reason } => write!(f, "bad item ref {text:?}: {reason}"),
        }
    }
}

impl std::error::Error for SpanError {}
