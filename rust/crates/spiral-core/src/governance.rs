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
//! The improvement pillars ([`PILLARS`], [`select_pillar`]) are the
//! ranked quality dimensions the improve loop names its work by: the
//! agent picks the highest-ranked pillar with open opportunities, so
//! priority is code, not taste. The improvement-PR protocol
//! ([`Proposal`], [`intake_verdict`], [`intake_span`]) is the intake
//! gate: a change not driven by an external issue travels as a
//! proposal block in its pull-request body, names one lane, the
//! invariant it serves, the pillar it improves, its evidence and its
//! self-assessment — and the verdict is fail-closed: anything the
//! block does not prove is rejected.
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

use crate::factory::Mode;
use crate::runner::runner_span;
use crate::span::{ItemRef, Span};
use serde::{Deserialize, Serialize};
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
    /// The test bodies the diff added that assert on nothing: a new
    /// test whose first window carries no assertion marker exists to
    /// satisfy a coverage number, not to verify behavior (issue #180,
    /// handoff 4). The runner's `-U0` patch scan counts them; a moved
    /// test whose assertion landed with it is not padding.
    pub padding_tests: u64,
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
    } else if summary.removed_asserts > 0 || summary.padding_tests > 0 {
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
        ChurnClass::CoveragePadding => {
            "the diff weakens the tests: assertions deleted, or test bodies with none"
        }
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
    attrs.insert("padding_tests".into(), json!(summary.padding_tests));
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

// ------------------------------------------------------------------ pillars

/// The improvement pillars (issue #180, handoff 3), ranked — the file
/// order is the priority. These are the canonical names GOVERNANCE.md
/// spells under "The pillars, ranked"; the intake protocol's pillar
/// names must land here, and the doc-consistency regression test keeps
/// the two lists from drifting apart. The gate, the stop rule and the
/// intake all answer to pillar 3 ("substance"): churn is its failure
/// mode.
pub const PILLARS: [&str; 5] = [
    "correctness",
    "coverage",
    "substance",
    "bounded-slice",
    "evidence",
];

/// A pillar's rank: 0 is the top priority, `None` a name no pillar
/// spells (the intake rejects such a name — fail closed).
pub fn pillar_rank(name: &str) -> Option<usize> {
    PILLARS.iter().position(|pillar| *pillar == name)
}

/// The highest-ranked pillar that still has open opportunities
/// (issue #180, handoff 3): the improve loop's work selector. `open`
///
/// is the `(pillar, open_count)` pairs the fleet's queues name; a
/// pillar no queue names and a count of zero are both "no
/// opportunities". `None` when no ranked pillar has any: the fleet
/// has nothing aligned to pick — park, do not churn. Unknown names
/// are never ranked opportunities: taste is not a pillar.
pub fn select_pillar(open: &[(String, u64)]) -> Option<&'static str> {
    let mut best: Option<(usize, &'static str)> = None;
    for (name, count) in open {
        if *count == 0 {
            continue;
        }
        if let Some(rank) = pillar_rank(name) {
            let better = match best {
                None => true,
                Some((best_rank, _)) => rank < best_rank,
            };
            if better {
                best = Some((rank, PILLARS[rank]));
            }
        }
    }
    best.map(|(_, pillar)| pillar)
}

// ------------------------------------------------------- intake protocol

/// The improvement-PR protocol's lanes (issue #180, GOVERNANCE.md "One
/// protocol per class of change"): each frozen-plumbing relaxation
/// travels in exactly one, and a body naming two is intake-rejected —
/// the lanes' rules never share a proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    /// Lane `frozen-path`: the proposal relaxes or extends a G1 frozen
    /// path. Serves G1.
    FrozenPath,
    /// Lane `budget-raise`: raises a G7 quality budget. Serves G7.
    BudgetRaise,
    /// Lane `gate-constant`: moves a gate constant (the ceilings and
    /// sweeps of G3–G5). Serves the moved gate.
    GateConstant,
}

impl Lane {
    /// The label the proposal block and the span attrs spell.
    pub fn as_str(self) -> &'static str {
        match self {
            Lane::FrozenPath => "frozen-path",
            Lane::BudgetRaise => "budget-raise",
            Lane::GateConstant => "gate-constant",
        }
    }

    /// The lane behind a block's `lane:` value; `None` elsewhere.
    pub fn from_label(label: &str) -> Option<Lane> {
        match label.trim() {
            "frozen-path" => Some(Lane::FrozenPath),
            "budget-raise" => Some(Lane::BudgetRaise),
            "gate-constant" => Some(Lane::GateConstant),
            _ => None,
        }
    }

    /// The label every `lane:` value the lane accepts must spell.
    pub const LABELS: [&'static str; 3] = ["frozen-path", "budget-raise", "gate-constant"];

    /// The invariants a proposal in this lane must name (issue #180:
    /// "named intent"): `budget-raise` serves G7, `frozen-path` G1,
    /// `gate-constant` one of the constants' gates G3/G4/G5.
    pub fn serves(self) -> &'static [&'static str] {
        match self {
            Lane::FrozenPath => &["G1"],
            Lane::BudgetRaise => &["G7"],
            Lane::GateConstant => &["G3", "G4", "G5"],
        }
    }
}

