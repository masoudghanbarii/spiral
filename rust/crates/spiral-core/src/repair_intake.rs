//! spiral_core::repair_intake — the main-branch CI-failure repair
//! intake (issue #202).
//!
//! `ci_feedback` (issue #212) follows one pull request's failing checks:
//! a PR has a chain of rounds, an in-flight lock per SHA, an exhausted
//! ceiling. A red run on the *default branch* has no PR to retry — the
//! evidence stopped at the `ci_completed` fact and the failure was
//! invisible to the pipeline. This module closes that gap as one pure
//! decision:
//!
//!   - [`evaluate`], the decision: nothing failed means nothing to do;
//!   - a failure on anything but the configured default branch is not
//!     main-branch work ([`RepairDecision::WrongBranch`]);
//!   - a failure already tracked is skipped ([`RepairDecision::AlreadyTracked`]):
//!     the origin-based dedup keys on (branch, head) — the same failing
//!     commit answered once, and two concurrent intakes see the same
//!     key;
//!   - a repository at its open-repair ceiling reports
//!     [`RepairDecision::RepoLimit`] (`DEFAULT_MAX_OPEN_REPAIRS`), the
//!     anti-task-storm bound;
//!   - otherwise [`RepairDecision::Created`] — the intake record the
//!     edges append ([`created_span`], or the once-per-head
//!     [`capped_span`]).
//!
//! Boundedness is the design: at most [`MAX_FAILED_RUNS`] failing runs
//! ride the span, each name capped at [`MAX_RUN_NAME_CHARS`]; the log
//! detail, when the edge passes one, is bounded by `ci_feedback`'s
//! proven tail cut. Span ids are the same FNV-1a dedup identity every
//! other span rides: an intake computed twice from the same store state
//! has one id, and the store's dedup drops the second append — the
//! per-head lock, no lock file, no lost update (ADR-0001 D4).
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2). The GitHub run read and the store append live at the
//! edges (`spiral ci repair`).

use crate::span::{span_id, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map};

/// The per-repository open-repair ceiling (issue #202): distinct open
/// (branch, head) intakes a repo can carry before new failures on other
/// heads report `repo_limit`. One repair per failing head is the dedup;
/// two concurrent open heads is the cap — a repo whose whole tree breaks
/// per-commit does not become an intake factory.
pub const DEFAULT_MAX_OPEN_REPAIRS: usize = 2;

/// How many failing runs one intake carries into the span, newest
/// first; the rest are dropped (boundedness over completeness — the
/// names that fit are the summary, the runs list stays readable).
pub const MAX_FAILED_RUNS: usize = 5;

/// How long an intake stays open (issue #202), in seconds (the default:
/// one week): a created intake is the repair's record, and a branch
/// whose repair is past the window failed again long enough
/// afterwards to count new — the ceiling counts live intakes only, so
/// two old repairs never fill the cap forever. `0` on an intake reads
/// live (no timestamp to age out; over-dedup is the safe side).
pub const DEFAULT_OPEN_WINDOW_S: usize = 7 * 24 * 3600;

/// One failing run's name ceiling in characters (issue #202): a
/// minified or pathological name never rides the span whole.
pub const MAX_RUN_NAME_CHARS: usize = 120;

/// The span kind a recorded intake carries (issue #202): one per
/// (repo, branch, head) — the id-dedup serializes concurrent intakes.
pub const KIND_CREATED: &str = "repair_intake_created";
/// The span kind the edge appends once a repo's open-repair ceiling is
/// spent for a head: the audit line the operator reads — this failure
/// was seen and capped, not lost.
pub const KIND_CAPPED: &str = "repair_intake_capped";

/// One failing run's summary (issue #202): the check name and the
/// optional bounded detail (a log tail the edge cut before handing it
/// in — [`crate::ci_feedback`]`::tail_lines`/`join_tail` bound it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedRun {
    /// The check / job name.
    pub name: String,
    /// The bounded failing-log tail, when the edge read one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// One already-open repair intake (issue #202): the branch and head
/// the earlier intake recorded, read back from the store's spans, and
/// when the intake was created (`at_s`, epoch seconds; `0` is a
/// timestamp-less record and counts live — the safe side of the dedup).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenRepair {
    /// The branch the repair tracks.
    pub branch: String,
    /// The failing head the repair tracks.
    pub head: String,
    /// When the intake was created (epoch seconds).
    #[serde(default)]
    pub at_s: f64,
}

