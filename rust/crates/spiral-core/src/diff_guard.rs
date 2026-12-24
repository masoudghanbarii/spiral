//! spiral_core::diff_guard — the diff-size guardrail (issue #243). A
//! run the empty-run gate (issue #177) and the anti-churn gate (issue
//! #180) both let through has produced a diff; this gate asks the size
//! question: is the changeset within the operator's reviewable budget?
//! A coding agent off the rails produces changesets no reviewer can
//! carry and full CI cannot afford — the guard refuses them before the
//! pipeline ever opens a pull request (the run's failure record makes
//! the fold fail the item, so the ingest pass never publishes).
//!
//! The gate never reads a repository. Its input is one list of
//! [`ChangeRow`] — the per-path numstat the runner took of the run's
//! worktree diff (`spiral-exec`'s `worktree_numstat`) — and the
//! configuration the factory carries: the counted-lines ceiling (the
//! `[diff_guard]` table's `max_diff_lines`, or 2000) with per-target
//! overrides, and the glob paths whose mechanical churn (lock files,
//! generated snapshots; the `exclude_paths` list, defaulting to the
//! module's own) never counts. The measurement is exclusion-aware:
//! counted sums added plus deleted lines over the rows no glob names,
//! so a lock-file bump alone can never push a changeset over.
//!
//! The verdict ([`Assessment`]) answers `assess`'s call: the counted
//! total, the applied ceiling, whether the changeset is accepted, the
//! top contributors among the counted rows, and the applied exclusion
//! globs — every piece the failure message and the span name, so an
//! operator reads why without digging through logs (pitfall 3).
//!
//! The span ([`diff_size_exceeded_span`]) rides
//! [`crate::runner::runner_span`]'s shape — routed item/run, stage
//! `build`, source `spiral` — and the reason constant
//! ([`DIFF_SIZE_EXCEEDED_REASON`]) is the signature detail the fold,
//! the scorecards and the analysis engine read (`crate::signatures`).
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2); the matcher is the [`crate::ci::glob_match`] the
//! factory's other globs share.

use crate::runner::runner_span;
use crate::span::{ItemRef, Span};
use serde_json::{json, Map};
use std::collections::BTreeMap;

/// The counted-lines ceiling a factory without the `[diff_guard]` table
/// runs under (issue #243 handoff: "a sensible default, for example
/// 2000 lines").
pub const MAX_DIFF_LINES_DEFAULT: u64 = 2_000;

/// The exclusion globs a factory without the table's `exclude_paths`
/// runs under (issue #243 handoff): the common lock and snapshot
/// patterns, spelled as full paths — root and nested — in the
/// [`crate::ci::glob_match`] semantics. A diff line behind one of these
/// is mechanical churn the count never sees.
pub const EXCLUDE_PATHS_DEFAULT: &[&str] = &[
    "package-lock.json",
    "**/package-lock.json",
    "npm-shrinkwrap.json",
    "**/npm-shrinkwrap.json",
    "Cargo.lock",
    "**/Cargo.lock",
    "yarn.lock",
    "**/yarn.lock",
    "pnpm-lock.yaml",
    "**/pnpm-lock.yaml",
    "poetry.lock",
    "**/poetry.lock",
    "uv.lock",
    "**/uv.lock",
    "go.sum",
    "**/go.sum",
    "*.snap",
    "**/*.snap",
    "**/__snapshots__/**",
];

/// The reason a rejected run carries (issue #243): the failure
/// signature the gate, the fold and the analysis engine all spell.
pub const DIFF_SIZE_EXCEEDED_REASON: &str = "diff-size";

/// How many top contributors the assessment keeps for the failure
/// message (the most-loaded few, the note never drowns in).
pub const TOP_CONTRIBUTORS: usize = 3;

/// One path's measured change (issue #243): the two counts one numstat
/// row carries — added and deleted lines. Binary files measure `0/0`:
/// they count a changed file, never reviewable lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeRow {
    /// The path the numstat row measured, as git spells it.
    pub path: String,
    /// The row's added lines.
    pub added: u64,
    /// The row's deleted lines.
    pub deleted: u64,
}

impl ChangeRow {
    /// The row's changed lines: added plus deleted, the ceiling's
    /// currency.
    pub fn lines(&self) -> u64 {
        self.added.saturating_add(self.deleted)
    }
}

/// The guard's verdict on one changeset (issue #243): every piece the
/// failure message and the span name — the counted total (behind the
/// applied exclusions), the ceiling judged against, whether the
/// changeset is accepted, the top contributors among the counted rows
/// and the exclusion globs the count actually applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assessment {
    /// The counted changed lines: the rows' added plus deleted, minus
    /// every row a applied glob excluded.
    pub counted: u64,
    /// The ceiling the count was judged against (the target's override,
    /// or the table's, or the default).
    pub limit: u64,
    /// `false` exactly when the count exceeds the ceiling: the gate's
    /// enforcement is the number, never a score.
    pub accepted: bool,
    /// The counted rows by changed lines, greatest first, capped at
    /// [`TOP_CONTRIBUTORS`] (and free of zero-line rows).
    pub top: Vec<(String, u64)>,
    /// The exclusion globs the count applied (the effective list),
    /// verbatim.
    pub applied_excludes: Vec<String>,
}

