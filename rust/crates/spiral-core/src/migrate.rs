//! spiral_core::migrate — the pure line migrations of issue #106. The
//! attribution fields (`source_identity`, `source_label`,
//! `creator_identity`, `origin_ticket`) and `cost_scope` arrived after
//! the store did, so the store needs two file-level passes around them:
//!
//!   - **forward** — a span that carries no `source_identity` predates
//!     attribution; it is backfilled with the literal `"unknown"`
//!     (`source_label`, `creator_identity`, `origin_ticket` stay unset:
//!     there is nothing to invent), so historical data classifies under
//!     a bucket like every fresh query answer and never fails.
//!   - **reverse** — the code rolled back, the shipped data must not
//!     hold the new field spellings (a data repair, not a code revert):
//!     the five fields are stripped wherever present, and every
//!     rewritten line is proven to still parse under schema v1.
//!
//! Both passes here are line functions, pure and idempotent (a line
//! already in its target shape is [`LineMigration::Unchanged`]); the
//! file walking, atomic rewriting and report filling live in
//! `spiral_store::migrate` (ADR-0001 D2: core takes data, returns data).
//!
//! The span id is never touched: ids hash the record a span came from,
//! not its serialisation, so a migrated line keeps its identity and a
//! re-ingest after a migration still dedupes to exactly one span.

use crate::span::{parse_line, to_line, Span};

pub use crate::attribution::SOURCE_UNKNOWN;

/// The outcome of one line's migration pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineMigration {
    /// The line was rewritten; carries the new bytes.
    Rewritten(String),
    /// The line is already in the target shape; nothing to do.
    Unchanged,
    /// The line is not a schema span (blank counts as well); a migration
    /// never rewrites what it cannot parse — the store's reader counts
    /// the line as it always did.
    Skipped,
}

/// The forward pass on one line (issue #106): a parseable span without a
/// `source_identity` gains `"unknown"`; anything else is untouched. The
/// span id and every other field are preserved byte-for-byte except the
/// appended key.
pub fn backfill_line(line: &str) -> LineMigration {
    let span = match migrateable(line) {
        Some(span) => span,
        None => return LineMigration::Skipped,
    };
    if span.source_identity.is_some() {
        return LineMigration::Unchanged;
    }
    LineMigration::Rewritten(to_line(&backfilled(span)))
}

/// The reverse pass on one line (issue #106, the data-repair rollback):
/// a parseable span carrying any of the five issue-#106 fields loses
/// them; a span already free of them is untouched. The five fields ride
/// the same optional slots, so both passes survive in either order.
pub fn strip_line(line: &str) -> LineMigration {
    let span = match migrateable(line) {
        Some(span) => span,
        None => return LineMigration::Skipped,
    };
    if !has_migration_fields(&span) {
        return LineMigration::Unchanged;
    }
    LineMigration::Rewritten(to_line(&stripped(span)))
}

/// True when the fields the reverse pass strips are set on `span`.
fn has_migration_fields(span: &Span) -> bool {
    span.source_identity.is_some()
        || span.source_label.is_some()
        || span.creator_identity.is_some()
        || span.origin_ticket.is_some()
        || span.cost_scope.is_some()
}

/// Parse a line into a migrateable span, so both passes share the
/// strictness: not a JSON span (or a blank line) is [`LineMigration::Skipped`].
fn migrateable(line: &str) -> Option<Span> {
    if line.trim().is_empty() {
        return None;
    }
    parse_line(line).ok()
}

/// `span` with the forward backfill applied: the literal `"unknown"`
/// where no identity was carried. Returns the migrated span (id, ts and
/// every other field preserved), so `to_line` serialises it.
fn backfilled(span: Span) -> Span {
    let mut migrated = span;
    migrated.source_identity = Some(SOURCE_UNKNOWN.to_string());
    migrated
}

/// `span` with every issue-#106 field removed (the data repair).
fn stripped(span: Span) -> Span {
    let mut migrated = span;
    migrated.source_identity = None;
    migrated.source_label = None;
    migrated.creator_identity = None;
    migrated.origin_ticket = None;
    migrated.cost_scope = None;
    migrated
}

/// The report of one applied migration over a store (issue #106): every
/// count the caller answers "what happened to my data" with. `changed`
/// counts rewritten lines (`backfilled` under forward, `stripped` under
/// reverse — the CLI spells the field for the mode it ran).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MigrationReport {
    /// The pass that ran: `"forward"` or `"reverse"`.
    pub mode: String,
    /// The JSONL span files seen (item files and fleet days).
    pub files: usize,
    /// The schema spans seen across those files.
    pub spans: usize,
    /// The lines rewritten by the pass.
    pub changed: usize,
    /// The lines a pass left untouched because they are not schema
    /// spans — the store's readers count these as parse errors already.
    pub parse_errors: usize,
    /// Files that could not be rewritten, as `<path>: <error>` strings.
    /// Never the span data itself.
    #[serde(default)]
    pub errors: Vec<String>,
}

// ----------------------------------- the trace store's schema registry (#3913)

/// The trace store's current schema version (issue #3913): what a fully
/// initialized store's marker records. v1 is the store before the
/// attribution fields arrived; v2 added them, backfilled with
/// [`SOURCE_UNKNOWN`] — the store's one shipped migration.
pub const TRACE_STORE_SCHEMA_VERSION: u64 = 2;

/// One ordered trace-store migration: the version range it covers and
/// the idempotent line pass that brings a store from `from` to `to`.
/// A pass is safe to run repeatedly — a line already in the target
/// shape is [`LineMigration::Unchanged`], and the pass reports it.
#[derive(Clone, Copy)]
pub struct TraceMigration {
    /// The version a store must be at for this migration to apply.
    pub from: u64,
    /// The version the migration leaves the store at.
    pub to: u64,
    /// The migration's stable name, in the log and the reports.
    pub name: &'static str,
    /// The idempotent line pass.
    pub pass: fn(&str) -> LineMigration,
}

impl TraceMigration {
    /// The forward line pass, at the migration's direction.
    pub fn run_line(&self, line: &str) -> LineMigration {
        (self.pass)(line)
    }
}

/// The ordered registry (issue #3913): the store climbs from v1 to
/// [`TRACE_STORE_SCHEMA_VERSION`] by running each entry in order — the
/// runner applies every entry whose `to` is above the store's recorded
/// version, so an already-current store runs nothing.
pub fn trace_migrations() -> Vec<TraceMigration> {
    vec![TraceMigration {
        from: 1,
        to: 2,
        name: "attribution-fields",
        pass: backfill_line,
    }]
}