/// The governance block a pull-request body carries for the protocol
/// (issue #180, handoff 8) — the machine-readable marker the intake
/// reads:
///
/// ```text
/// <!-- governance-proposal
/// lane: budget-raise
/// invariants: [G7]
/// pillar: correctness
/// evidence: panicking_calls 2476 -> 2501 measured by quality capture
/// self-assessment: the test additions carry the verdict, worth the
///   count; the gate constants and the frozen paths are untouched
/// gate-report: substantive — 5 files, 210 added lines, no churn rule bit
/// -->
/// ```
///
/// A body without the block is not a proposal: intake rejects it
/// (fail closed). The comment's HTML shape survives GitHub rendering
/// untouched, the same trick the provenance marker rides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    /// The block's named lane, already labelled.
    pub lane: Lane,
    /// The invariants the block names (`G1`…), as the body spelled
    /// them, order kept.
    pub invariants: Vec<String>,
    /// The pillar the block names; a name no pillar spells stays a
    /// string here and fails [`intake_verdict`] — the words are data
    /// before they are verdicts.
    pub pillar: String,
    /// The evidence line.
    pub evidence: String,
    /// The self-assessment.
    pub self_assessment: String,
    /// How the anti-churn ladder treated the diff itself.
    pub gate_report: String,
    /// Whether the block named more than one lane (the protocol's
    /// mixed-lanes rule) — [`intake_verdict`] rejects it.
    pub mixed_lanes: bool,
}

impl Proposal {
    /// A proposal without a block: parseable nowhere, verdict `None`.
    /// The marker line the [`parse_proposal`] looks for.
    pub const MARKER: &'static str = "<!-- governance-proposal";
}

/// The proposal block one pull-request body carries, as the protocol
/// defines it. The block sits in an HTML comment (`<!--` … `-->`);
/// the reader takes the first `<!-- governance-proposal` line to the
/// matching `-->`, and every non-empty line in between whose first
/// colon separates a known key from its value. Keys, verbatim:
/// `lane`, `invariants`, `pillar`, `evidence`, `self-assessment`,
/// `gate-report`. A `lane:` line beyond the first names a second
/// lane — the mixed-lanes rule bites. `None` when the body carries
/// no block: nothing to judge is not an error here — the caller
/// decides what a missing block means ([`intake_verdict`] is
/// proposal-shaped, so the CLI folds its `None` into the rejection
/// reasons it prints).
pub fn parse_proposal(body: &str) -> Option<Proposal> {
    let start = body.find(Proposal::MARKER)?;
    let rest = &body[start + Proposal::MARKER.len()..];
    let end = match rest.find("-->") {
        Some(end) => end,
        // An unterminated block reads to the end of the body — the
        // reader is forgiving about the closer only.
        None => rest.len(),
    };
    let mut lane: Option<Vec<String>> = None;
    let mut invariants = Vec::new();
    let mut pillar = String::new();
    let mut evidence = String::new();
    let mut self_assessment = String::new();
    let mut gate_report = String::new();
    for line in rest[..end].lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim().to_string();
        match key.trim().to_ascii_lowercase().as_str() {
            "lane" => lane.get_or_insert_with(Vec::new).push(value),
            "invariants" => invariants = split_list(&value),
            "pillar" => pillar = value,
            "evidence" => evidence = value,
            "self-assessment" => self_assessment = value,
            "gate-report" => gate_report = value,
            _ => {}
        }
    }
    let lanes = lane?;
    // The invariants list keeps the body's spelling, `[G1, G7]` and
    // `G1 G7` both reading as two names.
    let parsed = lanes
        .iter()
        .filter_map(|value| Lane::from_label(value))
        .next()?;
    Some(Proposal {
        lane: parsed,
        invariants,
        pillar,
        evidence,
        self_assessment,
        gate_report,
        mixed_lanes: lanes.len() > 1,
    })
}

/// The block's list values (`[G1, G7]`): the brackets and the commas
/// both go; the words stay, in body order.
fn split_list(value: &str) -> Vec<String> {
    value
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect()
}

