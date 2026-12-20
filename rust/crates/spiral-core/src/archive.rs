//! spiral_core::archive — the operator's archive and restore of a work
//! item (issue #189). An archived item is put away — out of the active
//! boards — but never out of the record: the trace store is append-only,
//! so the archive is one new span linked to the same work item and the
//! restore is one more. The module holds the pure half the server and
//! the fold agree on:
//!
//!   - [`plan_archive`], the pure check: whether the item may be archived
//!     right now, and why not when it may not (already archived);
//!   - [`plan_restore`], the same shape for the restore: only an archived
//!     item may be restored, and a refusal on a live item is an explicit
//!     named error the server turns into a 409 — never a silent no-op;
//!   - [`restore_view`], the fold's own answer to the restore: the state
//!     the item takes when one [`RESTORE_KIND`] span rides at `ts` — the
//!     pre-archive state, or `Queued` for a never-started one;
//!   - [`archive_span`] and [`restore_span`], the span constructors —
//!     the words the state fold (ADR-0001 D5) and the store (F4) read
//!     back, so every surface speaks the same dialect.
//!
//! Pure: takes data and returns data — no I/O, no clock (ADR-0001 D2);
//! the time rides in as a parameter. The server (`spiral_cli::serve`)
//! owns the endpoints, the confirmation gate and the store writes.

use crate::span::{ItemRef, Span};
use crate::state::ItemState;

/// The span kind the server appends when an archive is accepted
/// (issue #189): the state fold's own word for the operator's archive.
pub const ARCHIVE_KIND: &str = "archived";
/// The span kind the server appends when a restore is accepted
/// (issue #189): the state fold's own word for the un-archive.
pub const RESTORE_KIND: &str = "restored";
/// The body field the archive requires — a literal `true`, or no span
/// is ever appended (the server's confirmation gate, issue #189).
pub const CONFIRM_ATTR: &str = "confirm";
/// The optional operator identity riding both spans' attrs, spelled the
/// way the manual-run's operator attribute is (`operator`).
pub const OPERATOR_ATTR: &str = "operator";

/// Why an archive was refused (issue #189). The codes are the API's
/// `reason` spellings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveRejection {
    /// The item is already archived and unrestored — archiving again
    /// would be a duplicate of what the board already shows. The
    /// explicit answer; the server turns it into a 409.
    AlreadyArchived,
}

impl ArchiveRejection {
    /// The snake_case spelling the API response carries as `reason`.
    pub fn code(&self) -> &'static str {
        match self {
            ArchiveRejection::AlreadyArchived => "already_archived",
        }
    }

    /// The human sentence the API response carries as `message`.
    pub fn message(&self) -> String {
        match self {
            ArchiveRejection::AlreadyArchived => {
                "the work item is already archived — restore it first to change it".to_string()
            }
        }
    }
}

/// Why a restore was refused (issue #189). The codes are the API's
/// `reason` spellings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreRejection {
    /// The item is not archived — only an archived item can be
    /// restored. The explicit answer; the server turns it into a 409,
    /// never a silent success.
    NotArchived { state: Option<ItemState> },
}

impl RestoreRejection {
    /// The snake_case spelling the API response carries as `reason`.
    pub fn code(&self) -> &'static str {
        match self {
            RestoreRejection::NotArchived { .. } => "not_archived",
        }
    }

    /// The human sentence the API response carries as `message`.
    pub fn message(&self) -> String {
        match self {
            RestoreRejection::NotArchived { state } => match state {
                None => "the work item is not archived — only an archived item can be restored"
                    .to_string(),
                Some(state) => format!(
                    "the work item is {}, not archived — only an archived item can be restored",
                    state.event_name()
                ),
            },
        }
    }
}

/// The pure archive check (issue #189): the item's spans say whether the
/// archive may be appended right now. One refusal — the item is already
/// archived (and not restored), so a second archive span would duplicate
/// what the board shows.
pub fn plan_archive(spans: &[Span]) -> Result<(), ArchiveRejection> {
    let view = crate::state::fold(spans);
    if view.archived {
        return Err(ArchiveRejection::AlreadyArchived);
    }
    Ok(())
}

