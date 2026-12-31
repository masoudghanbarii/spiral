//! `spiral retry` - the command line's retry-of surface (issue #3706).
//!
//! The operator twin of `POST /api/runs/{item}/retry` (issue #115, in
//! `spiral-cli/src/serve.rs`): the same pure [`spiral_core::retry::plan`]
//! verdicts, the same `retry_initiated` span, one argument.
//!
//! Argument discipline (issue #3706): presence and blankness are separate
//! facts. A missing value is a usage error; a present but empty or
//! whitespace-only `--retry-of` is refused with its own message **before the
//! store is opened** - a blank reference never degrades into a fresh task,
//! and validation never runs after a dispatch has been requested. A
//! well-formed reference that resolves to no traced run or item is a
//! distinct refusal that starts nothing; a resolvable reference appends the
//! restart signal exactly as the endpoint does.
//!
//! The reference is a work item (`owner/repo#n`) or a run (a bare integer:
//! the number any one item's `run_started` span carries). Exits 0 accepted
//! (one JSON summary line on stdout), 2 refused.

use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::factory_files::load_factory;
use spiral_store::trace::{spiral_home, TraceStore};
use std::path::{Path, PathBuf};

pub(crate) const USAGE: &str = "usage: spiral retry (--retry-of <ref> | <ref>) [--home <dir>] [--root <dir>]\n\nthe command line's retry-of surface (issue #3706): the operator twin of\nPOST /api/runs/{item}/retry - the same verdicts, the same span, no API.\n<ref> is a work item (`owner/repo#n`) or a run (a bare integer any one\nitem's `run_started` span carries). A blank reference is a refusal, not\na new task; an unknown reference starts nothing.\nThe rerun reads the issue body again: its acceptance criteria, when it\nlists any, replace the ones the item was judged on.\nExits 0 accepted (one JSON line), 2 refused.";

/// The refusal exit (the CLI's validation class - `usage` across the CLI).
const REFUSED: i32 = 2;

/// The parsed surface: which spelling carried the reference, and the edges
/// the tests redirect.
struct Args {
    /// `None` = the reference was never passed (an absent surface).
    reference: Option<String>,
    /// `true` = passed through `--retry-of`; `false` = the bare positional.
    via_flag: bool,
    home: PathBuf,
    root: PathBuf,
}

/// Parse the flags before anything else is touched. Every refusal here is
/// terminal: no store open, no dispatch, no lookup.
fn parse_args(repo_root: &Path, flags: &[String]) -> Result<Args, String> {
    let mut args = Args {
        reference: None,
        via_flag: false,
        home: spiral_home(),
        root: repo_root.to_path_buf(),
    };
    let mut positional: Option<String> = None;
    let mut next_value: Option<&'static str> = None;
    for flag in flags {
        match (next_value.take(), flag.as_str()) {
            (Some(key), value) => match key {
                "--retry-of" => {
                    if args.reference.is_some() {
                        return Err(USAGE.to_string());
                    }
                    args.reference = Some(value.to_string());
                    args.via_flag = true;
                }
                "--home" => args.home = PathBuf::from(value),
                "--root" => args.root = PathBuf::from(value),
                _ => unreachable!("only these keys carry values"),
            },
            (None, "--retry-of") => next_value = Some("--retry-of"),
            (None, "--home") => next_value = Some("--home"),
            (None, "--root") => next_value = Some("--root"),
            (None, _other) => {
                if positional.is_some() || args.reference.is_some() {
                    return Err(USAGE.to_string());
                }
                positional = Some(flag.clone());
            }
        }
    }
    if next_value.is_some() {
        return Err(USAGE.to_string());
    }
    if let Some(pos) = positional {
        if args.reference.is_some() {
            return Err(USAGE.to_string());
        }
        args.reference = Some(pos);
    }
    Ok(args)
}

/// Resolve the reference: a work item (`owner/repo#n`) directly, a bare
/// integer as the run number any one item's `run_started` span carries.
/// Returns `Err(message)` for a well-formed-but-unknown reference (a
/// distinct refusal, no lookup ever "falls back to a new task") - the
/// store may already be open at this point, but nothing has been written.
fn resolve_reference(store: &TraceStore, raw: &str) -> Result<ItemRef, String> {
    if let Ok(item) = ItemRef::parse(raw) {
        if store
            .list_items()
            .map_err(|e| format!("{e}"))?
            .contains(&item)
        {
            return Ok(item);
        }
        return Err(format!(
            "unknown reference: no trace carries {raw} - retries start a traced failed run or work item, never a fresh task"
        ));
    }
    if let Ok(run) = raw.parse::<u64>() {
        let traces = store.read_all_items().map_err(|e| format!("{e}"))?;
        for (item, trace) in &traces.traces {
            if trace
                .spans
                .iter()
                .any(|s| s.kind == "run_started" && s.run == Some(run))
            {
                return Ok(item.clone());
            }
        }
        return Err(format!(
            "unknown reference: no traced run {run} - retries start a traced failed run or work item, never a fresh task"
        ));
    }
    Err(USAGE.to_string())
}

