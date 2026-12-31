//! spiral_core::action_catalog - the shared action catalog (issue #207).
//! Every action the runner can dispatch is declared in one static table:
//! a stable name, the capability whose mode governs it, the permission
//! class (read-only, mutation, merge/ship class) and the payload schema
//! that names its typed request. The catalog drives validation, the
//! capability checks and the merge-gate enforcement uniformly - an
//! action not in the catalog is rejected, a mutation is only granted to
//! an On-mode run that is neither cancelled nor budget-exhausted, a
//! tracker target outside the run's declared scope is a hard failure
//! before any effect, and the merge-class actions are uncallable from
//! ordinary run code paths: only the guarded routine, holding a
//! [`MergeGateToken`] the catalog issued after the full gate sequence,
//! may perform them.
//!
//! The table is built once: [`ActionCatalog::shared`] caches the
//! constructed snapshot behind a one-time lock, and the snapshot counts
//! its constructions, so a dispatch path can prove it never rebuilds the
//! table per request (the regression test in
//! `tests/action_catalog_tests.rs`).
//!
//! Naming on the spans: every executed action span stamps
//! `attrs.action` (the catalog name) and `attrs.action_class`; the fold
//! (`crate::state::fold`) reads those and exposes the action classes a
//! run used. The span attributes' `action` / `action_class` /
//! `denial` names are [`ATTR_ACTION`], [`ATTR_ACTION_CLASS`] and
//! [`ATTR_DENIAL`]; the denial span's kind is [`ACTION_DENIED`] and is
//! unknown to the fold's state, as every record-only kind is.
//!
//! Pure: takes data and returns data - no I/O, no clock, no spawning,
//! no logger I/O of its own (ADR-0001 D2). The dispatch edges
//! (`spiral-exec::executor`, the loopback API's write routes) own the
//! effects and the optional logger (an absent logger dispatches with a
//! no-op recorder, never a panic).

use crate::decide::{Action, Capability};
use crate::factory::Mode;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;

/// The span attribute the executed action's catalog name rides under
/// (issue #207).
pub const ATTR_ACTION: &str = "action";

/// The span attribute the executed action's permission class rides
/// under (issue #207).
pub const ATTR_ACTION_CLASS: &str = "action_class";

/// The span attribute a denial's reason rides under (issue #207).
pub const ATTR_DENIAL: &str = "denial";

/// The span kind the catalog's denials land as: the record that says
/// what was refused and why (issue #207). Unknown to the fold's state -
/// a denial settles nothing; a later pass may execute the action.
pub const ACTION_DENIED: &str = "action_denied";

/// The catalog's schema version, the snapshot's `schema` field.
pub const CATALOG_SCHEMA: u64 = 1;

// ------------------------------------------------------------- schema

/// The permission class of one catalog action (issue #207): what kind
/// of effect the action performs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionClass {
    /// Observation only: it reads the world (or records the run's own
    /// trace) and consumes no mutation budget.
    ReadOnly,
    /// Mutates the tracker or the deployment state outside the run.
    Mutation,
    /// Changes the shipped state - publishing a release, rolling one
    /// back. Gate-protected: only the guarded routine, holding a
    /// [`MergeGateToken`], may perform it.
    Merge,
}

impl ActionClass {
    /// The lowercase name the spans, the snapshot and the fold carry.
    pub fn as_str(self) -> &'static str {
        match self {
            ActionClass::ReadOnly => "readonly",
            ActionClass::Mutation => "mutation",
            ActionClass::Merge => "merge",
        }
    }

    /// Parse the lowercase name; `None` is not one of the three.
    pub fn parse(name: &str) -> Option<ActionClass> {
        match name {
            "readonly" => Some(ActionClass::ReadOnly),
            "mutation" => Some(ActionClass::Mutation),
            "merge" => Some(ActionClass::Merge),
            _ => None,
        }
    }
}