/// The pure restore check (issue #189): the item's spans say whether the
/// restore may be appended right now. One refusal — the item is not on
/// the archived board, and restoring a live item must be an explicit
/// named error, never a no-op the caller cannot tell from success.
pub fn plan_restore(spans: &[Span]) -> Result<(), RestoreRejection> {
    let view = crate::state::fold(spans);
    if !view.archived {
        return Err(RestoreRejection::NotArchived { state: view.state });
    }
    Ok(())
}

/// The fold's own answer to the restore (issue #189): the view the item
/// takes when one [`RESTORE_KIND`] span rides at `ts` — the fold reads
/// the appended span last, so the returned view is exactly what the
/// store folds after the append. The endpoint's response reads this
/// instead of guessing. Pure but for the time parameter (ADR-0001 D2).
#[must_use]
pub fn restore_view(
    spans: &[Span],
    item: &ItemRef,
    ts: f64,
    operator: Option<&str>,
) -> crate::state::ItemView {
    let mut next = spans.to_vec();
    next.push(restore_span(item, ts, operator));
    crate::state::fold(&next)
}

/// The timestamp the next appended span of one item's trace rides
/// (issue #189). `iso()` truncates to whole seconds, so an action taken
/// in the same second as the item's newest span would share its `ts`
/// — and the trace readers sort same-key spans by their random hash
/// ids, which for an `archived`/`restored` pair can read the restore
/// before the archive and leave the fold archived (pitfall: same-second
/// double action). The helper answers the smallest whole second that
/// strictly sorts after every existing span, `now` itself when that
/// second already does. Pure (ADR-0001 D2).
#[must_use]
pub fn ts_after(spans: &[Span], now: f64) -> f64 {
    let proposed = now.floor();
    let Some(newest_key) = spans.iter().filter_map(Span::ts_key).max() else {
        return proposed;
    };
    let proposed_key =
        crate::span::ts_key(&crate::lifecycle::iso(Some(proposed)).unwrap_or_default());
    let Some(proposed_key) = proposed_key else {
        return proposed;
    };
    if proposed_key > newest_key {
        return proposed;
    }
    // The newest span's own whole second + one — every reader sorts it
    // strictly after that span, whatever the ids do. The wall clock
    // still bounds the answer from below.
    let base = spans
        .iter()
        .filter(|span| span.ts_key() == Some(newest_key))
        .filter_map(|span| {
            crate::lifecycle::to_epoch_scalar(Some(&serde_json::Value::String(span.ts.clone())))
        })
        .fold(f64::NEG_INFINITY, f64::max)
        .floor();
    (base + 1.0).max(proposed)
}

/// The archive span (issue #189): one new record linked to the work
/// item — source `spiral`, factory `unknown`, the run stage. The state
/// fold reads the kind as the archive; the operator identity, when
/// given, rides the attrs (trimmed, capped at 200 characters — an empty
/// one rides nothing).
#[must_use]
pub fn archive_span(item: &ItemRef, ts: f64, operator: Option<&str>) -> Span {
    operator_span(
        crate::span::span_id("spiral", &format!("archive:{item}:{ts}")),
        ts,
        item,
        ARCHIVE_KIND,
        operator,
    )
}

/// The restore span (issue #189): one new record linked to the work
/// item — the un-archive the fold reads as the return to the archive
/// moment's state. The same shape as the archive span's.
#[must_use]
pub fn restore_span(item: &ItemRef, ts: f64, operator: Option<&str>) -> Span {
    operator_span(
        crate::span::span_id("spiral", &format!("restore:{item}:{ts}")),
        ts,
        item,
        RESTORE_KIND,
        operator,
    )
}

/// The shared constructor body of the two spans (issue #189): the kind
/// differs, everything else is the same house shape the force-start and
/// retry spans use (`spiral`-sourced, run stage, ISO timestamp).
fn operator_span(id: String, ts: f64, item: &ItemRef, kind: &str, operator: Option<&str>) -> Span {
    let mut attrs = serde_json::Map::new();
    if let Some(operator) = operator.map(str::trim).filter(|name| !name.is_empty()) {
        attrs.insert(
            OPERATOR_ATTR.into(),
            serde_json::json!(operator.chars().take(200).collect::<String>()),
        );
    }
    Span::new(
        id,
        crate::lifecycle::iso(Some(ts)).unwrap_or_else(|| format!("{ts}")),
        Some(item.clone()),
        None,
        crate::span::Stage::Run,
        kind.to_string(),
        "spiral",
        "unknown",
        attrs,
    )
}