/// The intake's inputs (issue #202): the failure's origin (repo,
/// branch, head), whether the branch is the repo's default, what
/// failed, and what the store already tracks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntakeInput {
    /// The repository, `owner/name`.
    pub repo: String,
    /// The branch the failure rode.
    pub branch: String,
    /// The repository's default branch — the origin gate.
    pub default_branch: String,
    /// The failing head (a sha, the origin's identity).
    pub head: String,
    /// What failed, newest first.
    pub failed: Vec<FailedRun>,
    /// The repairs already open for the repository.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open: Vec<OpenRepair>,
    /// The open-repair ceiling; `0` keeps [`DEFAULT_MAX_OPEN_REPAIRS`].
    #[serde(default)]
    pub max_open: usize,
    /// The reading moment (epoch seconds) the window ages against.
    #[serde(default)]
    pub now_s: f64,
    /// How long an intake stays open; `0` keeps
    /// [`DEFAULT_OPEN_WINDOW_S`].
    #[serde(default)]
    pub open_window_s: usize,
}

impl IntakeInput {
    /// The ceiling in force (the explicit value wins; `0` falls to
    /// [`DEFAULT_MAX_OPEN_REPAIRS`]).
    pub fn ceiling(&self) -> usize {
        if self.max_open == 0 {
            DEFAULT_MAX_OPEN_REPAIRS
        } else {
            self.max_open
        }
    }

    /// The openness window in force (the explicit value wins; `0`
    /// falls to [`DEFAULT_OPEN_WINDOW_S`]).
    pub fn window(&self) -> usize {
        if self.open_window_s == 0 {
            DEFAULT_OPEN_WINDOW_S
        } else {
            self.open_window_s
        }
    }

    /// The open repairs still live at the reading moment: inside the
    /// window, or without a timestamp at all.
    pub fn live_open(&self) -> Vec<&OpenRepair> {
        let window = self.window() as f64;
        self.open
            .iter()
            .filter(|repair| repair.at_s <= 0.0 || self.now_s - repair.at_s <= window)
            .collect()
    }
}

/// What the intake decided (issue #202). Typed so the CLI prints a
/// stable `decision` name and the callers match on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepairDecision {
    /// A new repair intake was recorded.
    Created,
    /// The same failing origin is already tracked: one repair per
    /// (branch, head).
    AlreadyTracked {
        /// The tracked branch.
        branch: String,
        /// The tracked head.
        head: String,
    },
    /// The repository is at its open-repair ceiling.
    RepoLimit {
        /// The open repairs that filled it.
        open: usize,
    },
    /// The failure rode a non-default branch — CI feedback's PR path
    /// governs those; main-branch intake stays in scope.
    WrongBranch,
    /// Nothing failed: nothing to do.
    NothingFailed,
}

impl RepairDecision {
    /// The stable decision name the JSON line carries.
    pub fn as_str(&self) -> &'static str {
        match self {
            RepairDecision::Created => "created",
            RepairDecision::AlreadyTracked { .. } => "already_tracked",
            RepairDecision::RepoLimit { .. } => "repo_limit",
            RepairDecision::WrongBranch => "wrong_branch",
            RepairDecision::NothingFailed => "nothing_failed",
        }
    }
}

/// Evaluate one main-branch failure against the branch gate, the
/// origin-based dedup and the open-repair ceiling (issue #202). Order
/// is the report's: the nothing-failed and wrong-branch answers come
/// first (no work of any kind), the dedup before the ceiling (a
/// tracked head is a skip even when the repo sits at its cap). Only
/// live open repairs count ([`IntakeInput::live_open`]).
pub fn evaluate(input: &IntakeInput) -> RepairDecision {
    if input.failed.is_empty() {
        return RepairDecision::NothingFailed;
    }
    if input.default_branch.is_empty() || input.branch != input.default_branch {
        return RepairDecision::WrongBranch;
    }
    let open = input.live_open();
    if open
        .iter()
        .any(|repair| repair.branch == input.branch && repair.head == input.head)
    {
        return RepairDecision::AlreadyTracked {
            branch: input.branch.clone(),
            head: input.head.clone(),
        };
    }
    if open.len() >= input.ceiling() {
        return RepairDecision::RepoLimit { open: open.len() };
    }
    RepairDecision::Created
}

/// The failing runs' names as the span carries them: capped to
/// [`MAX_FAILED_RUNS`] entries, each name truncated to
/// [`MAX_RUN_NAME_CHARS`] characters (the newest first — the caller
/// orders its list).
pub fn run_names(failed: &[FailedRun]) -> Vec<String> {
    failed
        .iter()
        .take(MAX_FAILED_RUNS)
        .map(|run| {
            run.name
                .chars()
                .take(MAX_RUN_NAME_CHARS)
                .collect::<String>()
        })
        .collect()
}

