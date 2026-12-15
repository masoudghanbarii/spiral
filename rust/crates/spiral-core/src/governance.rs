//! spiral_core::governance — the anti-churn gate and the stop rule
//! (issue #180). An agent run the empty-run gate (issue #177) lets
//! through has produced commits; this gate asks the harder question:
//! were the commits substance, or churn? The answer decides whether
//! the run may be accepted and, with the stop rule, when the runner
//! parks an item it keeps failing.
//!
//! The gate never reads a repository. Its input is one [`DiffSummary`]
//! — the five measures the runner took of the run's worktree diff
//! (`spiral-exec`'s `worktree_diff_summary`) — and its output is one
//! [`DiffVerdict`]: one of the five churn classes, whether the diff is
//! accepted, and the one line why. The classification is a fixed
//! ladder of testable rules, first match wins:
//!
//!   1. a diff above the megadiff ceiling ([`MAX_FILES`],
//!      [`MAX_LINES_CHANGED`]) is [`ChurnClass::MegaDiff`] — the
//!      hard ceiling no run may pass;
//!   2. a diff that deletes test assertions or test scaffolding
//!      ([`DiffSummary::removed_asserts`]) is
//!      [`ChurnClass::CoveragePadding`] — an accepted run never
//!      weakens the tests;
//!   3. a purely additive diff whose substance is only type
//!      declarations (at least [`SPECULATIVE_MIN_TYPES`], and short)
//!      is [`ChurnClass::Speculative`] — types declared before
//!      anything exercises them;
//!   4. a trivial diff spread thin (at least [`COSMETIC_MIN_FILES`]
//!      touched by at most [`COSMETIC_MAX_LINES`] lines together) is
//!      [`ChurnClass::Cosmetic`] — a sweep with no behavior change;
//!   5. everything else is [`ChurnClass::Substantive`] — the only
//!      accepted class. The gate only rejects what it can label: a
//!      diff below every churn rule passes, and an unmeasurable
//!      worktree (`None` on the runner's side) never fails a run.
//!
//! The stop rule ([`stop_rule`]) is the runner-loop's park decision:
//! an item whose last `park_after` runs were all rejected by this
//! gate is parked — a churn loop never runs forever.
//!
//! The spans ([`anti_churn_span`], [`governance_parked_span`]) ride
//! [`crate::runner::runner_span`]'s shape — routed item/run, stage
//! `build`, source `spiral` — and the reason constants
//! ([`ANTI_CHURN_REASON`], [`PARKED_REASON`]) are the signature
//! details the fold, the scorecards and the analysis engine read
//! (`crate::signatures`).
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2).

use crate::runner::runner_span;
use crate::span::{ItemRef, Span};
use serde_json::{json, Map};

/// The anti-churn gate's megadiff ceiling: more changed files than
/// this exceeds the slice a run may carry (GOVERNANCE.md invariant G5).
pub const MAX_FILES: u64 = 25;

/// The anti-churn gate's megadiff ceiling in changed lines (added plus
/// removed): more than this is a megadiff (GOVERNANCE.md invariant G5).
pub const MAX_LINES_CHANGED: u64 = 1_500;

/// The cosmetic sweep's floor: a diff touching at least this many
/// files while changing almost nothing is cosmetic (GOVERNANCE.md
/// invariant G4).
pub const COSMETIC_MIN_FILES: u64 = 4;

/// The cosmetic sweep's ceiling on lines: at most this many changed
/// lines across the whole sweep (GOVERNANCE.md invariant G4).
pub const COSMETIC_MAX_LINES: u64 = 8;

/// The speculative declarations' floor: this many new type
/// declarations in a purely additive, short diff — types declared
/// before anything exercises them (GOVERNANCE.md invariant G3).
pub const SPECULATIVE_MIN_TYPES: u64 = 2;

/// The speculative declarations' budget: at most this many added lines
/// per declared type before the diff stops being "just the
/// declarations" (GOVERNANCE.md invariant G3).
pub const SPECULATIVE_MAX_LINES_PER_TYPE: u64 = 12;

/// The stop rule's default: consecutive gate-rejected runs before the
/// runner parks the item (GOVERNANCE.md invariant G6).
pub const DEFAULT_PARK_AFTER_RUNS: usize = 2;

/// The reason a rejected run carries (issue #180): the failure
/// signature the gate, the fold and the analysis engine all spell.
pub const ANTI_CHURN_REASON: &str = "anti-churn";

/// The reason the stop rule's park span carries (issue #180).
pub const PARKED_REASON: &str = "anti-churn-parked";