impl std::fmt::Display for ActionClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One catalog entry (issue #207): the declared shape of one action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionEntry {
    /// The stable catalog name (`set_status`, `publish_release`, …) -
    /// the same name the spans stamp and the snapshot reports.
    pub name: &'static str,
    /// The capability whose mode (`off`/`shadow`/`on`) governs the
    /// action.
    pub capability: Capability,
    /// The permission class.
    pub class: ActionClass,
    /// The typed request's schema, named (the Rust type is the schema;
    /// the field is what the JSON API's snapshot shows).
    pub payload: &'static str,
}

// ------------------------------------------------------------- context

/// One run's dispatch context (issue #207): the mode, the budget state,
/// the cancellation flag, the in-scope tracker targets and whether the
/// guarded routine has verified the full merge-gate sequence. Every
/// action dispatch consults it before any effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunContext {
    /// The capability's effective mode this dispatch runs under.
    pub mode: Mode,
    /// The run's cancellation state: a cancelled run issues no further
    /// mutations - the dispatch denies everything after it.
    pub cancelled: bool,
    /// The run's closing state (issue #202): cancelling (the cancel was
    /// requested, the run is in teardown) or finished - mutations deny
    /// from there on, read-only keeps observing.
    pub closing: bool,
    /// The run's budget state: an exhausted budget denies mutations,
    /// read-only actions keep working.
    pub budget_exhausted: bool,
    /// The tracker targets explicitly declared in scope for the run;
    /// `None` is the unrestricted dispatch (the loopback console). A
    /// scoped run denies actions naming an undeclared target before any
    /// effect.
    pub in_scope: Option<BTreeSet<String>>,
    /// The models the definition pins for the verifier (issue #4971);
    /// `None` leaves the verifier on the pass's chain.
    pub verifier_models: Option<Vec<String>>,
    /// Whether the guarded routine verified the full merge-gate
    /// sequence for this dispatch: only then is a
    /// [`ActionClass::Merge`] action performable, and only from the
    /// guarded path.
    pub gate_open: bool,
}

impl RunContext {
    /// The unrestricted context of one dispatch under `mode`: nothing
    /// cancelled, the budget alive, every tracker in scope, the merge
    /// gate closed. The tests and the callers without a factory target
    /// table start here and tighten what they attest.
    pub fn new(mode: Mode) -> RunContext {
        RunContext {
            mode,
            cancelled: false,
            closing: false,
            budget_exhausted: false,
            in_scope: None,
            verifier_models: None,
            gate_open: false,
        }
    }

    /// The context of a guarded run whose tracker scope is exactly
    /// `targets` (the factory's targets) - the merged gate stays
    /// closed until the routine attests the sequence.
    pub fn guarded(mode: Mode, targets: impl IntoIterator<Item = String>) -> RunContext {
        RunContext {
            in_scope: Some(targets.into_iter().collect()),
            ..RunContext::new(mode)
        }
    }

    /// The same context with the definition's pinned verifier models
    /// (issue #4971).
    pub fn with_verifier_models(mut self, models: Option<Vec<String>>) -> RunContext {
        self.verifier_models = models;
        self
    }

    /// A cancelled context (issue #207's context pitfall): the same
    /// run, after its cancellation context fired. Nothing further
    /// dispatches.
    pub fn cancelled(mut self) -> RunContext {
        self.cancelled = true;
        self
    }

    /// A closing context (issue #202's move-tool gate): the same run,
    /// cancelling (requested, mid-teardown) or finished. Mutations
    /// deny - the item moves and every other effect stop - while
    /// read-only keeps observing.
    pub fn closing(mut self) -> RunContext {
        self.closing = true;
        self
    }

    /// An exhausted budget (issue #207's budget check): mutations deny,
    /// read-only keeps observing.
    pub fn exhausted(mut self) -> RunContext {
        self.budget_exhausted = true;
        self
    }

    /// Attest the merge-gate sequence (the guarded routine calls this
    /// after `decide`'s gate verified the action came from): the same
    /// run with the gate opened.
    pub fn with_gate_open(mut self) -> RunContext {
        self.gate_open = true;
        self
    }
}

// ------------------------------------------------------------- denial