/// The subscription-runner flag gate (issue #162), the endpoint's own
/// semantics: a subscription fleet dispatches through the owner's
/// subscription, and a flag-off worker refuses the retry with the named
/// denial - a CLI refusal, not a silent fall-through.
fn subscription_flag_off(root: &Path, spans: &[Span]) -> Option<String> {
    let mut runner: Option<&str> = None;
    for span in spans {
        if span.kind == "queued" || span.kind == "run_started" {
            if let Some(name) = span.attrs.get("runner").and_then(|v| v.as_str()) {
                if !name.is_empty() {
                    runner = Some(name);
                }
            }
        }
    }
    let runner = runner?;
    let Ok((factory, _, _)) = load_factory(root) else {
        return None;
    };
    let fleets = factory.fleet_map();
    let fleet = fleets.get(runner)?;
    if !fleet.subscription {
        return None;
    }
    let Err(denial) = spiral_core::subscription_runner::require_flag_env() else {
        return None;
    };
    Some(format!(
        "the runner `{runner}` dispatches through the subscription - {} ({}); a retry now would have nowhere to go",
        denial.code(),
        spiral_core::subscription_runner::FLAG_OFF_REASON
    ))
}

/// Run the retry command; returns the process exit code. `repo_root` is the
/// factory definition's checkout (the sub-flag gate reads it), `home` the
/// trace store's resolver default.
pub fn run(repo_root: &Path, flags: &[String]) -> i32 {
    run_with(repo_root, flags)
}

/// [`run`] with the root spelled out (the tests' in-process entry).
pub fn run_with(repo_root: &Path, flags: &[String]) -> i32 {
    let args = match parse_args(repo_root, flags) {
        Ok(args) => args,
        Err(usage) => {
            eprintln!(
                "spiral: retry requires exactly one --retry-of reference (or a bare positional)"
            );
            eprintln!("{usage}");
            return REFUSED;
        }
    };
    // A missing value and a blank value are separate facts. Only the
    // missing one is a usage error: a blank `--retry-of` is its own
    // refusal, decided BEFORE the store is opened - a blank reference
    // can never reach dispatch, and no default ever starts a new task.
    let raw = match args.reference.as_deref() {
        None => {
            eprintln!(
                "spiral: retry requires a --retry-of reference (a run number or a work item)"
            );
            eprintln!("{}", USAGE);
            return REFUSED;
        }
        Some(raw) => raw,
    };
    if raw.trim().is_empty() {
        eprintln!(
            "spiral: the retry reference is blank - pass a run number or a work item (owner/repo#n). A blank retry-of never starts a new task"
        );
        return REFUSED;
    }
    let store = match TraceStore::open(&args.home) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("spiral: the trace store failed to open: {e}");
            return REFUSED;
        }
    };
    let item = match resolve_reference(&store, raw) {
        Ok(item) => item,
        Err(message) => {
            eprintln!("spiral: {message}");
            return REFUSED;
        }
    };
    let key = item.to_string();
    let spans = spiral_exec::run_control::trail(&store, &item, &store.fleet_spans());
    if let Some(message) = subscription_flag_off(&args.root, &spans) {
        eprintln!("spiral: {message}");
        return REFUSED;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    match spiral_core::retry::plan(&spans) {
        Ok(plan) => {
            let mut attrs = serde_json::Map::new();
            attrs.insert(
                spiral_core::retry::OF_RUN_ATTR.into(),
                serde_json::json!(plan.of_run),
            );
            if let Some(failed_ts) = plan.failed_ts {
                attrs.insert("failed_ts".into(), serde_json::json!(failed_ts));
            }
            let span = Span::new(
                span_id("spiral", &format!("retry:{key}:{}:{now}", plan.of_run)),
                spiral_core::lifecycle::iso(Some(now)).unwrap_or_else(|| now.to_string()),
                Some(item),
                None,
                Stage::Run,
                spiral_core::retry::RETRY_KIND,
                "spiral",
                "unknown",
                attrs,
            );
            match store.append(&span) {
                Ok(_) => {
                    println!(
                        "{}",
                        serde_json::json!({"ok": true, "item": key, "of_run": plan.of_run, "span": span.id, "state": "queued"})
                    );
                    0
                }
                Err(e) => {
                    eprintln!("spiral: the trace store refused the retry span: {e}");
                    REFUSED
                }
            }
        }
        Err(rejection) => {
            eprintln!("spiral: {} - {}", rejection.code(), rejection.message());
            REFUSED
        }
    }
}