impl Assessment {
    /// The failure's note line (issue #243 handoff 5): the actual count,
    /// the configured threshold, the top contributors and the applied
    /// exclusions — actionable, never a generic error code. The runner
    /// comment and the span's `note` both read it.
    pub fn exceeding_note(&self) -> String {
        let top = if self.top.is_empty() {
            "none named (no counted row)".to_string()
        } else {
            self.top
                .iter()
                .map(|(path, lines)| format!("{path} ({lines})"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        format!(
            "the changeset measured {counted} changed lines, above the configured limit \
             {limit} — top contributors: {top} — the count excluded: {excluded}",
            counted = self.counted,
            limit = self.limit,
            top = top,
            excluded = spelled_excludes(&self.applied_excludes),
        )
    }
}

/// The exclusion list spelled for a note (issue #243): every glob
/// verbatim, comma-joined; an empty list reads "none".
fn spelled_excludes(excludes: &[String]) -> String {
    if excludes.is_empty() {
        "none".to_string()
    } else {
        excludes.join(", ")
    }
}

/// The factory's `[diff_guard]` table as the runner's data: the
/// effective ceiling, the effective exclusions and the per-target
/// overrides. The runner (`spiral-exec`) carries one per process; every
/// run's judge asks the effective pieces for its repo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardConfig {
    /// The counted-lines ceiling when the target named no override.
    pub max_diff_lines: u64,
    /// The exclusion globs (the effective list — a table's list, empty
    /// or the module's default).
    pub exclude_paths: Vec<String>,
    /// The per-target ceilings, keyed `owner/name` (issue #243 handoff
    /// 1: "different targets can have different thresholds").
    pub target_overrides: BTreeMap<String, u64>,
}

impl Default for GuardConfig {
    /// The module default (issue #243): 2000 lines, the lock and
    /// snapshot exclusions, no per-target overrides. Zero
    /// configuration, exactly the pre-#243 factory's stance.
    fn default() -> Self {
        GuardConfig {
            max_diff_lines: MAX_DIFF_LINES_DEFAULT,
            exclude_paths: EXCLUDE_PATHS_DEFAULT
                .iter()
                .map(|glob| (*glob).to_string())
                .collect(),
            target_overrides: BTreeMap::new(),
        }
    }
}

impl GuardConfig {
    /// The effective ceiling for one repo (`owner/name`): the target's
    /// override when it named one, the factory/table ceiling otherwise.
    pub fn effective_max(&self, repo: &str) -> u64 {
        self.target_overrides
            .get(repo)
            .copied()
            .unwrap_or(self.max_diff_lines)
    }

    /// The factory's `[diff_guard]` table as the guard's config
    /// (`spiral-cli` wiring, issue #243): the table's ceiling and
    /// exclusions when the table named them, the defaults when it did
    /// not, and every target's `max_diff_lines` override.
    pub fn from_factory(factory: &crate::factory::Factory) -> GuardConfig {
        let mut config = GuardConfig {
            target_overrides: factory
                .target
                .iter()
                .filter_map(|target| target.max_diff_lines.map(|max| (target.repo.clone(), max)))
                .collect(),
            ..GuardConfig::default()
        };
        if let Some(max) = factory.diff_guard.max_diff_lines {
            config.max_diff_lines = max;
        }
        if let Some(paths) = &factory.diff_guard.exclude_paths {
            config.exclude_paths = paths.clone();
        }
        config
    }
}

/// The gate's word: judge one measured changeset (issue #243). The
/// count sums every row no applied glob excludes; the exclusions ride
/// the [`crate::ci::glob_match`] semantics the factory's other globs
/// share (a `**/` segment crosses, a literal `Cargo.lock` matches the
/// root spelling exactly).
pub fn assess(rows: &[ChangeRow], max_diff_lines: u64, excludes: &[String]) -> Assessment {
    let counted: u64 = rows
        .iter()
        .filter(|row| {
            !excludes
                .iter()
                .any(|glob| crate::ci::glob_match(glob, &row.path))
        })
        .map(ChangeRow::lines)
        .sum();
    let mut top: Vec<(String, u64)> = rows
        .iter()
        .map(|row| (row.path.clone(), row.lines()))
        .filter(|(_, lines)| *lines > 0)
        .collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top.truncate(TOP_CONTRIBUTORS);
    Assessment {
        counted,
        limit: max_diff_lines,
        accepted: counted <= max_diff_lines,
        top,
        applied_excludes: excludes.to_vec(),
    }
}

/// `diff_size_exceeded` (issue #243): the gate's verdict on a run whose
/// changeset it refused. Appended after the gate's judge runs (after
/// the build, before anything could publish) — the fold flips a
/// `Building` item `Failed` (the empty-run and anti-churn precedent),
/// so the ingest pass never opens, verifies, reviews or merges on an
/// oversized branch. Routed: `repo`/`issue` → the item, `run_id` → the
/// run. `attrs` keep `reason` (the literal `diff-size` signature), the
/// `counted` total, the `limit` judged against, the applied
/// `excluded` globs, the top contributors and a `note` — the failure's
/// message line (the signature's detail reads the note).
pub fn diff_size_exceeded_span(
    item: &ItemRef,
    run: u64,
    worktree: &str,
    assessment: &Assessment,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("reason".into(), json!(DIFF_SIZE_EXCEEDED_REASON));
    attrs.insert("counted".into(), json!(assessment.counted));
    attrs.insert("limit".into(), json!(assessment.limit));
    attrs.insert(
        "excluded".into(),
        json!(assessment
            .applied_excludes
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()),
    );
    attrs.insert(
        "top".into(),
        json!(assessment
            .top
            .iter()
            .map(|(path, lines)| format!("{path} ({lines})"))
            .collect::<Vec<_>>()),
    );
    attrs.insert("worktree".into(), json!(worktree));
    attrs.insert("note".into(), json!(assessment.exceeding_note()));
    runner_span(
        format!("diff_size_exceeded:{item}:{run}"),
        ts,
        Some(item.clone()),
        Some(run),
        "diff_size_exceeded",
        attrs,
        factory_version,
    )
}