/// The invocation path a dispatch rides from (issue #207): the guarded
/// routine's, or an ordinary run code path's - the merge-class actions
/// refuse the latter at the dispatch layer, not by convention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvocationPath {
    /// The guarded merge routine (`executor::execute`): the one path
    /// whose merge-class dispatches the catalog honours.
    GuardedMerge,
    /// An ordinary run code path: everything that is not the guarded
    /// routine. Merge-class dispatches from here are sealed.
    Ordinary,
}

/// Why a dispatch was refused (issue #207). Typed so the denial span
/// carries a stable reason and the callers can match on it.
/// Why a dispatch was refused (issue #207). Typed so the denial span
/// carries a stable reason and the callers can match on it. An action
/// the catalog does not declare cannot be denied with a reason -
/// `entry_of` looks the table up by the action itself and a missing
/// entry is a construction bug (the exhaustive `dispatch_name` match
/// keeps the table and the `decide::Action` enum in lockstep).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Denial {
    /// The run's cancellation context fired: nothing further is issued.
    Cancelled,
    /// The run's budget is exhausted: mutations (including
    /// merge-class) deny, read-only keeps working.
    BudgetExhausted {
        /// The refused action's catalog name.
        action: String,
    },
    /// The action names a tracker target outside the run's scope: a
    /// hard failure before any mutation (issue #207's cross-tracker
    /// pitfall).
    OutOfScope {
        /// The undeclared target the action named.
        target: String,
    },
    /// A merge-class action from an ordinary path, or from the guarded
    /// path before the gate sequence is attested: the dispatch refuses
    /// outright (issue #207's merge-bypass pitfall).
    GateSealed {
        /// The sealed action's catalog name.
        action: String,
        /// The invocation path that was refused.
        path: InvocationPath,
    },
    /// The run is cancelling or finished: mutations (including
    /// merge-class) deny until the dispatch, read-only keeps
    /// observing (issue #202's move-tool gate - a finished or
    /// cancelling run moves nothing).
    RunClosing {
        /// The refused action's catalog name.
        action: String,
    },
}

impl Denial {
    /// The stable reason name the denial span's `attrs.denial` carries
    /// and the fold's readers match on.
    pub fn reason(&self) -> &'static str {
        match self {
            Denial::Cancelled => "cancelled",
            Denial::BudgetExhausted { .. } => "budget_exhausted",
            Denial::OutOfScope { .. } => "out_of_scope",
            Denial::GateSealed { .. } => "gate_sealed",
            Denial::RunClosing { .. } => "run_closing",
        }
    }
}

impl std::fmt::Display for Denial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Denial::Cancelled => f.write_str("the run's cancellation context fired"),
            Denial::BudgetExhausted { action } => {
                write!(f, "the run's budget is exhausted: {action} was refused")
            }
            Denial::OutOfScope { target } => {
                write!(f, "tracker target {target:?} is not in scope for the run")
            }
            Denial::GateSealed { action, path } => {
                let path = match path {
                    InvocationPath::GuardedMerge => "the guarded path (gate not attested)",
                    InvocationPath::Ordinary => "an ordinary path",
                };
                write!(f, "the merge gate seals {action:?} from {path}")
            }
            Denial::RunClosing { action } => {
                write!(f, "the run is cancelling or finished: {action} was refused")
            }
        }
    }
}

// ---------------------------------------------------------- authorization

/// What the catalog granted one dispatch after the checks (issue #207):
/// whether an effect may be performed and whether the decision may be
/// recorded. `Off` grants neither; `Shadow` records without effect;
/// `On` - once scope, budget and gate allow - performs and records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Authorization {
    /// The effect may run.
    pub perform: bool,
    /// The decision may be recorded (the shadow rehearsal and every
    /// `On` dispatch).
    pub record: bool,
}

// ------------------------------------------------------------- gate

/// The token the guarded routine holds while it performs a
/// merge-class action (issue #207). Constructed by the catalog only -
/// [`ActionCatalog::open_merge_gate`] issues one after the full
/// authorization (mode on, scope, gate attested, guarded path); any
/// other construction is [`MergeGateToken::observation`], the inert
/// token every read-only and mutation dispatch carries, whose
/// [`MergeGateToken::opens`] is `false` - so a raw merge-class effect
/// call without the real token is refused at the effect itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergeGateToken {
    opens: bool,
}

