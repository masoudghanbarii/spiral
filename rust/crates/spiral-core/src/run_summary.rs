//! spiral_core::run_summary — pure run-summary presentation (issue #117).
//!
//! How a finished run's summary reaches the operator, and what names a
//! run's row carries. Two contracts live here:
//!
//! 1. **Snapshot readiness.** When an agent run finishes, its JSON log
//!    is archived into the trace store's `logs/runs/` mirror
//!    (`spiral-store::ingest::sync_run_logs`) and stamped with how far
//!    the mirror landed (`cursors/run_logs.json`). Until that archived
//!    snapshot is fully consumed, replaying the run's transcript would
//!    show a partial, then self-healing copy — the flicker the issue
//!    calls out. So every finished run carries a
//!    [`SnapshotStatus`]: [`SnapshotStatus::Pending`] withholds the
//!    transcript behind a skeleton or the stored summary,
//!    [`SnapshotStatus::Complete`] shows the final content, and
//!    [`SnapshotStatus::Unavailable`] admits the snapshot never landed.
//!    A live run has no snapshot status at all — it is genuinely
//!    streaming, and its tail keeps the old behavior.
//!
//! 2. **Automation labeling.** A run dispatched by a custom automation
//!    carries the automation's own name in its metadata. That name, not
//!    any built-in stage key, is the run's display label
//!    ([`run_label`]); the board column key ([`run_column_key`]) is
//!    resolved from explicit stage metadata only — the label text is
//!    never consulted. A custom automation named `verify-nightly-sweep`
//!    thereby keeps its full name everywhere and stays in the column
//!    its metadata names (here: `sweep`); no code path substring-matches
//!    built-in keys.
//!
//! Pure: takes data and returns data — the edges (serve, the store, the
//! worker) do every byte of I/O and hand the results here.

use std::fmt;

/// How far a finished run's archived snapshot has landed (issue #117).
///
/// Tracked per finished run; a live run carries no snapshot status
/// (there is nothing archived to gate on). The payload spells the
/// variants lowercase — `serde`'s `RenameAll` would do, but the JSON is
/// assembled by the edges, so [`SnapshotStatus::as_str`] is the single
/// spelling both the dashboard and the desktop read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotStatus {
    /// The run finished but its archived snapshot is not (or may not be)
    /// fully consumed yet: the transcript is withheld and the view shows
    /// a skeleton or the stored summary instead.
    Pending,
    /// The archived snapshot is fully consumed: the final summary is the
    /// truth and can be shown whole.
    Complete,
    /// No archived snapshot exists for this finished run (the mirror
    /// never landed — a sync failure or a purged log): the view says so
    /// instead of pretending.
    Unavailable,
}

impl SnapshotStatus {
    /// The payload spelling of the status (issue #117): lowercase.
    pub fn as_str(&self) -> &'static str {
        match self {
            SnapshotStatus::Pending => "pending",
            SnapshotStatus::Complete => "complete",
            SnapshotStatus::Unavailable => "unavailable",
        }
    }
}

impl fmt::Display for SnapshotStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What the edges observed about one run's archived snapshot.
///
/// `present` — the mirror file exists under the store's `logs/runs/`;
/// `consumed` — the store knows the mirror landed the whole source file
/// (`Some(true)`), knows it has not (`Some(false)`), or knows nothing
/// because no stamp has been written yet (`None`): an unknown is treated
/// as *not yet consumed*, never as complete — a finished run must not
/// show a partial replay on a guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Snapshot {
    pub present: bool,
    pub consumed: Option<bool>,
}

impl Snapshot {
    /// Nothing known: no mirror, no stamp.
    pub fn absent() -> Snapshot {
        Snapshot {
            present: false,
            consumed: None,
        }
    }

    /// What an ingest pass saw when it synced the mirror: present with a
    /// definite landed-or-not verdict.
    pub fn observed(present: bool, consumed: bool) -> Snapshot {
        Snapshot {
            present,
            consumed: Some(consumed),
        }
    }
}

/// A finished run's snapshot status (issue #117); `None` for a live run,
/// which streams its transcript the old way.
///
/// The inputs are the two truths the fold has: the run finished (its
/// trace carries the `run_finished`), and what the store observed about
/// its archived snapshot ([`Snapshot`]). Derivation:
///
/// - not finished → no status, no gate;
/// - finished, snapshot missing → [`SnapshotStatus::Unavailable`];
/// - finished, snapshot present, not (or unknown) consumed →
///   [`SnapshotStatus::Pending`];
/// - finished, snapshot present and consumed →
///   [`SnapshotStatus::Complete`].
pub fn snapshot_status(finished: bool, snapshot: Snapshot) -> Option<SnapshotStatus> {
    if !finished {
        return None;
    }
    if !snapshot.present {
        return Some(SnapshotStatus::Unavailable);
    }
    match snapshot.consumed {
        Some(true) => Some(SnapshotStatus::Complete),
        _ => Some(SnapshotStatus::Pending),
    }
}

/// Whether a finished run's transcript is withheld behind the gate
/// (issue #117): pending and unavailable runs never render partial
/// transcript replay; a live run (no status) and a completed one do.
pub fn transcript_withheld(status: Option<SnapshotStatus>) -> bool {
    matches!(
        status,
        Some(SnapshotStatus::Pending) | Some(SnapshotStatus::Unavailable)
    )
}

/// A run's display label (issue #117): the automation's own name when
/// the run's metadata carries one, otherwise the built-in fallback the
/// caller computed. The name is used whole — never trimmed into a
/// match, never substring-matched against stage keys. An empty or blank
/// automation name is no name.
pub fn run_label(automation: Option<&str>, fallback: &str) -> String {
    match automation {
        Some(name) if !name.trim().is_empty() => name.trim().to_string(),
        _ => fallback.to_string(),
    }
}

/// The board column key of a run (issue #117): explicit stage metadata
/// when the run carries it, otherwise the caller's board default.
///
/// The display label ([`run_label`]) is deliberately *not* a parameter:
/// resolving a column from label text is the substring-matching bug the
/// issue forbids — `verify-nightly-sweep` must land where its metadata
/// says, not in the Verify column because of its name.
pub fn run_column_key<'a>(stage: Option<&'a str>, board_default: &'a str) -> &'a str {
    match stage {
        Some(key) if !key.trim().is_empty() => key.trim(),
        _ => board_default,
    }
}
