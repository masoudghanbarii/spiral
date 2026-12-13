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
//!    built-in keys. And a name is spoken, not shown as markup: any
//!    markdown link syntax a name carries is stripped down to its text
//!    ([`plain_label`]), so badges, tooltips and summary lines stay
//!    plain.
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

/// A display label's plain-text form (issue #117): markdown link
/// syntax has no place in the badges, tooltips and summary lines a run
/// label paints — an automation named by a link template (`[nightly
/// sweep](https://…)`) should reach the operator as the name, not the
/// markup. Every complete inline link (`[text](url)`; `![text](url)`
/// for an image) collapses to its text, and a link nested inside a
/// label collapses too; a bracket that never closes (or a `]` not
/// followed by `(`) passes through untouched, so a name that merely
/// looks like markdown keeps every byte. The URL is dropped, never
/// shown: a plain-text context carries what an operator reads. The
/// stripping runs to a fixpoint — one pass per nesting layer — so a
/// crafted `[[[…](…)](…)]` label unwinds without walking the stack
/// (the scanner recurses never: a name is operator data, and depth in
/// the fold is a failure the display must never borrow). Pure.
pub fn plain_label(name: &str) -> String {
    // No `[` is no possible link: the name returns as it came.
    if !name.contains('[') {
        return name.to_string();
    }
    let mut current = name.to_string();
    loop {
        match strip_links_pass(&current) {
            Some(stripped) => current = stripped,
            // A pass that finds no complete link is the fixpoint: the
            // name is as plain as the scanner can make it.
            None => return current,
        }
    }
}

/// One [`plain_label`] pass over `s`: every complete `[…](…)` found is
/// replaced by its label text, and `Some` is returned when anything
/// changed. Nested links collapse one layer per pass (`[[a](u)](v)`
/// names `a` after two), and each changed pass is strictly shorter
/// than its input — every link loses its `](url)` shape — so the loop
/// above always lands. `None` when no complete link remains.
fn strip_links_pass(s: &str) -> Option<String> {
    let s: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut changed = false;
    let mut i = 0;
    while i < s.len() {
        // A link starts at `[` (or `![`, an image). From there the
        // scanner looks for the whole `[label](url)` shape — anything
        // else leaves the characters exactly as they came.
        let image = s[i] == '!' && s.get(i + 1) == Some(&'[');
        if image || s[i] == '[' {
            let bracket = if image { i + 1 } else { i };
            if let Some((label_end, after)) = link_text_end(&s, bracket) {
                let label: String = s[bracket + 1..label_end].iter().collect();
                out.push_str(&label);
                i = after;
                changed = true;
                continue;
            }
        }
        out.push(s[i]);
        i += 1;
    }
    changed.then_some(out)
}

/// Where the `[…](…)` shape opened at `bracket` ends: `Some((label_end,
/// after))` — the label spans `bracket + 1..label_end` and the link
/// closes after `after` — or `None` when the shape never completes.
/// The label may carry nested links; the URL may carry balanced
/// parentheses of its own — anything else is simply not a link.
fn link_text_end(s: &[char], bracket: usize) -> Option<(usize, usize)> {
    let mut depth = 0usize;
    let mut i = bracket + 1;
    while i < s.len() {
        match s[i] {
            '[' => depth += 1,
            ']' if depth == 0 => {
                // A link's `]` is immediately followed by `(`.
                if s.get(i + 1) != Some(&'(') {
                    return None;
                }
                // The URL runs to the balanced `)`.
                let mut parens = 0usize;
                let mut j = i + 2;
                while j < s.len() {
                    match s[j] {
                        '(' => parens += 1,
                        ')' if parens == 0 => return Some((i, j + 1)),
                        ')' => parens -= 1,
                        _ => {}
                    }
                    j += 1;
                }
                return None;
            }
            ']' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    None
}

/// A run's display label (issue #117): the automation's own name when
/// the run's metadata carries one, otherwise the built-in fallback the
/// caller computed. The name is used whole — never trimmed into a
/// match, never substring-matched against stage keys — and rendered as
/// plain text ([`plain_label`]): a name that carries markdown link
/// syntax speaks its text, never its markup. An empty or blank
/// automation name — before or after the stripping — is no name.
pub fn run_label(automation: Option<&str>, fallback: &str) -> String {
    match automation {
        Some(name) => match plain_label(name.trim()) {
            label if !label.trim().is_empty() => label,
            _ => fallback.to_string(),
        },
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