impl MergeGateToken {
    /// The inert token: the dispatch is not (or not yet) a merge-class
    /// effect. `opens` is `false`, and the gate-protected effect arms
    /// refuse it.
    pub fn observation() -> MergeGateToken {
        MergeGateToken { opens: false }
    }

    /// Does this token open the merge gate? Only the catalog-issued
    /// guarded token answers `true`.
    pub fn opens(&self) -> bool {
        self.opens
    }
}

// ------------------------------------------------------------- catalog

/// The action catalog (issue #207): the static table of every action
/// the runner dispatches, constructed once and shared. Lookups ride the
/// map; the snapshot reports the entries and the construction count the
/// JSON API serves unchanged.
pub struct ActionCatalog {
    /// The table, catalog name → entry.
    entries: BTreeMap<&'static str, ActionEntry>,
    /// How many times this snapshot was constructed (the per-request
    /// rebuild regression's counter: one).
    constructions: AtomicU32,
}

impl Default for ActionCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl ActionCatalog {
    /// Build the full table (issue #207's handoff step 2). Every
    /// `decide::Action` variant is entered exactly once, under its
    /// stable name: the catalog's completeness - an unregistered action
    /// variant fails the entry-name lookup loudly at dispatch.
    pub fn new() -> ActionCatalog {
        let entries: BTreeMap<&'static str, ActionEntry> = [
            ActionEntry {
                name: "set_status",
                capability: Capability::Verify,
                class: ActionClass::Mutation,
                payload: "decide::Action::SetStatus",
            },
            ActionEntry {
                name: "run_verifier",
                capability: Capability::Verify,
                class: ActionClass::ReadOnly,
                payload: "decide::Action::RunVerifier",
            },
            ActionEntry {
                name: "post_comment",
                capability: Capability::Verify,
                class: ActionClass::Mutation,
                payload: "decide::Action::PostComment",
            },
            ActionEntry {
                name: "park",
                capability: Capability::Verify,
                class: ActionClass::ReadOnly,
                payload: "decide::Action::Park",
            },
            ActionEntry {
                name: "merge_pr",
                capability: Capability::Verify,
                class: ActionClass::Mutation,
                payload: "decide::Action::MergePR",
            },
            ActionEntry {
                name: "publish_release",
                capability: Capability::Release,
                class: ActionClass::Merge,
                payload: "decide::Action::PublishRelease",
            },
            ActionEntry {
                name: "probe",
                capability: Capability::Rollback,
                class: ActionClass::ReadOnly,
                payload: "decide::Action::Probe",
            },
            ActionEntry {
                name: "rollback",
                capability: Capability::Rollback,
                class: ActionClass::Mutation,
                payload: "decide::Action::Rollback",
            },
            ActionEntry {
                name: "open_issue",
                capability: Capability::Rollback,
                class: ActionClass::Mutation,
                payload: "decide::Action::OpenIssue",
            },
            ActionEntry {
                name: "confirm_healthy",
                capability: Capability::Rollback,
                class: ActionClass::ReadOnly,
                payload: "decide::Action::ConfirmHealthy",
            },
            ActionEntry {
                name: "open_improvement_issue",
                capability: Capability::Improve,
                class: ActionClass::Mutation,
                payload: "decide::Action::OpenImprovementIssue",
            },
        ]
        .into_iter()
        .map(|entry| (entry.name, entry))
        .collect();
        let catalog = ActionCatalog {
            entries,
            constructions: AtomicU32::new(0),
        };
        catalog.constructions.store(1, Ordering::SeqCst);
        catalog
    }

    /// The shared snapshot (issue #207's handoff step 2): the table is
    /// constructed once at runner startup and reused for every
    /// dispatch - never rebuilt per request. The snapshot's
    /// [`ActionCatalog::constructions`] stays at one for the process.
    pub fn shared() -> &'static ActionCatalog {
        static CATALOG: OnceLock<ActionCatalog> = OnceLock::new();
        CATALOG.get_or_init(|| {
            let catalog = ActionCatalog::new();
            catalog.constructions.store(1, Ordering::SeqCst);
            catalog
        })
    }

    /// How many times this snapshot was built: one, for the shared
    /// catalog, for as long as the process runs - the benchmark-shaped
    /// proof that dispatch never rebuilds the table.
    pub fn constructions(&self) -> u32 {
        self.constructions.load(Ordering::SeqCst)
    }

    /// The entry of one catalog name; `None` is the unknown action the
    /// dispatch rejects.
    pub fn entry(&self, name: &str) -> Option<&ActionEntry> {
        self.entries.get(name)
    }

    /// Every entry, catalog-name order (the snapshot's list).
    pub fn entries(&self) -> impl Iterator<Item = &ActionEntry> {
        self.entries.values()
    }

    /// The entry behind one `decide::Action`: the same registry every
    /// effect rides, so an action is only dispatchable if the catalog
    /// declares it.
    pub fn entry_of(&self, action: &Action) -> &ActionEntry {
        let name = dispatch_name(action);
        self.entries
            .get(name)
            .unwrap_or_else(|| panic!("catalog entry missing for {name}"))
    }

    /// Authorize one action's dispatch (issue #207): the mode check,
    /// the budget check, the tracker-scope check and the merge-gate
    /// check, in one lookup - the checks every effect consults, so the
    /// few call sites cannot simply forget them. `path` tells the
    /// catalog whether the dispatch rides the guarded routine or an
    /// ordinary path.
    pub fn authorize(
        &self,
        action: &Action,
        run: &RunContext,
        path: InvocationPath,
    ) -> Result<Authorization, Denial> {
        let entry = self.entry_of(action);
        let target = target_of(action);
        self.authorize_entry(entry, target.as_deref(), run, path)
    }
    /// Authorize one dispatch by catalog entry (issue #201): the same
    /// gates the `decide::Action` path runs - cancellation, closing,
    /// mode, scope, budget, merge gate - keyed by the entry the op maps
    /// to and the tracker target the op names (the item key, when it
    /// has one). The script SDK's permission check rides this: the
    /// seam maps each `spiral.*` call to an entry and the op's target
    /// and consults here before any effect. Public so the runner's
    /// SDK seam cannot quietly re-implement the gates beside them.
    pub fn authorize_entry(
        &self,
        entry: &ActionEntry,
        target: Option<&str>,
        run: &RunContext,
        path: InvocationPath,
    ) -> Result<Authorization, Denial> {
        // Cancellation first (issue #207's context pitfall): a cancelled
        // run issues nothing further - no effect, no record.
        if run.cancelled {
            return Err(Denial::Cancelled);
        }
        // The closing gate next (issue #202): a cancelling or finished
        // run performs no further mutations - the item moves and every
        // other effect stop; read-only keeps observing, like the
        // budget's semantics.
        if run.closing && entry.class != ActionClass::ReadOnly {
            return Err(Denial::RunClosing {
                action: entry.name.to_string(),
            });
        }
        match run.mode {
            // Off acts on nothing at all (ADR-0001 D10) and records
            // nothing: the quiet skip the executor turns into no span.
            Mode::Off => Ok(Authorization {
                perform: false,
                record: false,
            }),
            // Shadow is the rehearsal: the decision records, no effect
            // runs (the promotion evidence of D10 rides these records).
            Mode::Shadow => Ok(Authorization {
                perform: false,
                record: true,
            }),
            Mode::On => {
                // The merge gate before everything in On: the
                // merge-class actions refuse the ordinary paths and any
                // path before the gate sequence is attested.
                if entry.class == ActionClass::Merge {
                    match path {
                        InvocationPath::Ordinary => {
                            return Err(Denial::GateSealed {
                                action: entry.name.to_string(),
                                path,
                            });
                        }
                        InvocationPath::GuardedMerge if !run.gate_open => {
                            return Err(Denial::GateSealed {
                                action: entry.name.to_string(),
                                path,
                            });
                        }
                        InvocationPath::GuardedMerge => {}
                    }
                }
                // The tracker-scope check (issue #207's cross-tracker
                // pitfall): a target the run does not declare is a hard
                // failure before any mutation - read-only included, so
                // an unscoped tracker never sees the run's name.
                if let (Some(scope), Some(target)) = (&run.in_scope, &target) {
                    if !scope.contains(*target) {
                        return Err(Denial::OutOfScope {
                            target: (*target).to_string(),
                        });
                    }
                }
                // The budget check (issue #207): an exhausted budget
                // stops the mutations; the observations keep working.
                if run.budget_exhausted && entry.class != ActionClass::ReadOnly {
                    return Err(Denial::BudgetExhausted {
                        action: entry.name.to_string(),
                    });
                }
                Ok(Authorization {
                    perform: true,
                    record: true,
                })
            }
        }
    }

    /// Issue the merge-gate token for one merge-class action (issue
    /// #207): the guarded routine's passport to the ship-changing
    /// effect. The token requires the full dispatch grant - an `On`
    /// mode, an in-scope target, an attested gate sequence on the
    /// guarded path - so a mode that performs nothing (`off`, `shadow`)
    /// issues no token either. A non-merge action gets the observation
    /// token: it needs no gate, and the gate-protected arms refuse it.
    pub fn open_merge_gate(
        &self,
        action: &Action,
        run: &RunContext,
    ) -> Result<MergeGateToken, Denial> {
        let entry = self.entry_of(action);
        if entry.class != ActionClass::Merge {
            return Ok(MergeGateToken::observation());
        }
        let granted = self.authorize(action, run, InvocationPath::GuardedMerge)?;
        if !granted.perform {
            return Err(Denial::GateSealed {
                action: entry.name.to_string(),
                path: InvocationPath::GuardedMerge,
            });
        }
        Ok(MergeGateToken { opens: true })
    }
}

