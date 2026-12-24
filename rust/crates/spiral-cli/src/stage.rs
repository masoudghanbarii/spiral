//! spiral_cli::stage — the stage-action catalog's CLI edge (issue #188).
//!
//! Runners and operators move work items between stages here, through
//! the same pure plan the JSON API's MCP tool surface serves:
//!
//! ```text
//! spiral stage move --item owner/repo#12 --to verifying --run 3 [--from building]
//!                   [--reason "…"] [--urgent] [--scopes "move:owner/repo,move:*"]
//!                   [--root <dir>] [--home <dir>]
//! spiral stage actions
//! spiral stage view --item owner/repo#12 [--home <dir>]
//! ```
//!
//! The verbs are generated from [`spiral_core::stage_action::catalog`],
//! the one typed construction: the merge reachable here is only the
//! guarded one (`--to merged` plans through the merge gate), and a raw
//! merge is on no path this CLI could spell — the action is not in the
//! catalog the verbs come from. The exit codes are the issue's
//! conflict semantics: 3 the 409-style busy/superseded conflict, 2
//! usage, 4 a gate refusal, 1 the store failed.

use serde_json::json;
use spiral_core::span::ItemRef;
use spiral_core::stage_action as sa;
use spiral_store::factory_files::load_factory;
use spiral_store::stage_actions::{StageActionError, StageActor, StageOutcome, StagePolicy};
use spiral_store::trace::spiral_home;
use spiral_store::trace::TraceStore;
use std::path::PathBuf;

/// The exit codes the CLI answers with.
const EXIT_ERROR: i32 = 1;
const EXIT_USAGE: i32 = 2;
const EXIT_CONFLICT: i32 = 3;
const EXIT_REFUSED: i32 = 4;
const EXIT_OK: i32 = 0;

/// Run one stage verb; returns the process exit code.
pub fn run(argv: &[String]) -> i32 {
    match argv.first().map(String::as_str) {
        Some("move") => move_item(&argv[1..]),
        Some("actions") => actions(),
        Some("view") => view_item(&argv[1..]),
        Some(other) => {
            eprintln!(
                "spiral: unrecognized subcommand: stage {other}\n\n{}",
                USAGE_STAGE
            );
            EXIT_USAGE
        }
        None => {
            eprintln!("{}", USAGE_STAGE);
            EXIT_USAGE
        }
    }
}

/// `spiral stage actions`: the generated catalog, in the one typed
/// construction — every action's name, description and input schema
/// (the same list the MCP `tools/list` answer carries; the raw merge
/// is on no list by construction).
fn actions() -> i32 {
    let catalog = sa::catalog();
    let list: Vec<_> = catalog
        .actions
        .iter()
        .map(|action| {
            json!({
                "name": action.name,
                "description": action.description,
                "input_schema": action.input_schema,
            })
        })
        .collect();
    println!("{}", json!({ "ok": true, "actions": list }));
    EXIT_OK
}

/// `spiral stage view`: the item's folded stage, its runs and the
/// newest move's timestamp — the facts a caller needs before it moves.
fn view_item(argv: &[String]) -> i32 {
    let Some(item_text) = flag_value(argv, "--item").map(|it| it.trim().to_string()) else {
        eprint!("{}", USAGE_STAGE);
        return EXIT_USAGE;
    };
    let item = match ItemRef::parse(&item_text) {
        Ok(item) => item,
        Err(_) => {
            eprint!("{}", USAGE_STAGE);
            return EXIT_USAGE;
        }
    };
    let home = match resolve_home(argv) {
        Ok(home) => home,
        Err(code) => return code,
    };
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(_) => {
            eprintln!("spiral stage: trace store open failed");
            return EXIT_ERROR;
        }
    };
    let trace = store.read_item(&item);
    let view = spiral_core::state::fold(&trace.spans);
    println!(
        "{}",
        json!({
            "ok": true,
            "item": item.to_string(),
            "state": view.state.map(sa::state_spelling),
            "runs": view.runs,
            "last_move_ts": trace
                .spans
                .iter()
                .rev()
                .find(|span| span.kind == sa::STAGE_MOVED_KIND)
                .map(|span| span.ts.clone()),
        })
    );
    EXIT_OK
}