/// The five measures the runner took of a run's worktree diff. All
/// zero is a diff the runner measured but found empty — the empty-run
/// gate (issue #177) owns that case, so the classifier never sees it
/// in a real run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiffSummary {
    /// The distinct files the diff touches (the numstat line count).
    pub files_changed: u64,
    /// The added lines, all files summed.
    pub lines_added: u64,
    /// The removed lines, all files summed.
    pub lines_removed: u64,
    /// The new type declarations: `struct`/`enum`/`trait`/`type`
    /// definitions on added lines.
    pub new_types: u64,
    /// The deleted lines that carried test assertions or test
    /// scaffolding — the coverage the diff took away.
    pub removed_asserts: u64,
}

impl DiffSummary {
    /// The changed lines: added plus removed, the megadiff ceiling's
    /// input.
    pub fn lines_changed(&self) -> u64 {
        self.lines_added.saturating_add(self.lines_removed)
    }
}

/// The five churn classes a run's diff can carry (issue #180):
/// `Substantive` passes the gate, every other class is the flavour of
/// the churn that failed the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChurnClass {
    /// The diff changes behavior beyond every churn rule — accepted.
    Substantive,
    /// A trivial multi-file sweep (formatting, imports) — no behavior
    /// change.
    Cosmetic,
    /// New types declared, nothing exercising them.
    Speculative,
    /// Test assertions or scaffolding deleted — the tests weakened.
    CoveragePadding,
    /// The diff exceeds the megadiff ceiling.
    MegaDiff,
}

impl ChurnClass {
    /// The class's label, as the spans and the comments spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            ChurnClass::Substantive => "substantive",
            ChurnClass::Cosmetic => "cosmetic",
            ChurnClass::Speculative => "speculative",
            ChurnClass::CoveragePadding => "coverage-padding",
            ChurnClass::MegaDiff => "megadiff",
        }
    }

    /// The class behind a span's `class` label (`anti_churn` span
    /// attrs) — the stop rule's history read. `None` on a label it
    /// does not spell: a history entry of foreign origin is not
    /// evidence either way.
    pub fn from_label(label: &str) -> Option<ChurnClass> {
        match label {
            "substantive" => Some(ChurnClass::Substantive),
            "cosmetic" => Some(ChurnClass::Cosmetic),
            "speculative" => Some(ChurnClass::Speculative),
            "coverage-padding" => Some(ChurnClass::CoveragePadding),
            "megadiff" => Some(ChurnClass::MegaDiff),
            _ => None,
        }
    }

    /// Whether the class is churn: every class but `Substantive` is
    /// — the stop rule's key.
    pub const fn churn(self) -> bool {
        !matches!(self, ChurnClass::Substantive)
    }
}

/// The gate's ceilings, as data: the runner always passes
/// [`ChurnLimits::default()`]; a test may size its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChurnLimits {
    /// The megadiff ceiling in files ([`MAX_FILES`] by default).
    pub max_files: u64,
    /// The megadiff ceiling in changed lines
    /// ([`MAX_LINES_CHANGED`] by default).
    pub max_lines_changed: u64,
}

impl Default for ChurnLimits {
    fn default() -> Self {
        ChurnLimits {
            max_files: MAX_FILES,
            max_lines_changed: MAX_LINES_CHANGED,
        }
    }
}

/// The gate's verdict on one diff: the [`ChurnClass`], whether the run
/// is accepted, and the one line why (the comments and the span's
/// `note` read it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffVerdict {
    /// The diff's classification.
    pub class: ChurnClass,
    /// `false` for every class but `Substantive`: the gate's
    /// enforcement is the class, never a score.
    pub accepted: bool,
    /// The reason line: "why" in the comments and the span.
    pub reason: &'static str,
}

/// The gate's word: classify one measured diff. Fixed ladder, first
/// match wins — see the module's rules; only [`ChurnClass::Substantive`]
/// is accepted.
pub fn classify(summary: &DiffSummary, limits: &ChurnLimits) -> DiffVerdict {
    let lines = summary.lines_changed();
    let class = if summary.files_changed > limits.max_files || lines > limits.max_lines_changed {
        ChurnClass::MegaDiff
    } else if summary.removed_asserts > 0 {
        ChurnClass::CoveragePadding
    } else if summary.new_types >= SPECULATIVE_MIN_TYPES
        && summary.lines_removed == 0
        && summary.lines_added
            <= summary
                .new_types
                .saturating_mul(SPECULATIVE_MAX_LINES_PER_TYPE)
    {
        ChurnClass::Speculative
    } else if summary.files_changed >= COSMETIC_MIN_FILES && lines <= COSMETIC_MAX_LINES {
        ChurnClass::Cosmetic
    } else {
        ChurnClass::Substantive
    };
    let reason = match class {
        ChurnClass::Substantive => "the diff changes behavior beyond every churn rule",
        ChurnClass::MegaDiff => "the diff exceeds the megadiff ceiling (files and changed lines)",
        ChurnClass::CoveragePadding => "the diff deletes test assertions or test scaffolding",
        ChurnClass::Speculative => "the diff only declares new types without exercising them",
        ChurnClass::Cosmetic => "the diff is a trivial multi-file sweep with no behavior change",
    };
    DiffVerdict {
        class,
        accepted: matches!(class, ChurnClass::Substantive),
        reason,
    }
}