/// The created intake's span (issue #202): one per
/// (repo, branch, head) — the span id is the FNV-1a of those three, so
/// two concurrent intakes of the same failing origin compute the same
/// id and the store's dedup keeps one append. Item-less (fleet-level):
/// a default-branch failure belongs to no work item.
pub fn created_span(input: &IntakeInput, ts: &str, factory_version: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("repo".into(), json!(input.repo));
    attrs.insert("branch".into(), json!(input.branch));
    attrs.insert("head".into(), json!(input.head));
    attrs.insert("failed_runs".into(), json!(run_names(&input.failed)));
    attrs.insert("open_repairs".into(), json!(input.open.len()));
    Span::new(
        span_id(
            "repair_intake",
            &format!("{}:{}:{}", input.repo, input.branch, input.head),
        ),
        ts.to_string(),
        None,
        None,
        Stage::Verify,
        KIND_CREATED,
        "ci",
        factory_version,
        attrs,
    )
}

/// The capped head's span (issue #202): the failure was seen and the
/// ceiling refused it. One per head, like the created span — the dedup
/// keeps the first, later repeats of the same failing origin append
/// nothing.
pub fn capped_span(input: &IntakeInput, ts: &str, factory_version: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("repo".into(), json!(input.repo));
    attrs.insert("branch".into(), json!(input.branch));
    attrs.insert("head".into(), json!(input.head));
    attrs.insert("failed_runs".into(), json!(run_names(&input.failed)));
    attrs.insert("open_repairs".into(), json!(input.open.len()));
    attrs.insert("max_open".into(), json!(input.ceiling()));
    Span::new(
        // The origin key with the kind's own suffix: the created and
        // the capped record for one failing origin stay two identities
        // — a capped head never eats a later created span's slot (the
        // CLI reads created spans only for the dedup; the capped line
        // is the separate audit record, still once per head).
        span_id(
            "repair_intake",
            &format!("{}:{}:{}:capped", input.repo, input.branch, input.head),
        ),
        ts.to_string(),
        None,
        None,
        Stage::Verify,
        KIND_CAPPED,
        "ci",
        factory_version,
        attrs,
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn input(failed: Vec<FailedRun>) -> IntakeInput {
        IntakeInput {
            repo: "octo/spiral".into(),
            branch: "master".into(),
            default_branch: "master".into(),
            head: "abc123".into(),
            failed,
            open: Vec::new(),
            max_open: 0,
            now_s: 0.0,
            open_window_s: 0,
        }
    }

    fn failure_from_log(name: &str) -> FailedRun {
        FailedRun {
            name: name.into(),
            detail: Some("error[E0308]: mismatched types".into()),
        }
    }

    #[test]
    fn nothing_failed_and_unknown_answers_report_without_work() {
        let empty = input(Vec::new());
        assert_eq!(evaluate(&empty), RepairDecision::NothingFailed);

        let mut foreign = input(vec![failure_from_log("build")]);
        foreign.branch = "feature/rule".into();
        assert_eq!(evaluate(&foreign), RepairDecision::WrongBranch);

        // An empty default-branch configuration is not "every branch is
        // main": the gate stays closed (a misconfigured intake must not
        // start repairs from any branch).
        let mut unconfigured = input(vec![failure_from_log("build")]);
        unconfigured.default_branch = String::new();
        assert_eq!(evaluate(&unconfigured), RepairDecision::WrongBranch);
    }

    #[test]
    fn the_same_failing_origin_is_deduplicated_and_a_new_head_is_not() {
        let tracked = IntakeInput {
            open: vec![OpenRepair {
                branch: "master".into(),
                head: "abc123".into(),
                at_s: 0.0,
            }],
            ..input(vec![failure_from_log("build")])
        };
        let decision = evaluate(&tracked);
        assert_eq!(
            decision,
            RepairDecision::AlreadyTracked {
                branch: "master".into(),
                head: "abc123".into(),
            }
        );
        // Two concurrent intakes of one failure report the same
        // already-tracked answer — the origin-based dedup keys on
        // (branch, head), never the arrival time.
        assert_eq!(decision, evaluate(&tracked.clone()));

        // A different failing head on the same branch is new work.
        let next = IntakeInput {
            head: "def456".into(),
            ..tracked
        };
        assert_eq!(evaluate(&next), RepairDecision::Created);
    }

    #[test]
    fn a_timed_out_intake_opens_the_next_failure() {
        // The same head outside the window failed again long enough
        // afterwards to count new: the dedup does not hold it.
        let mut aged = IntakeInput {
            now_s: 10.0 * 24.0 * 3600.0,
            open: vec![OpenRepair {
                branch: "master".into(),
                head: "abc123".into(),
                at_s: 100.0,
            }],
            ..input(vec![failure_from_log("build")])
        };
        assert_eq!(evaluate(&aged), RepairDecision::Created);
        // Inside the window the same origin is still tracked.
        aged.now_s = 100.0 + 6.0 * 24.0 * 3600.0;
        assert_eq!(
            evaluate(&aged),
            RepairDecision::AlreadyTracked {
                branch: "master".into(),
                head: "abc123".into()
            }
        );
        // And an intake without a timestamp never ages out.
        aged.now_s = 1000.0 * 24.0 * 3600.0;
        aged.open[0].at_s = 0.0;
        assert!(matches!(
            evaluate(&aged),
            RepairDecision::AlreadyTracked { .. }
        ));
    }

    #[test]
    fn the_open_repair_ceiling_bounded_repeated_failures() {
        // A realistic reading moment (epoch seconds, ~2027): the
        // window ages against it, so the open stamps stay positive.
        let now = 1_800_000_000.0;
        let at_cap = IntakeInput {
            open: vec![
                OpenRepair {
                    branch: "master".into(),
                    head: "aaa".into(),
                    at_s: now - 3600.0,
                },
                OpenRepair {
                    branch: "master".into(),
                    head: "bbb".into(),
                    at_s: now - 7200.0,
                },
            ],
            now_s: now,
            ..input(vec![failure_from_log("build")])
        };
        assert_eq!(
            evaluate(&at_cap),
            RepairDecision::RepoLimit { open: 2 },
            "the default ceiling is two open repairs"
        );
        // An explicit ceiling wins over the default.
        let mut explicit = at_cap.clone();
        explicit.max_open = 1;
        assert_eq!(
            evaluate(&explicit),
            RepairDecision::RepoLimit { open: 2 },
            "the explicit ceiling wins over the default"
        );
        // Aged-out intakes stop filling the ceiling.
        let mut with_stale = at_cap.clone();
        with_stale.open[0].at_s = 0.0;
        with_stale.open[1].at_s = with_stale.now_s - 30.0 * 24.0 * 3600.0;
        assert_eq!(evaluate(&with_stale), RepairDecision::Created);
    }

    #[test]
    fn the_created_span_is_one_identity_per_failing_origin() {
        let span = created_span(&input(vec![failure_from_log("build")]), "ts", "v");
        let again = created_span(&input(vec![failure_from_log("build")]), "ts2", "v");
        assert_eq!(span.id, again.id, "same origin, same span id");
        assert_eq!(span.item, None, "a default-branch failure is fleet-level");
        assert_eq!(span.kind, KIND_CREATED);
        assert_eq!(
            span.attrs.get("failed_runs").unwrap(),
            &json!(["build"]),
            "the span carries the failing runs' names, not their logs"
        );
        // The capped span for the same head is its own kind — and the
        // same id prefix means the dedup key stays per-origin.
        let capped = capped_span(&input(vec![failure_from_log("build")]), "ts", "v");
        assert_eq!(capped.kind, KIND_CAPPED);
        assert_ne!(capped.id, span.id, "the two kinds never share an id");
        // Same (repo, branch, head), same capped id: the audit line is
        // recorded once, repeats dedup away.
        let capped_again = capped_span(&input(vec![failure_from_log("build")]), "ts2", "v");
        assert_eq!(capped.id, capped_again.id);
    }

    #[test]
    fn the_span_summary_stays_bounded() {
        let mut failed: Vec<FailedRun> = (0..12)
            .map(|i| FailedRun {
                name: format!("check-{i}-{}", "x".repeat(MAX_RUN_NAME_CHARS + 40)),
                detail: None,
            })
            .collect();
        failed.reverse();
        let span = created_span(&input(failed), "ts", "v");
        let names: Vec<String> = span
            .attrs
            .get("failed_runs")
            .and_then(|value| value.as_array().cloned())
            .expect("names rode the span")
            .into_iter()
            .map(|value| value.as_str().unwrap_or("").to_string())
            .collect();
        assert_eq!(names.len(), MAX_FAILED_RUNS, "only the newest rides");
        assert!(
            names
                .first()
                .is_some_and(|name| name.starts_with("check-11-")),
            "the newest failing run rides first"
        );
        for name in &names {
            assert!(name.chars().count() <= MAX_RUN_NAME_CHARS);
        }
    }
}