/// `spiral stage move`: the typed move.
fn move_item(argv: &[String]) -> i32 {
    let (item, to, run, expected_from) = match move_positionals(argv) {
        Ok(parsed) => parsed,
        Err(_) => {
            eprint!("{}", USAGE_STAGE);
            return EXIT_USAGE;
        }
    };
    let reason =
        flag_value(argv, "--reason").map(|text| text.trim().chars().take(500).collect::<String>());
    let urgent = flag_provided(argv, "--urgent").then_some(true);
    let scopes: Vec<String> = flag_value(argv, "--scopes")
        .map(|text| {
            text.split([',', ' '])
                .filter(|scope| !scope.trim().is_empty())
                .map(|scope| scope.trim().to_string())
                .collect()
        })
        .unwrap_or_else(|| vec!["move:*".into()]);
    let home = match resolve_home(argv) {
        Ok(home) => home,
        Err(code) => return code,
    };
    let policy = match resolve_policy(argv) {
        Ok(policy) => policy,
        Err(code) => return code,
    };
    // The fresh reason and the urgent flag are the request's update
    // fields (omitted = keep, the option-typed update semantics); the
    // reason also rides the span's attrs through the same fields.
    let request = sa::MoveRequest {
        item: item.clone(),
        to,
        expected_from,
        reason: None,
        fields: sa::UpdateFields { urgent, reason },
    };

    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(_) => {
            eprintln!("spiral stage: trace store open failed");
            return EXIT_ERROR;
        }
    };
    match StageActor::open(&home) {
        Ok(actor) => finish(actor, &store, &item, run, &scopes, &request, policy),
        Err(_) => {
            eprintln!("spiral stage: state lock home open failed");
            EXIT_ERROR
        }
    }
}

/// The move's four required facts, parsed and refused whole (a bad
/// `--from` spelling is a usage, not a partial read).
fn move_positionals(
    argv: &[String],
) -> Result<(ItemRef, sa::TargetStage, u64, Option<sa::TargetStage>), ()> {
    let item_text = flag_value(argv, "--item").ok_or(())?;
    let to_text = flag_value(argv, "--to").ok_or(())?;
    let run_text = flag_value(argv, "--run").ok_or(())?;
    let item = ItemRef::parse(item_text.trim()).map_err(|_| ())?;
    let to = sa::TargetStage::parse(to_text.trim()).ok_or(())?;
    let run = run_text.trim().parse::<u64>().map_err(|_| ())?;
    let expected_from =
        flag_value(argv, "--from").and_then(|text| sa::TargetStage::parse(text.trim()));
    Ok((item, to, run, expected_from))
}

/// The shared executor call + exit-code mapping (the 409-style
/// conflict exits 3, a plan refusal 4, the store 1).
fn finish(
    actor: StageActor,
    store: &TraceStore,
    item: &ItemRef,
    run: u64,
    scopes: &[String],
    request: &sa::MoveRequest,
    policy: StagePolicy,
) -> i32 {
    let now = system_now();
    match actor.execute(store, item, run, scopes, request, policy, now, None, None) {
        Ok(outcome) => {
            println!("{}", stage_outcome(&outcome));
            EXIT_OK
        }
        Err(error) => {
            println!(
                "{}",
                json!({
                    "ok": false,
                    "error": stage_error_code(&error),
                    "message": stage_error_message(&error),
                })
            );
            match &error {
                StageActionError::Conflict(_) | StageActionError::Superseded => EXIT_CONFLICT,
                StageActionError::Plan(_) | StageActionError::Cancelled => EXIT_REFUSED,
                StageActionError::Io(_) => EXIT_ERROR,
            }
        }
    }
}

