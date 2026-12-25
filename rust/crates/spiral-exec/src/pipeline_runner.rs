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

use spiral_core::action_catalog::{ActionCatalog, InvocationPath, RunContext};
use spiral_core::factory::Mode;
use spiral_core::pipeline::{
    resolve_script_source, run_pipeline, ChildOutcome, PipelineDefinition, PipelineExecutor,
    PipelineRunResult, PipelineStep, ScriptBudget, ScriptEnd, ScriptRun,
};
use spiral_core::span::ItemRef;
use spiral_script::{
    from_json, lex, parse, to_json, BudgetReason, JsValue, OpError, Outcome, ScriptHost,
};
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

    // ------------------------------------------------------ scripts
    // The script step's seam (issue #201). Both default to the safe
    // refusal: a backend that has not said otherwise never runs a
    // script half-way and never answers an SDK op as an empty success.

    /// The script step's grant: what one script step may take from the
    /// world this run — the ladder mode, the budget envelope and the
    /// run context every op's permission check consults. Default: the
    /// refuser ([`ScriptGrant::refused`]), the ladder off, so a
    /// backend without a script attestation ends script steps loudly.
    fn script_grant(&self) -> ScriptGrant {
        ScriptGrant::refused()
    }

    /// One SDK op's answer from the world. `op` is the seam's op name
    /// (`queue`, `item`, `note`, `metrics`, `verdict`, `park` or
    /// `retry`) and `payload` its JSON arguments. `Ok(value)` is the
    /// world's answer; `Err(why)` a failed op — the interpreter ends
    /// the script with it, never a silently skipped side effect.
    /// Default: the loud refusal (the backend supplies no SDK host).
    fn script_sdk(
        &mut self,
        op: &str,
        payload: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let _ = payload;
        Err(format!(
            "the backend supplies no script SDK host: spiral.{op} has no seam to answer it"
        ))
    }
}

/// The script step's grant (issue #201): what the seam lets one script
/// run take. `mode` is the factory's script ladder — `off` refuses
/// every script step loudly, `shadow` runs reads and rehearses the
/// mutations (no effects, the run's own spans record), `on` runs the
/// scripts with exactly the permissions of the invoking task. The
/// `context` attests the run's own authorization state for the ops'
/// catalog checks; its `mode` should attest the same ladder as
/// `mode` (the step gate reads `mode`, the op gates read `context`).
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptGrant {
    /// The script ladder this run executes under.
    pub mode: Mode,
    /// The budget envelope the interpreter is granted; `None` refuses
    /// every `spiral.*` call (no operations budget was granted).
    pub budget: Option<ScriptBudget>,
    /// The run context the ops' permission checks consult.
    pub context: RunContext,
}

impl ScriptGrant {
    /// The safe default: the ladder off (the step gate refuses the
    /// script loudly before anything runs), the documented budget
    /// envelope (the `[budgets]` defaults: 30 seconds, 200 operations)
    /// and a context under the same off mode.
    pub fn refused() -> ScriptGrant {
        ScriptGrant {
            mode: Mode::Off,
            budget: Some(ScriptBudget {
                seconds: 30.0,
                operations: 200,
            }),
            context: RunContext::new(Mode::Off),
        }
    }
}

/// One SDK op's permission row (issue #201): the catalog entry the op
/// maps to and whether the op reads (a read the shadow rehearsal
/// still performs — observing harms nothing; the mutation rehearses).
/// The table is the seam's whole permission surface: seven ops, one
/// entry each, all permission-checked before any effect.
fn sdk_entry(op: &str) -> Option<(&'static str, bool)> {
    let (entry, read) = match op {
        "queue" => ("probe", true),
        "item" => ("probe", true),
        "note" => ("post_comment", false),
        // metrics appends to the run's own trace — a record, whose
        // class reads: the shadow rehearsal records too.
        "metrics" => ("probe", true),
        "verdict" => ("set_status", false),
        "park" => ("park", false),
        "retry" => ("set_status", false),
        _ => return None,
    };
    Some((entry, read))
}

/// The item key an SDK op names, the target its permission check
/// consults (`None` for the whole-queue and run-record ops).
fn sdk_target(op: &str, payload: &serde_json::Value) -> Option<String> {
    match op {
        "item" | "verdict" | "park" | "retry" => payload
            .get("key")
            .and_then(|key| key.as_str())
            .map(String::from),
        // queue, note and metrics belong to the run itself — no
        // tracker target, the scope check passes them by.
        _ => None,
    }
}

/// The SDK host over the runner's action seam (issue #201): every
/// `spiral.*` call passes its permission gate — the action catalog's
/// gates at the seam — then either forwards to the backend,
/// rehearses (shadow: the mutation is recorded by the run's own
/// script spans and lands nothing) or is denied (the script ends
/// with the denial, never a silent skip).
struct ScriptSdk<'a, 'b> {
    actions: &'a mut dyn PipelineActions,
    grant: &'b ScriptGrant,
    /// The mutation ops the shadow rehearsal absorbed, in order — the
    /// step's outcome message names them.
    rehearsed: Vec<String>,
}