/// The intake verdict on one proposal (issue #180, handoff 8): the
/// protocol's fail-closed reading. Every rule runs, so one rejected
/// intake carries the full report; `accepted` only when no reason
/// bit. The rules, each the reason when it fails:
///
/// 1. exactly one lane — two, or a name no lane spells, reject;
/// 2. the invariant the lane serves is named (`frozen-path` → G1,
///    `budget-raise` → G7, `gate-constant` → one of G3/G4/G5);
/// 3. the pillar is named and ranked;
/// 4. nothing is empty: evidence, self-assessment and gate-report
///    all carry words.
pub fn intake_verdict(proposal: &Proposal) -> Result<(), Vec<String>> {
    let mut reasons = Vec::new();
    if proposal.mixed_lanes {
        reasons.push("the proposal names more than one lane".to_string());
    }
    let served = proposal.invariants.iter().any(|name| {
        proposal
            .lane
            .serves()
            .contains(&name.to_uppercase().as_str())
    });
    if !served {
        reasons.push(format!(
            "lane {} must name the invariant it serves ({})",
            proposal.lane.as_str(),
            proposal.lane.serves().join(" or ")
        ));
    }
    if pillar_rank(&proposal.pillar).is_none() {
        reasons.push(format!(
            "pillar {:?} is not a ranked pillar ({})",
            proposal.pillar,
            PILLARS.join(", ")
        ));
    }
    if proposal.evidence.trim().is_empty() {
        reasons.push("the proposal names no evidence".to_string());
    }
    if proposal.self_assessment.trim().is_empty() {
        reasons.push("the proposal carries no self-assessment".to_string());
    }
    if proposal.gate_report.trim().is_empty() {
        reasons.push("the proposal carries no gate report".to_string());
    }
    if reasons.is_empty() {
        Ok(())
    } else {
        Err(reasons)
    }
}

/// `governance_intake` (issue #180, handoff 8): the improvement
/// intake's item-side record. The fold reads the `decision` and flips
/// a `Building` item `Failed` on `rejected` (the anti-churn
/// precedent) — a proposal the protocol cannot prove never advances.
/// Routed like [`anti_churn_span`]; the attrs carry the lane, the
/// named invariants and pillar, the decision and the reasons.
///
/// The id hashes the judged record — item, run, proposal and reasons —
/// and never `ts` (ADR-0001 D4): judging the same block again for the
/// same run is one span, however much later the re-run happens.
pub fn intake_span(
    item: &ItemRef,
    run: Option<u64>,
    proposal: &Proposal,
    verdict: &Result<(), Vec<String>>,
    ts: &str,
    factory_version: &str,
) -> Span {
    let reasons: Vec<String> = match verdict {
        Ok(()) => Vec::new(),
        Err(reasons) => reasons.clone(),
    };
    let decision = if reasons.is_empty() {
        "accepted"
    } else {
        "rejected"
    };
    let mut attrs = Map::new();
    attrs.insert("reason".into(), json!("governance-intake"));
    attrs.insert("decision".into(), json!(decision));
    attrs.insert("lane".into(), json!(proposal.lane.as_str()));
    attrs.insert("invariants".into(), json!(proposal.invariants));
    attrs.insert("pillar".into(), json!(proposal.pillar));
    attrs.insert("mixed_lanes".into(), json!(proposal.mixed_lanes));
    attrs.insert("reasons".into(), json!(reasons));
    // JSON keeps the free-text fields apart: no two records share a key.
    let record = json!([
        run,
        proposal.lane.as_str(),
        proposal.invariants,
        proposal.pillar,
        proposal.evidence,
        proposal.self_assessment,
        proposal.gate_report,
        proposal.mixed_lanes,
        reasons,
    ]);
    runner_span(
        format!("governance_intake:{item}:{record}"),
        ts,
        Some(item.clone()),
        run,
        "governance_intake",
        attrs,
        factory_version,
    )
}

/// The `[governance_intake]` table of `factory.toml` (issue #180,
/// handoff 8): the intake gate's arming switch, the modes every
/// capability speaks (ADR-0001 D10). `Off` (and an absent table) is
/// the gate nowhere: the CLI still answers a body read, but records
/// no span and the daemon rejects nothing. `Shadow` is decide + span,
/// no reject. `On` is reject at intake. Unknown keys are an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntakeConfig {
    /// The mode: `off` | `shadow` | `on`.
    #[serde(default)]
    pub mode: Mode,
}

impl Default for IntakeConfig {
    fn default() -> Self {
        IntakeConfig { mode: Mode::Off }
    }
}