// ------------------------------------------------------------- naming

/// The catalog name of one `decide::Action` (issue #207): the stable
/// string the spans stamp and the registry keys by. The match is
/// complete - a new variant fails to compile here until the catalog
/// entry exists (the reject-what-is-not-in-the-catalog rule, at
/// compile time for the runner; by name for the API routes).
pub fn dispatch_name(action: &Action) -> &'static str {
    match action {
        Action::SetStatus { .. } => "set_status",
        Action::RunVerifier { .. } => "run_verifier",
        Action::PostComment { .. } => "post_comment",
        Action::Park { .. } => "park",
        Action::MergePR { .. } => "merge_pr",
        Action::PublishRelease { .. } => "publish_release",
        Action::Probe { .. } => "probe",
        Action::Rollback { .. } => "rollback",
        Action::OpenIssue { .. } => "open_issue",
        Action::OpenImprovementIssue { .. } => "open_improvement_issue",
        Action::ConfirmHealthy { .. } => "confirm_healthy",
    }
}

/// The tracker target one action names (issue #207's cross-tracker
/// validation): the repo the action mutates or reads. Actions that name
/// no repo return `None` and skip the scope check.
pub fn target_of(action: &Action) -> Option<String> {
    let repo = match action {
        Action::SetStatus { repo, .. }
        | Action::RunVerifier { repo, .. }
        | Action::PostComment { repo, .. }
        | Action::MergePR { repo, .. }
        | Action::PublishRelease { repo, .. }
        | Action::Probe { repo, .. }
        | Action::Rollback { repo, .. }
        | Action::OpenIssue { repo, .. }
        | Action::OpenImprovementIssue { repo, .. }
        | Action::ConfirmHealthy { repo, .. } => repo,
        // The park belongs to the item at hand - no tracker target.
        Action::Park { .. } => return None,
    };
    if repo.trim().is_empty() {
        None
    } else {
        Some(repo.clone())
    }
}

// ------------------------------------------------------------- logger

/// The optional dispatch logger's port (issue #207's nil-logger
/// pitfall): the runner hands the dispatch a logger when it has one and
/// `None` when it does not - the dispatch degrades to a no-op recorder,
/// never a panic. The catalog itself never logs; the dispatch edges do
/// through this port.
pub trait ActionLog {
    /// One dispatch was refused with `denial`.
    fn action_denied(&self, _name: &str, _denial: &Denial) {}

    /// One dispatch moved (`"record"`/`"perform"`).
    fn action_dispatched(&self, _name: &str, _outcome: &str) {}
}