impl ScriptSdk<'_, '_> {
    /// One op's world answer after its permission gate:
    /// `Ok(Some(value))` the backend's answer, `Ok(None)` the emptied
    /// rehearsal (the mutation was recorded as the script's own run
    /// record and performed nothing).
    fn gated(
        &mut self,
        op: &str,
        payload: &serde_json::Value,
    ) -> Result<Option<serde_json::Value>, OpFailure> {
        // The op table first: an op the seam does not name is an
        // interpreter bug — loud, never empty.
        let Some((entry_name, read_only)) = sdk_entry(op) else {
            return Err(OpFailure::failed(format!(
                "the SDK seam names no {op:?} op"
            )));
        };
        let catalog = ActionCatalog::shared();
        let Some(entry) = catalog.entry(entry_name) else {
            return Err(OpFailure::failed(format!(
                "the action catalog names no {entry_name:?} entry for spiral.{op}"
            )));
        };
        let target = sdk_target(op, payload);
        let authorization = match catalog.authorize_entry(
            entry,
            target.as_deref(),
            &self.grant.context,
            InvocationPath::Ordinary,
        ) {
            Ok(authorization) => authorization,
            Err(denial) => return Err(OpFailure::denied(format!("spiral.{op} denied: {denial}"))),
        };
        if authorization.perform || (read_only && authorization.record) {
            // A read observes even in shadow (the class reads); on
            // the ladder, every authorized op reaches the world.
            self.actions
                .script_sdk(op, payload)
                .map(Some)
                .map_err(|why| OpFailure::failed(format!("spiral.{op} failed: {why}")))
        } else if authorization.record {
            // The shadow rehearsal: the op is recorded as the script's
            // own run record (the script spans), the world untouched.
            self.rehearsed.push(op.to_string());
            Ok(None)
        } else {
            // An authorization of neither perform nor record (the
            // ladder off) never reaches the seam — the step gate
            // refuses first. Loud all the same.
            Err(OpFailure::denied(format!(
                "spiral.{op} denied: the script ladder is off"
            )))
        }
    }
}

impl ScriptHost for ScriptSdk<'_, '_> {
    fn queue(&mut self) -> Result<JsValue, OpError> {
        self.gated("queue", &serde_json::json!({}))
            .map(|answer| answer.map(|v| from_json(&v)).unwrap_or(JsValue::Undefined))
            .map_err(|f| f.0)
    }

    fn item(&mut self, key: &str) -> Result<JsValue, OpError> {
        self.gated("item", &serde_json::json!({ "key": key }))
            .map(|answer| answer.map(|v| from_json(&v)).unwrap_or(JsValue::Undefined))
            .map_err(|f| f.0)
    }

    fn note(&mut self, message: &str) -> Result<JsValue, OpError> {
        self.gated("note", &serde_json::json!({ "message": message }))
            .map(|answer| answer.map(|v| from_json(&v)).unwrap_or(JsValue::Undefined))
            .map_err(|f| f.0)
    }

    fn metrics(&mut self, values: &JsValue) -> Result<JsValue, OpError> {
        self.gated("metrics", &to_json(values))
            .map(|answer| answer.map(|v| from_json(&v)).unwrap_or(JsValue::Undefined))
            .map_err(|f| f.0)
    }

    fn verdict(&mut self, key: &str, overall: &str, note: &str) -> Result<JsValue, OpError> {
        self.gated(
            "verdict",
            &serde_json::json!({ "key": key, "overall": overall, "note": note }),
        )
        .map(|answer| answer.map(|v| from_json(&v)).unwrap_or(JsValue::Undefined))
        .map_err(|f| f.0)
    }

    fn park(&mut self, key: &str, reason: &str) -> Result<JsValue, OpError> {
        self.gated("park", &serde_json::json!({ "key": key, "reason": reason }))
            .map(|answer| answer.map(|v| from_json(&v)).unwrap_or(JsValue::Undefined))
            .map_err(|f| f.0)
    }

    fn retry(&mut self, key: &str, reason: &str) -> Result<JsValue, OpError> {
        self.gated(
            "retry",
            &serde_json::json!({ "key": key, "reason": reason }),
        )
        .map(|answer| answer.map(|v| from_json(&v)).unwrap_or(JsValue::Undefined))
        .map_err(|f| f.0)
    }
}

/// A host error's shape at the seam ([`OpError`] with its flag, boxed
/// through the map_err calls).
struct OpFailure(OpError);

impl OpFailure {
    fn denied(message: impl Into<String>) -> Self {
        OpFailure(OpError::denied(message))
    }
    fn failed(message: impl Into<String>) -> Self {
        OpFailure(OpError::failed(message))
    }
}