/// The stop rule (GOVERNANCE.md invariant G6, issue #180): the
/// runner-loop's park decision. `history` is the item's recent runs'
/// classifications, oldest first, as the runner extracted them from
/// the trail (accepted runs spell `Substantive`, skipped runs are not
/// history). The item parks when the last `park_after` runs were all
/// churn — a run the gate rejected, or a run whose diff the gate
/// could not accept twice in a row never runs a third time.
///
/// `park_after > 0` is required: an unbounded rule is no rule. An
/// empty history never parks.
pub fn stop_rule(history: &[ChurnClass], park_after: usize) -> bool {
    park_after > 0
        && history.len() >= park_after
        && history[history.len() - park_after..]
            .iter()
            .all(|class| class.churn())
}

/// `anti_churn` (issue #180): the gate's verdict on a run whose diff
/// it rejected. Appended after the run's own record, before the item
/// may advance — the fold flips a `Building` item `Failed` (the
/// empty-run precedent) so the ingest pass never opens, verifies,
/// reviews or merges on a churn branch. Routed: `repo`/`issue` → the
/// item, `run_id` → the run. `attrs` keep `reason` (the literal
/// `anti-churn` signature), the `class` label the gate chose, the
/// five measures, the `worktree` the gate read and a `note` — the
/// verdict's reason (the signature's detail reads the note).
pub fn anti_churn_span(
    item: &ItemRef,
    run: u64,
    worktree: &str,
    verdict: &DiffVerdict,
    summary: &DiffSummary,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("reason".into(), json!(ANTI_CHURN_REASON));
    attrs.insert("class".into(), json!(verdict.class.as_str()));
    attrs.insert("files_changed".into(), json!(summary.files_changed));
    attrs.insert("lines_added".into(), json!(summary.lines_added));
    attrs.insert("lines_removed".into(), json!(summary.lines_removed));
    attrs.insert("new_types".into(), json!(summary.new_types));
    attrs.insert("removed_asserts".into(), json!(summary.removed_asserts));
    attrs.insert("worktree".into(), json!(worktree));
    attrs.insert("note".into(), json!(verdict.reason));
    runner_span(
        format!("anti_churn:{item}:{run}"),
        ts,
        Some(item.clone()),
        Some(run),
        "anti_churn",
        attrs,
        factory_version,
    )
}

/// The stop rule's park span (issue #180): kind `parked` — the fold's
/// existing arm folds the item `Parked`, so a parked item is picked up
/// by no re-run — with `reason` `anti-churn-parked`, the recent classes
/// the decision read, the `worktree` the last run's diff sat in and a
/// `note` naming how many runs drove the park. Routed like
/// [`anti_churn_span`].
pub fn governance_parked_span(
    item: &ItemRef,
    run: u64,
    worktree: &str,
    history: &[ChurnClass],
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("reason".into(), json!(PARKED_REASON));
    attrs.insert(
        "classes".into(),
        json!(history
            .iter()
            .map(|class| class.as_str())
            .collect::<Vec<_>>()),
    );
    attrs.insert("worktree".into(), json!(worktree));
    attrs.insert(
        "note".into(),
        json!(format!(
            "the anti-churn stop rule parked the item after {} churn-rejected runs",
            rejected_tail(history)
        )),
    );
    runner_span(
        format!("governance_parked:{item}:{run}"),
        ts,
        Some(item.clone()),
        Some(run),
        "parked",
        attrs,
        factory_version,
    )
}

/// The churn streak the tail of one history carries (issue #180): how
/// many of the most recent runs, walking back, were all rejected by
/// the gate — the number the park span's `note` and the park comment
/// spell. Accepted (`Substantive`) and skipped (unclassified) runs
/// end the streak.
pub fn rejected_tail(history: &[ChurnClass]) -> usize {
    history
        .iter()
        .rev()
        .take_while(|class| class.churn())
        .count()
}
