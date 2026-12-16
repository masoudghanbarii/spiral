//! spiral_exec::pipeline_runner — the runner's half of the iterative
//! pipeline loop steps (issue #206): the bridge from the pure loop
//! engine (`spiral_core::pipeline`) to the real executor seam and the
//! trace store.
//!
//! The engine iterates and decides; this module supplies the piece that
//! runs and probes:
//!
//!   - [`PipelineActions`] is the runner's own action seam: one run
//!     action by name, one gate check by name, one workspace
//!     existence probe. The real backend implements it over the work
//!     it does; tests implement it over a script.
//!   - [`CatalogBridge`] wraps that seam in the engine's
//!     [`PipelineExecutor`] and consults the shared action catalog
//!     (issue #207) first: every run action a pipeline names must be a
//!     catalog action. A name the catalog does not hold is an explicit
//!     unsupported outcome — never an empty success (the issue's
//!     pitfall: a pipeline must not parse and then execute as nothing).
//!   - [`run_pipeline_def`] runs one definition through the engine and
//!     appends every span the run produced — the step spans and the
//!     per-iteration `pipeline_loop_iteration` spans (
//!     `attrs.iteration` stamped, issue #206 handoff 2) — to the trace
//!     store, the runner's recording path
//!     (`record_playbook_checks`'s append discipline: a span that
//!     cannot be appended is logged on stderr and the run carries on).

use spiral_core::pipeline::{
    run_pipeline, ChildOutcome, PipelineDefinition, PipelineExecutor, PipelineRunResult,
};
use spiral_core::span::ItemRef;
use spiral_store::trace::{AppendStatus, TraceStore};

/// The runner's action seam (issue #206): what one pipeline step calls
/// into. `Ok(pass)` is the action's outcome; `Err(message)` is an
/// explicit failure or unsupported action — the engine never reads an
/// empty success out of one.
pub trait PipelineActions {
    /// Run one action by name; `Ok(pass)` or `Err(why)`.
    fn run(&mut self, action: &str) -> Result<bool, String>;
    /// Judge one gate check; `passed_runs` is the iteration's run
    /// children's outcomes in body order, so a gate can judge its
    /// iteration.
    fn check(&mut self, check: &str, passed_runs: &[bool]) -> Result<bool, String>;
    /// The workspace existence probe the `file` break condition asks
    /// about.
    fn file_exists(&self, path: &str) -> bool;
}

/// The catalog-checked bridge (issue #206, the pitfall the issue names:
/// a pipeline must never execute as an empty success). The shared
/// action catalog (issue #207) is the vocabulary a pipeline's run
/// actions may speak; a step whose action is not in the catalog is
/// recorded as an explicit unsupported outcome with the reason, and
/// the engine ends the run with it.
pub struct CatalogBridge<'a> {
    actions: &'a mut dyn PipelineActions,
}

impl<'a> CatalogBridge<'a> {
    /// Bridge one action seam through the catalog.
    pub fn new(actions: &'a mut dyn PipelineActions) -> CatalogBridge<'a> {
        CatalogBridge { actions }
    }
}

impl PipelineExecutor for CatalogBridge<'_> {
    fn run(&mut self, action: &str, _iteration: Option<u32>) -> ChildOutcome {
        if spiral_core::action_catalog::ActionCatalog::shared()
            .entry(action)
            .is_none()
        {
            return ChildOutcome {
                ran: false,
                pass: false,
                message: Some(format!(
                    "the action catalog names no {action:?} — pipeline run actions dispatch \
                     catalog actions only (issue #207)"
                )),
            };
        }
        match self.actions.run(action) {
            Ok(pass) => ChildOutcome {
                ran: true,
                pass,
                message: None,
            },
            Err(message) => ChildOutcome {
                ran: false,
                pass: false,
                message: Some(message),
            },
        }
    }

    fn check(&mut self, check: &str, passed_runs: &[bool]) -> ChildOutcome {
        match self.actions.check(check, passed_runs) {
            Ok(pass) => ChildOutcome {
                ran: true,
                pass,
                message: None,
            },
            Err(message) => ChildOutcome {
                ran: false,
                pass: false,
                message: Some(message),
            },
        }
    }

    fn file_exists(&self, path: &str) -> bool {
        self.actions.file_exists(path)
    }
}

/// Run one pipeline definition against the runner's action seam and
/// record every span the run produced — the step spans
/// (`pipeline_step`) and the per-iteration spans
/// (`pipeline_loop_iteration`, `attrs.iteration` stamped). The append
/// discipline is the playbook checks': a span the store refuses is
/// logged on stderr and the run carries on — the run result already
/// holds the outcome, and a store problem is not an action result.
#[allow(clippy::too_many_arguments)]
pub fn run_pipeline_def(
    def: &PipelineDefinition,
    actions: &mut dyn PipelineActions,
    store: &TraceStore,
    item: Option<&ItemRef>,
    run: Option<u64>,
    ts: impl Fn() -> String,
    clock_s: impl Fn() -> f64,
    factory_version: &str,
) -> PipelineRunResult {
    let mut bridge = CatalogBridge::new(actions);
    let result = run_pipeline(def, &mut bridge, item, run, ts, clock_s, factory_version);
    for span in &result.spans {
        match store.append(span) {
            Ok(AppendStatus::Appended) | Ok(AppendStatus::Duplicate) => {}
            Err(e) => {
                eprintln!(
                    "spiral runner: pipeline {} span {}: {e}",
                    def.name, span.kind
                )
            }
        }
    }
    result
}