/// Run one script step through the runner's seam (issue #201): the
/// step's grant, the literal resolver, the embedded interpreter and
/// the SDK host. This is the [`PipelineExecutor::script`] the pure
/// engine calls; the script's spans are the engine's (it folds the
/// returned [`ScriptRun`] into them).
fn run_script_step(actions: &mut dyn PipelineActions, step: &PipelineStep) -> ScriptRun {
    let grant = actions.script_grant();
    let start = std::time::Instant::now();
    // The ladder gate first: off refuses the step loudly — an
    // automation's script must never read as a silent no-op because
    // the factory's mode was never promoted.
    if grant.mode == Mode::Off {
        return ScriptRun {
            outcome: ChildOutcome {
                ran: true,
                pass: false,
                message: Some(
                    "the script ladder is off: pipeline script steps are refused until the \
                     factory's [modes].script promotes to shadow or on (issue #201)"
                        .into(),
                ),
            },
            ops_used: 0,
            elapsed_s: 0.0,
            ended: ScriptEnd::Error,
            budget: grant.budget,
        };
    }
    // The budget the interpreter is granted: a grant without one lets
    // no SDK call leave the script (the interpreter's own refusal).
    let budget = grant.budget;
    // The source resolves at run time too (a hand-mutated store
    // document cannot smuggle it past the definition validation).
    let Some(source) = step.script.as_deref() else {
        return ScriptRun {
            outcome: ChildOutcome {
                ran: false,
                pass: false,
                message: Some("the script step carries no script source".into()),
            },
            ops_used: 0,
            elapsed_s: start.elapsed().as_secs_f64(),
            ended: ScriptEnd::Error,
            budget,
        };
    };
    let resolved = match resolve_script_source(source, &step.inputs) {
        Ok(resolved) => resolved,
        Err(reason) => {
            return ScriptRun {
                outcome: ChildOutcome {
                    ran: true,
                    pass: false,
                    message: Some(format!("the script source does not resolve: {reason}")),
                },
                ops_used: 0,
                elapsed_s: start.elapsed().as_secs_f64(),
                ended: ScriptEnd::Error,
                budget,
            }
        }
    };
    // The interpreter: lex, parse, run. A malformed source ends the
    // step loudly; the engine folds the ended kind into its spans.
    let (result, ended, rehearsed) = match lex(&resolved) {
        Ok(tokens) => match parse(&tokens) {
            Ok(program) => {
                let mut sdk = ScriptSdk {
                    actions,
                    grant: &grant,
                    rehearsed: Vec::new(),
                };
                let result = spiral_script::run(
                    &program,
                    &mut sdk,
                    std::collections::BTreeMap::new(),
                    budget,
                    || start.elapsed().as_secs_f64(),
                );
                let ended = match result.outcome {
                    Outcome::Finished(_) => ScriptEnd::Finished,
                    Outcome::Budget(_) => ScriptEnd::Budget,
                    Outcome::Error(_) => ScriptEnd::Error,
                };
                (result, ended, sdk.rehearsed)
            }
            Err(reason) => {
                return ScriptRun {
                    outcome: ChildOutcome {
                        ran: true,
                        pass: false,
                        message: Some(format!("the script does not parse: {reason}")),
                    },
                    ops_used: 0,
                    elapsed_s: start.elapsed().as_secs_f64(),
                    ended: ScriptEnd::Error,
                    budget,
                }
            }
        },
        Err(reason) => {
            return ScriptRun {
                outcome: ChildOutcome {
                    ran: true,
                    pass: false,
                    message: Some(format!("the script does not lex: {reason}")),
                },
                ops_used: 0,
                elapsed_s: start.elapsed().as_secs_f64(),
                ended: ScriptEnd::Error,
                budget,
            }
        }
    };
    let (message, pass) = match &result.outcome {
        Outcome::Finished(_) => {
            let message = match &grant.mode {
                Mode::Shadow => Some(format!(
                    "the script ran as a shadow rehearsal: no effects performed, the {} \
                     mutation call{} recorded by the run's own spans",
                    rehearsed.len(),
                    if rehearsed.len() == 1 {
                        " was"
                    } else {
                        "s were"
                    }
                )),
                _ => None,
            };
            (message, true)
        }
        Outcome::Error(reason) => (
            Some(format!(
                "the script failed: {reason} — the step and the run stop with it"
            )),
            false,
        ),
        Outcome::Budget(BudgetReason::Seconds) => (
            Some(format!(
                "the script hit its {}-second ceiling: the run stops there, never a hang",
                budget
                    .expect("a granted budget precedes a budget ending")
                    .seconds
            )),
            false,
        ),
        Outcome::Budget(BudgetReason::Operations) => (
            Some(format!(
                "the script hit its {}-operation ceiling: the run stops there, never a hang",
                budget
                    .expect("a granted budget precedes a budget ending")
                    .operations
            )),
            false,
        ),
    };
    ScriptRun {
        outcome: ChildOutcome {
            ran: true,
            pass,
            message,
        },
        ops_used: result.ops_used,
        elapsed_s: start.elapsed().as_secs_f64(),
        ended,
        budget,
    }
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
    fn script(&mut self, step: &PipelineStep) -> ScriptRun {
        run_script_step(self.actions, step)
    }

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
            Ok(AppendStatus::Superseded) => {}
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