fn stage_outcome(outcome: &StageOutcome) -> serde_json::Value {
    match outcome {
        StageOutcome::Moved {
            item,
            from,
            to,
            span_id,
            run,
            hooks,
        } => json!({
            "ok": true, "result": "moved", "item": item, "from": from, "to": to,
            "span": span_id, "run": run, "hooks": hooks,
        }),
        StageOutcome::Recorded {
            item,
            to,
            span_id,
            run,
        } => json!({
            "ok": true, "result": "recorded", "item": item, "to": to,
            "span": span_id, "run": run, "shadow": true,
        }),
        StageOutcome::Duplicate { item, to } => json!({
            "ok": true, "result": "duplicate", "item": item, "to": to,
        }),
    }
}

fn stage_error_code(error: &StageActionError) -> &'static str {
    match error {
        StageActionError::Conflict(_) => "conflict",
        StageActionError::Superseded => "superseded",
        StageActionError::Plan(refusal) => refusal.code(),
        StageActionError::Io(_) => "io",
        StageActionError::Cancelled => "cancelled",
    }
}

fn stage_error_message(error: &StageActionError) -> String {
    match error {
        StageActionError::Conflict(reason) => {
            format!("the item's state lock is held: {reason}")
        }
        StageActionError::Superseded => {
            "the item's active run moved between the read and the lock — re-read and try again"
                .into()
        }
        StageActionError::Plan(refusal) => match refusal {
            sa::Refusal::Authority(sa::AuthorityRefusal::StaleRun {
                current_run,
                caller_run,
            }) => format!(
                "the caller's run {caller_run} was superseded by run {current_run}; authority is revoked"
            ),
            other => format!("the move was refused: {}", other.code()),
        },
        StageActionError::Io(message) => format!("the store failed: {message}"),
        StageActionError::Cancelled => "the call was cancelled in flight".into(),
    }
}

fn resolve_home(argv: &[String]) -> Result<PathBuf, i32> {
    if let Some(home) = flag_value(argv, "--home") {
        return Ok(PathBuf::from(home));
    }
    Ok(spiral_home())
}

/// The policy from `--root <dir>`'s factory definition (the
/// `[modes] stage` gate and the `[budgets] cooldown_seconds`); no
/// factory on the root is a documented refusal — the catalog is
/// mode-gated, and missing owner data never defaults the gate open.
fn resolve_policy(argv: &[String]) -> Result<StagePolicy, i32> {
    let root = flag_value(argv, "--root")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let toml_path = PathBuf::from(&root).join("factory").join("factory.toml");
    if !toml_path.exists() {
        eprintln!(
            "spiral stage: no factory definition under {} — the stage-action catalog is mode-gated (set [modes] stage = \"on\" in factory/factory.toml)",
            root.display()
        );
        return Err(EXIT_REFUSED);
    }
    match load_factory(&root) {
        Ok((factory, _, _version)) => Ok(StagePolicy {
            capability: factory.modes.stage,
            cooldown_seconds: factory.budgets.cooldown_seconds,
        }),
        Err(error) => {
            eprintln!(
                "spiral stage: the factory definition is invalid: {:?}",
                error.errors
            );
            Err(EXIT_ERROR)
        }
    }
}

fn flag_value(argv: &[String], name: &str) -> Option<String> {
    argv.windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1].clone())
}

fn flag_provided(argv: &[String], name: &str) -> bool {
    argv.iter().any(|flag| flag == name)
}

fn system_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

const USAGE_STAGE: &str = "usage: spiral stage <move|actions|view> [flags]

  spiral stage move --item owner/repo#12 --to verifying --run 3
                    [--from building] [--reason \"...\"] [--urgent]
                    [--scopes \"move:owner/repo,move:*\"] [--root <dir>] [--home <dir>]
  spiral stage actions
  spiral stage view --item owner/repo#12 [--home <dir>]

The stage-action catalog of issue #188: every move plans through the
pure stage-action checks — caller authority (active run + move
scope), the capability mode, the optimistic from-stage, the guarded
merge gate, the per-item cooldown — then appends one transition span
under the item's per-active-run state lock. A held lock is the
409-style conflict of exit code 3, never a wait.
";
