//! spiral-app::worker - the one background thread the app owns (ADR-0001
//! A1): it receives the core's [`Effect`]s, satisfies each by reading the
//! trace store through `spiral-store` and answers with messages over a
//! channel. Since [A5] (issue #31) it also performs the human actions the
//! palette asks for - a comment, a label add or removal - through
//! `spiral-exec`'s `GitHub`, and answers each with a
//! `Msg::ActionFinished` for the toast.
//!
//! Reads only, always (the app never writes spans to the trace store,
//! ADR-0001 D15). The trigger rules are the one exception (issue #131):
//! they are configuration, not spans - creating and deleting rules
//! writes only the `triggers/` artifact's own tables, never the trace
//! files. The manual run (issue #141) takes a third road that keeps the
//! letter of D15: a POST against the serve process's JSON API through
//! `curl` - the endpoint appends the `force_started` span, the intake
//! reconcile turns it into the elevated queue entry, and this thread
//! never writes a store file. Every failure - a missing store, an
//! unreadable directory, a vanished item file, a failed gh call, a
//! serve process that is not up or answers a refusal - becomes an
//! answer the app can show (an empty read, an error toast), never a
//! panic: the app shows "No traces yet. Run `spiral ingest`." and
//! nothing fails.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::time::SystemTime;

use spiral_core::app::{
    detail, factory_view, AutomationsView, DiffFile, Effect, FailureSlice, ItemDetail,
    MergeGateOutcome, MergeGateRuleView, MergeGateView, Msg, PipelinesView, ReactorHealth, RunTail,
    StreamHealth, TriggersCounts, TriggersView, WorktreeDiff, FAILURE_SLICE_BYTES, TAIL_MAX_BYTES,
};
use spiral_core::pipeline::{live_loops, PipelineDefinition};
use spiral_core::run_control::ControlAction;
use spiral_core::running::RunningSnapshot;
use spiral_core::scorecard::{scorecards, Scorecard};
use spiral_core::span::{ts_key, ItemRef, Span};
use spiral_core::state::{fold, ItemView};
use spiral_core::trigger_engine::TriggerRule;
use spiral_core::user_state::{self, RemoteEntry, Upsert, UpsertAnswer, WriteOutcome};
use spiral_exec::github::{GhCli, GhError, GitHub};
use spiral_store::factory_files::load_factory;
use spiral_store::run_logs::{
    anchored_tail, find_log_by_name, find_run_log, log_belongs, snapshot_for_run, tail_lines,
};
use spiral_store::trace::TraceStore;

/// The desktop-control poll (issue #1695): how often the worker's
/// effect wait gives way to a `GET /api/desktop/commands` - every two
/// seconds, well inside the registry's liveness window (a poll IS the
/// heartbeat: it re-stamps every host) and the command TTL, so a
/// delivered command is claimed long before it can expire.
const DESKTOP_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// The reader thread's whole life: one effect per message, one answer per
/// effect, until the app drops its end and the channel closes.
///
/// Between effects the thread gives way to the desktop-control poll
/// (issue #1695): every [`DESKTOP_POLL_INTERVAL`] it polls
/// `GET /api/desktop/commands` - the poll doubles as the host
/// heartbeat - and any claimed command rides to the fold as
/// [`Msg::DesktopCommand`] for the window thread to carry out in the
/// foreground.
pub fn run(home: PathBuf, effects: Receiver<Effect>, out: Sender<Msg>) {
    // The one gh client the actions go through (issue #31); the token is
    // `gh`'s own, found on PATH (ADR-0001 D12).
    let gh = GhCli::default();
    let mut next_poll = std::time::Instant::now();
    let mut folds = FoldCache::default();
    loop {
        // The wait gives way to the desktop-control poll (issue #1695):
        // an idle worker polls every two seconds so a desktop-control
        // command never waits longer than that. `Disconnected` means
        // the app dropped its end: the thread ends with the app, as it
        // always has. A timeout is not an error - it is the poll's cue.
        let effect = match effects.recv_timeout(DESKTOP_POLL_INTERVAL) {
            Ok(effect) => effect,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                poll_desktop_commands(serve_base().as_str(), &out);
                next_poll = std::time::Instant::now();
                continue;
            }
        };
        // After every effect the elapsed-time check re-arms (issue
        // #1695): a busy worker still polls, just less often than the
        // idle one.
        if next_poll.elapsed() >= DESKTOP_POLL_INTERVAL {
            poll_desktop_commands(serve_base().as_str(), &out);
            next_poll = std::time::Instant::now();
        }
        match effect {
            // Each load effect carries the request's supersession token
            // (issue #353); every answer echoes it back so the fold can
            // tell a stale answer from the latest one.
            Effect::LoadItems(token) => match folds.views(&home) {
                // A read that answers (an empty fleet included)
                // refreshes the fold; a failed read keeps the cached
                // list and warns (issue #192) - and a failed read never
                // answers the token, so the spinner keeps turning.
                Some(items) => {
                    let _ = out.send(Msg::ItemsLoaded(spiral_core::supersession::Request::new(
                        token, items,
                    )));
                }
                None => {
                    let _ = out.send(Msg::RefreshFailed(
                        "the trace store could not be read".into(),
                    ));
                }
            },
            Effect::LoadHealth(token) => match load_health(&home, &mut folds) {
                Some(health) => {
                    let _ = out.send(Msg::HealthLoaded(spiral_core::supersession::Request::new(
                        token, health,
                    )));
                }
                None => {
                    let _ = out.send(Msg::RefreshFailed(
                        "the trace store health could not be read".into(),
                    ));
                }
            },
            Effect::LoadDetail(token, item) => {
                let _ = out.send(Msg::DetailLoaded(spiral_core::supersession::Request::new(
                    token,
                    Box::new(load_detail(&home, &item)),
                )));
            }
            // The live active-agent snapshot (issue #1709): the single
            // source of truth the count indicator and the agent sheet both
            // read. Tokenless on purpose - the running stream is tick-driven,
            // not request-driven, so there is no supersession to check; the
            // fold keeps the newest answer wholesale.
            Effect::LoadRunning => {
                let _ = out.send(Msg::RunningLoaded(load_running(&home, &mut folds)));
            }
            // The factory view ([A6], issue #39): the factory files
            // under the repo root (the checkout the app runs in), the
            // whole trace store beside them.
            Effect::LoadFactory(token) => {
                let _ = out.send(load_factory_view(&home, Path::new("."), token));
            }
            // The trigger rules (issue #131): reads answer the screen's
            // view; the create/delete write only the rules table and
            // answer the toast's words both ways.
            Effect::LoadTriggers(token) => {
                let _ = out.send(Msg::TriggersLoaded(
                    spiral_core::supersession::Request::new(token, read_triggers(&home)),
                ));
            }
            // The merge-gate view (issue #235): mode, rules, warnings
            // and recorded outcomes off the traces - reads only, like
            // everything else this thread answers.
            Effect::LoadMergeGate => {
                let _ = out.send(Msg::MergeGateLoaded(read_merge_gate(&home, Path::new("."))));
            }
            // The DORA report (issue #239): the whole store's spans
            // folded into per-repository ISO-week rows - reads only.
            Effect::LoadDora => {
                let _ = out.send(Msg::DoraLoaded(read_dora(&home)));
            }
            // The integrations view (issue #209): the resolved catalog
            // plus the persisted delivery health - reads only.
            Effect::LoadIntegrations => {
                let _ = out.send(Msg::IntegrationsLoaded(read_integrations(&home)));
            }
            Effect::CreateTrigger(rule) => {
                let _ = out.send(Msg::TriggersWritten(create_trigger(&home, &rule)));
            }
            Effect::DeleteTrigger(id) => {
                let _ = out.send(Msg::TriggersWritten(delete_trigger(&home, &id)));
            }
            // The pipeline definitions (issue #206): reads answer the
            // screen's view (definitions plus the live loops the trace
            // folds); the store/delete write only the `pipelines/`
            // artifact and answer the toast's words both ways.
            Effect::LoadPipelines => {
                let _ = out.send(Msg::PipelinesLoaded(read_pipelines(&home)));
            }
            Effect::StorePipeline(definition) => {
                let _ = out.send(Msg::PipelinesWritten(store_pipeline(&home, &definition)));
            }
            Effect::DeletePipeline(name) => {
                let _ = out.send(Msg::PipelinesWritten(delete_pipeline(&home, &name)));
            }
            // The automations panel (issue #1650): the read answers the
            // panel's view - the declared automations with their live
            // state - and the store write performs the plan the CLI's
            // apply would, through the store's own plan/apply path. The
            // read carries the supersession token (pitfall 1's home: a
            // stale answer never overwrites a newer one).
            Effect::LoadAutomations(token) => {
                let _ = out.send(Msg::AutomationsLoaded(
                    spiral_core::supersession::Request::new(token, read_automations(&home)),
                ));
            }
            Effect::StoreAutomation(editing, body) => {
                let _ = out.send(Msg::AutomationsWritten(store_automation(
                    &home,
                    editing.as_deref(),
                    &body,
                )));
            }
            Effect::TailRunLog {
                token,
                item,
                run,
                offset,
            } => {
                let _ = out.send(Msg::RunTailLoaded(spiral_core::supersession::Request::new(
                    token,
                    tail_run_log(&home, &item, run, offset),
                )));
            }
            // The worktree diff read (issue #1567): resolve the item's
            // worktree under the repo checkout and read its diff - the
            // raw-write truth the Diff tab paints.
            Effect::LoadDiff { token, item } => {
                let _ = out.send(Msg::DiffLoaded(spiral_core::supersession::Request::new(
                    token,
                    read_worktree_diff(&home, &item),
                )));
            }
            // The failure panel's anchored window (issue #193): resolve
            // the bare name the fold recorded through `find_log_by_name`
            // and read one bounded window - the file's end (or a
            // page-back's `end`), never a filesystem path on either side.
            Effect::FailureLog { item, name, end } => {
                let _ = out.send(Msg::FailureLogLoaded(Box::new(read_failure_slice(
                    &home, &item, &name, end,
                ))));
            }
            // The human actions ([A5], issue #31): one gh call, one
            // ActionFinished answer - the toast's words both ways.
            Effect::Comment { .. } | Effect::AddLabel { .. } | Effect::RemoveLabel { .. } => {
                if let Some(answer) = run_action(&gh, &effect) {
                    let _ = out.send(answer);
                }
            }
            // The manual run (issue #141): one POST against the serve
            // process's force-start endpoint - the app performs it the
            // way it performs every human action, through a subprocess
            // edge (`curl`), and the trace store is never touched from
            // here. One ForceStartFinished answer, the toast's words
            // both ways.
            Effect::ForceStart { item } => {
                let _ = out.send(Msg::ForceStartFinished {
                    result: force_start(serve_base().as_str(), &item),
                    item,
                });
            }
            // The Stop control (issue #1570): one POST against the serve
            // process's run-control endpoint - the same subprocess edge as
            // the manual run - and the trace store is never touched from
            // here. The endpoint appends the request span; one
            // RunControlFinished answer, the toast's words both ways.
            Effect::RunControl { item, action } => {
                let _ = out.send(Msg::RunControlFinished {
                    result: run_control(serve_base().as_str(), &item, action),
                    item,
                });
            }
            // Operator holds (issue #5965): through the serve JSON API
            // over the curl subprocess edge, like every other human
            // write from the app (ADR-0001 D15). The answer refreshes
            // fleet and detail in the fold.
            Effect::SetHold {
                item,
                kind,
                expires_at_ms,
                reason,
            } => {
                let _ = out.send(Msg::HoldFinished {
                    result: set_hold_request(
                        serve_base().as_str(),
                        &item,
                        kind,
                        expires_at_ms,
                        reason.as_deref(),
                    ),
                    item,
                });
            }
            Effect::ReopenHeld { item } => {
                let _ = out.send(Msg::ReopenHeldFinished {
                    result: reopen_hold_request(serve_base().as_str(), &item),
                    item,
                });
            }
            // The rename (issue #1595): one POST against the serve
            // process's rename endpoint - the same subprocess edge as
            // the manual run - carrying the title and the expected
            // revision. The endpoint appends the `title_renamed` span;
            // this thread never writes a store file. One
            // RenameFinished answer, the toast's words both ways.
            Effect::Rename {
                item,
                title,
                expected_revision,
            } => {
                let _ = out.send(Msg::RenameFinished {
                    result: rename(serve_base().as_str(), &item, &title, expected_revision),
                    item,
                });
            }
            // The desktop-control channel (issue #1695): the
            // folder-open request rides the same subprocess edge - one
            // POST against the serve process's desktop endpoint, one
            // DesktopOpenFinished answer. A request with no live host
            // answers the not-delivered verdict as text.
            Effect::RequestDesktopOpen(path) => {
                let _ = out.send(Msg::DesktopOpenFinished(desktop_open_request(
                    serve_base().as_str(),
                    &path,
                )));
            }
            // The desktop host's announcement (issue #1695): one POST
            // against the serve process's register endpoint - the
            // heartbeat the registry's liveness window watches. Silent
            // either way: a serve that is not up answers on the next
            // poll.
            Effect::RegisterDesktopHost => {
                desktop_register(serve_base().as_str());
            }
            // The desktop result report (issue #1695): the window thread
            // opened the folder (or could not); one POST against the
            // serve process's result endpoint retires the claimed
            // command. Silent either way - the server expires what
            // never arrives.
            Effect::ReportDesktopResult {
                command_id,
                status,
                host,
            } => {
                desktop_result(serve_base().as_str(), &command_id, &status, &host);
            }
            // The rename (issue #1673): one POST against the serve
            // process's alias endpoint - again the subprocess edge, the
            // alias table is written there and never from here. One
            // AliasFinished answer, the toast's words both ways; the
            // answer carries the serve's sentence so the toast can say
            // what happened, not just that it did.
            Effect::SetAlias { item, alias } => {
                let _ = out.send(Msg::AliasFinished(set_alias(
                    serve_base().as_str(),
                    &item,
                    &alias,
                )));
            }
            // The alias table (issue #1673): read straight from the
            // store's table - a read, so the subprocess edge does not
            // apply, exactly like LoadItems and LoadHealth. A missing
            // table is the empty one: the app shows item references
            // until the first rename lands. The answer echoes the
            // request's token (issue #353).
            Effect::LoadAliases(token) => {
                let _ = out.send(Msg::AliasesLoaded(spiral_core::supersession::Request::new(
                    token,
                    load_aliases(&home),
                )));
            }
            // Never reaches this thread: the shell opens the browser from
            // the paint pass ([A5], issue #31). The folder-open effect
            // never reaches this thread either: the window thread opens
            // the folder from the paint pass (issue #1695) - the reader
            // thread only ever talks to the serve process.
            Effect::OpenUrl(_) => {}
            Effect::OpenFolder { .. } => {}
            // The routed live-pane open (issue #1516): the window thread
            // focuses the owning viewport, exactly like the URL and the
            // folder-open above ride the window.
            Effect::RouteLivePane { .. } => {}
            // The onboarding flow's two reads (issue #50): the shells the
            // Shell screen offers and the repos the Project screen lists.
            // Both are answered once, both read-only, both on this thread.
            Effect::LoadShells => {
                let (shells, detected) = crate::discover::shells();
                let _ = out.send(Msg::ShellsFound { shells, detected });
            }
            Effect::ScanProjects => {
                let projects = crate::discover::user_home()
                    .map(|home| crate::discover::scan_projects(&home))
                    .unwrap_or_default();
                let _ = out.send(Msg::ProjectsFound(projects));
            }
            // The user-state store (issue #297): the backend-
            // authoritative preferences. The fetch answers the merge;
            // the upserts answer the reconciliation. Both travel the
            // manual-run road (a curl POST/GET against `spiral serve`),
            // a server that is not up is simply no answer - the fold
            // re-asks on its bounded cadence and parks its writes.
            Effect::LoadUserState => {
                if let Some(entries) = fetch_user_state(serve_base().as_str()) {
                    let _ = out.send(Msg::UserStateLoaded(entries));
                }
            }
            Effect::SaveUserState(upserts) => {
                let outcomes = save_user_state(serve_base().as_str(), &upserts);
                if !outcomes.is_empty() {
                    let _ = out.send(Msg::UserStateSaved(outcomes));
                }
            }
            // The settings file is written on the window thread (the
            // shell's own carry of the fold's effect, issue #50): the
            // reader thread only ever reads, so this arm is a stop.
            Effect::SaveSettings(_) => {}
            // The per-run UI artifact's disposal (issue #1796). The
            // reader thread is the app's dedicated job: the unload runs
            // here, off the state-fold and refresh path, so a slow
            // renderer teardown never delays another work item's
            // transition. The answer carries the item and its
            // generation; the fold re-checks the state before dropping
            // anything.
            Effect::UnloadRunArtifact(item, generation) => {
                dispose_run_artifact(&item, generation);
                let _ = out.send(Msg::ArtifactUnloaded(item, generation));
            }
        }
    }
}

/// Dispose one settled run's UI artifact off the state-fold path (issue
/// #1796).
///
/// Today the per-run artifact is the run view's block buffer plus the
/// tail reader's offset: nothing to free but the memory itself, so the
/// disposal is a bounded wait that lets the operator's settled run's
/// renderer go. When the embedded webview lands, this is where its
/// session is torn down - on this thread, never on the UI thread.
pub fn dispose_run_artifact(_item: &ItemRef, _generation: u64) {
    // The disposal is bounded by construction: no unbounded wait, no
    // lock held across the state fold. A future webview teardown slots
    // in here with its own timeout.
}

/// Perform one human-action effect through GitHub (ADR-0001 A5, issue
/// #31) and shape its answer: success names what was done, failure the
/// error text as is - the toast's words both ways. `None` for the
/// effects that are not human actions (the reader answers those
/// itself).
pub fn run_action(gh: &dyn GitHub, effect: &Effect) -> Option<Msg> {
    match effect {
        Effect::Comment { item, body } => Some(action_answer(
            gh.comment(&repo_full(item), item.issue, body),
            format!("Comment posted on {item}"),
        )),
        Effect::AddLabel { item, label } => Some(action_answer(
            gh.add_label(&repo_full(item), item.issue, label),
            format!("Label '{label}' added to {item}"),
        )),
        Effect::RemoveLabel { item, label } => Some(action_answer(
            gh.remove_label(&repo_full(item), item.issue, label),
            format!("Label '{label}' removed from {item}"),
        )),
        _ => None,
    }
}

/// One action's `Ok`/`Err` as the [`Msg::ActionFinished`] the fold turns
/// into a toast. The comment body goes as written - no marker (ADR-0001
/// D3) - so the daemon reads it as human input.
fn action_answer(result: Result<(), GhError>, ok_text: String) -> Msg {
    Msg::ActionFinished(match result {
        Ok(()) => Ok(ok_text),
        Err(error) => Err(error.to_string()),
    })
}

/// The `owner/name` of a work item, how every gh call names a repository.
fn repo_full(item: &ItemRef) -> String {
    format!("{}/{}", item.owner, item.repo)
}

/// The serve process's URL for manual runs (issue #141): the lifecycle
/// server's loopback default, overridable with [`SERVE_URL_VAR`] when
/// the operator runs `spiral serve` on another port or host.
pub const SERVE_URL: &str = "http://127.0.0.1:8321";
pub const SERVE_URL_VAR: &str = "SPIRAL_SERVE_URL";

fn serve_base() -> String {
    match std::env::var(SERVE_URL_VAR) {
        Ok(url) if !url.trim().is_empty() => url.trim().to_string(),
        _ => SERVE_URL.to_string(),
    }
}

/// One manual-run request (issue #141): POST the item to the serve
/// process's force-start endpoint with `curl`, the way the gh actions
/// ride a subprocess edge - no credential headers, exactly the loopback
/// trust the shipped dashboard keeps (serve's anonymous-loopback
/// credential carries `write:runs`). The answer goes to the toast's
/// words both ways: a queued run names the item, a refusal carries the
/// API's own message, an unreachable serve (no `spiral serve` running,
/// no `curl` on PATH) says so in plain text.
fn force_start(base: &str, item: &ItemRef) -> Result<String, String> {
    let path = format!("/api/runs/{item}/force-start");
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    let output = match std::process::Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "10",
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "-w",
            "\n%{http_code}",
            "-d",
            "{}",
            &url,
        ])
        .output()
    {
        Ok(output) => output,
        Err(e) => return Err(format!("running curl for the manual run: {e}")),
    };
    let text = String::from_utf8_lossy(&output.stdout).to_string();
    // `curl -w` appends the status as the last line; the body is all
    // before it. No line that parses means the POST never reached HTTP -
    // the stderr text is the honest words.
    let (body, code) = match text.rsplit_once('\n') {
        Some((body, status)) => (body, status.trim().parse::<u16>().ok()),
        None => ("", None),
    };
    match code {
        Some(status) => force_start_answer(status, body, &path),
        None => Err(format!(
            "spiral serve on {base} did not answer: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

/// One stop, resume or continue request (issues #1570, #4678): POST the
/// item to the serve process's endpoint with `curl` - the same
/// subprocess edge as the manual run, no credential headers, exactly the
/// loopback trust the shipped dashboard keeps. This function only
/// carries the answer's words: an accepted request names the item, a
/// refusal carries the API's own message, an unreachable serve says so
/// in plain text.
fn run_control(base: &str, item: &ItemRef, action: ControlAction) -> Result<String, String> {
    let path = format!("/api/runs/{item}/{}", action.as_str());
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    let output = match std::process::Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "10",
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "-w",
            "\n%{http_code}",
            "-d",
            "{}",
            &url,
        ])
        .output()
    {
        Ok(output) => output,
        Err(e) => return Err(format!("running curl for the run control: {e}")),
    };
    let text = String::from_utf8_lossy(&output.stdout).to_string();
    // `curl -w` appends the status as the last line; the body is all
    // before it. No line that parses means the POST never reached HTTP -
    // the stderr text is the honest words.
    let (body, code) = match text.rsplit_once('\n') {
        Some((body, status)) => (body, status.trim().parse::<u16>().ok()),
        None => ("", None),
    };
    match code {
        Some(status) => run_control_answer(status, body, &path, action),
        None => Err(format!(
            "spiral serve on {base} did not answer: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

/// One POST of an operator-hold write to `spiral serve` (issue #5965),
/// sharing `run_control`'s curl subprocess edge and status-line framing.
fn hold_post(base: &str, path: &str, body: &str, ok_words: &str) -> Result<String, String> {
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    let output = match std::process::Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "10",
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "-w",
            "\n%{http_code}",
            "-d",
            body,
            &url,
        ])
        .output()
    {
        Ok(output) => output,
        Err(e) => return Err(format!("running curl for the hold write: {e}")),
    };
    let text = String::from_utf8_lossy(&output.stdout).to_string();
    let (body_text, code) = match text.rsplit_once('\n') {
        Some((body, status)) => (body, status.trim().parse::<u16>().ok()),
        None => ("", None),
    };
    match code {
        Some(status) if (200..300).contains(&status) => Ok(ok_words.to_string()),
        Some(status) => {
            let message = serde_json::from_str::<serde_json::Value>(body_text)
                .ok()
                .and_then(|value| {
                    value
                        .get("message")
                        .and_then(|m| m.as_str())
                        .map(str::to_string)
                })
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| body_text.to_string());
            Err(if message.is_empty() {
                format!("hold write refused (HTTP {status:?})")
            } else {
                message
            })
        }
        None => Err(format!(
            "spiral serve on {base} did not answer: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

fn set_hold_request(
    base: &str,
    item: &ItemRef,
    kind: spiral_core::operator_hold::HoldKind,
    expires_at_ms: Option<u64>,
    reason: Option<&str>,
) -> Result<String, String> {
    let mut map = serde_json::Map::new();
    map.insert(
        "kind".into(),
        serde_json::Value::String(kind.as_str().to_string()),
    );
    if let Some(exp) = expires_at_ms {
        map.insert("expires_at_ms".into(), serde_json::Value::from(exp));
    }
    if let Some(reason) = reason.map(str::trim).filter(|r| !r.is_empty()) {
        map.insert(
            "reason".into(),
            serde_json::Value::String(reason.to_string()),
        );
    }
    let body = serde_json::Value::Object(map).to_string();
    let words = format!("{item} {}", kind.as_str());
    hold_post(base, &format!("/api/items/{item}/hold"), &body, &words)
}

fn reopen_hold_request(base: &str, item: &ItemRef) -> Result<String, String> {
    hold_post(
        base,
        &format!("/api/items/{item}/reopen"),
        "{}",
        &format!("{item} re-opened"),
    )
}

// -- The desktop-control channel (issue #1695) ------------------------------

/// One desktop-control poll (issue #1695): `GET /api/desktop/commands`
/// against the serve process - the poll doubles as the host heartbeat,
/// re-stamping every live host's liveness - and every claimed command
/// rides to the fold as [`Msg::DesktopCommand`] for the window thread
/// to open in the foreground. Silent either way: an unreachable serve
/// costs nothing, the next poll tries again, and the command TTL
/// expires what could not be claimed.
fn poll_desktop_commands(base: &str, out: &Sender<Msg>) {
    let url = format!("{}/api/desktop/commands", base.trim_end_matches('/'));
    let output = match std::process::Command::new("curl")
        .args(["-sS", "--max-time", "5", "-X", "GET", &url])
        .output()
    {
        Ok(output) => output,
        Err(_) => return,
    };
    let body = String::from_utf8_lossy(&output.stdout).to_string();
    for command in desktop_commands(&body) {
        let _ = out.send(Msg::DesktopCommand {
            command_id: command.id,
            path: command.path,
        });
    }
}

/// One command a poll claimed (issue #1695): the id the result POST
/// names and the folder path the window thread opens.
pub struct DesktopCommandClaim {
    /// The command's id.
    pub id: String,
    /// The folder path, canonicalized by the endpoint.
    pub path: String,
}

/// Parse the commands poll's answer (issue #1695): the `commands`
/// array of `{id, path, item}` entries, in the server's order. A body
/// that is not JSON, has no `commands`, or carries entries without an
/// id or path yields no commands - the poll is best-effort by design.
/// Pure, so the tests cover the parse without a server.
pub fn desktop_commands(body: &str) -> Vec<DesktopCommandClaim> {
    let value: spiral_core::serde_json::Value = match spiral_core::serde_json::from_str(body) {
        Ok(value) => value,
        Err(_) => return Vec::new(),
    };
    let Some(commands) = value
        .get("commands")
        .and_then(|commands| commands.as_array())
    else {
        return Vec::new();
    };
    commands
        .iter()
        .filter_map(|command| {
            let id = command
                .get("id")
                .and_then(|id| id.as_str())
                .filter(|id| !id.is_empty())?
                .to_string();
            let path = command
                .get("path")
                .and_then(|path| path.as_str())
                .filter(|path| !path.is_empty())?
                .to_string();
            Some(DesktopCommandClaim { id, path })
        })
        .collect()
}

/// The host's announcement name (issue #1695): the machine's own
/// hostname, or `desktop` when it cannot be read. The registry keys
/// liveness per host id, so a stable, honest name is enough. The fold's
/// verdicts carry the same name, read here and passed in.
fn desktop_host_name() -> String {
    let name = std::fs::read_to_string("/etc/hostname")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(|| std::env::var("HOST").ok());
    spiral_core::app::desktop_host_name(name.as_deref())
}

/// This app's desktop-control host (issue #1695): announce it to the
/// serve process's register endpoint with `curl` - the same subprocess
/// edge the manual run rides, no credential headers. The answer is
/// silent: registration is a heartbeat, and the poll loop's next tick
/// re-announces it. An unreachable serve costs nothing - the worker
/// keeps polling, the operator keeps seeing nothing.
fn desktop_register(base: &str) {
    let url = format!("{}/api/desktop/register", base.trim_end_matches('/'));
    let host = desktop_host_name();
    let body = format!(r#"{{"id":"{host}","name":"{host}"}}"#);
    let _ = std::process::Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "5",
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "-o",
            "/dev/null",
            "-d",
            &body,
            &url,
        ])
        .output();
}

/// One folder-open request (issue #1695): POST the path to the serve
/// process's desktop endpoint with `curl` - the same edge as the manual
/// run, the same loopback trust. The endpoint answers the delivery
/// verdict both ways: `delivered` names the host that claimed it,
/// `no-host` is the not-delivered verdict in the API's own words, and a
/// path outside the known dirs is the refusal's own message.
fn desktop_open_request(base: &str, path: &str) -> Result<String, String> {
    let url = format!("{}/api/desktop/open-folder", base.trim_end_matches('/'));
    // The path goes through `jq`-free JSON escaping: backslash, quote,
    // and the control characters JSON forbids raw.
    let escaped = path
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    let body = format!(r#"{{"path":"{escaped}"}}"#);
    let output = match std::process::Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "10",
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "-w",
            "\n%{http_code}",
            "-d",
            &body,
            &url,
        ])
        .output()
    {
        Ok(output) => output,
        Err(e) => return Err(format!("running curl for the folder open: {e}")),
    };
    let text = String::from_utf8_lossy(&output.stdout).to_string();
    let (body, code) = match text.rsplit_once('\n') {
        Some((body, status)) => (body, status.trim().parse::<u16>().ok()),
        None => ("", None),
    };
    match code {
        Some(status) => desktop_open_answer(status, body),
        None => Err(format!(
            "spiral serve on {base} did not answer: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

/// The POST's (status, body) pair as the toast's answer (issue #1695):
/// 200 carries the verdict - the delivered line says the folder is
/// handed to a desktop host, the `no-host` line is the not-delivered
/// verdict - and every other status carries the endpoint's own
/// `message`, the path-refusal's words among them. Pure, so the tests
/// cover the words without a server.
fn desktop_open_answer(status: u16, body: &str) -> Result<String, String> {
    let value: spiral_core::serde_json::Value =
        spiral_core::serde_json::from_str(body).unwrap_or_default();
    match status {
        200 => {
            let delivered = value.get("ok").and_then(|ok| ok.as_bool()).unwrap_or(false);
            if delivered {
                Ok("Folder handed to the desktop host - it opens in the foreground.".into())
            } else {
                let message = value
                    .get("message")
                    .and_then(|message| message.as_str())
                    .unwrap_or("no live desktop host is registered");
                Err(message.to_string())
            }
        }
        _ => {
            let message = value
                .get("message")
                .and_then(|message| message.as_str())
                .unwrap_or("")
                .to_string();
            if message.is_empty() {
                Err(format!("the folder-open request failed (HTTP {status})"))
            } else {
                Err(message)
            }
        }
    }
}

/// The result report (issue #1695): POST the command's outcome to the
/// serve process's result endpoint with `curl` - the registry drops the
/// command and the endpoint appends the delivery span, the trace's
/// record either way. Silent: the toast already rode the fold, and an
/// unreachable serve costs nothing (the command expires on its TTL).
fn desktop_result(base: &str, command_id: &str, status: &str, host: &str) {
    let url = format!("{}/api/desktop/result", base.trim_end_matches('/'));
    let escaped = status
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    let escaped_host = host
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    let escaped_id = command_id
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    let body =
        format!(r#"{{"command_id":"{escaped_id}","status":"{escaped}","host":"{escaped_host}"}}"#);
    let _ = std::process::Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "5",
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "-o",
            "/dev/null",
            "-d",
            &body,
            &url,
        ])
        .output();
}

// -- The user-state store's client (issue #297) ----------------------------

/// The user-state map for this identity (issue #297): the
/// read-all GET of `GET /api/user_state?ns=app`, answered as the
/// `Msg::UserStateLoaded` input. An unreachable `spiral serve` (or any
/// non-2xx) is no answer at all - `None`, the fold re-asks on its
/// bounded cadence - never an invented empty map.
fn fetch_user_state(base: &str) -> Option<Vec<RemoteEntry>> {
    let url = format!("{}/api/user_state?ns=app", base.trim_end_matches('/'));
    let output = std::process::Command::new("curl")
        .args(["-sS", "--max-time", "10", "-w", "\n%{http_code}", &url])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let (body, code) = text.rsplit_once('\n')?;
    user_state_answer(code.trim().parse::<u16>().ok()?, body)
}

/// The GET's (status, body) pair as the merge's input (issue #297).
/// Pure, so the tests cover the shapes without a server. Only a
/// well-formed 200 answers entries; anything else is no answer.
fn user_state_answer(status: u16, body: &str) -> Option<Vec<RemoteEntry>> {
    if status != 200 {
        return None;
    }
    let value: spiral_core::serde_json::Value = spiral_core::serde_json::from_str(body).ok()?;
    let entries = value.get("entries")?.as_array()?;
    Some(
        entries
            .iter()
            .map(|entry| RemoteEntry {
                namespace: entry
                    .get("namespace")
                    .and_then(spiral_core::serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                key: entry
                    .get("key")
                    .and_then(spiral_core::serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                value: entry
                    .get("value")
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "null".into()),
                ts: entry
                    .get("ts")
                    .and_then(spiral_core::serde_json::Value::as_u64)
                    .unwrap_or_default(),
            })
            .collect(),
    )
}

/// The upserts' answers (issue #297): one POST per upsert against
/// `POST /api/user_state`, each answered per the reconciliation. A
/// `spiral serve` that is not up (or has no `curl` on PATH) is
/// `UpsertAnswer::Busy` - the honest "no answer, retry" the queue is
/// for.
fn save_user_state(base: &str, upserts: &[Upsert]) -> Vec<WriteOutcome> {
    upserts
        .iter()
        .map(|upsert| WriteOutcome {
            write: upsert.clone(),
            answer: save_one_user_state(base, upsert),
        })
        .collect()
}

/// One upsert's POST and its answer (issue #297).
fn save_one_user_state(base: &str, upsert: &Upsert) -> UpsertAnswer {
    let url = format!("{}/api/user_state", base.trim_end_matches('/'));
    let value: spiral_core::serde_json::Value = spiral_core::serde_json::from_str(&upsert.value)
        .unwrap_or(spiral_core::serde_json::Value::Null);
    let mut body = spiral_core::serde_json::json!({
        "namespace": user_state::APP_NAMESPACE,
        "key": upsert.key,
        "value": value,
        "ts": upsert.ts,
    });
    if let Some(cas) = upsert.cas {
        body["cas"] = spiral_core::serde_json::json!(cas);
    }
    let output = match std::process::Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "10",
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "-w",
            "\n%{http_code}",
            "-d",
            &body.to_string(),
            &url,
        ])
        .output()
    {
        Ok(output) => output,
        // No answer leaves the fold: a `Busy` parks the write in the
        // offline queue for the bounded replay.
        Err(_) => return UpsertAnswer::Busy,
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let (response, code) = match text.rsplit_once('\n') {
        Some((response, status)) => (response, status.trim().parse::<u16>().ok()),
        None => (text.as_ref(), None),
    };
    user_state_upsert_answer(code, response)
}

/// The POST's (status, body) pair as the reconciliation's answer
/// (issue #297). Pure, so the tests cover the shapes without a server.
#[must_use]
pub fn user_state_upsert_answer(code: Option<u16>, body: &str) -> UpsertAnswer {
    if code.is_none() {
        return UpsertAnswer::Busy;
    }
    let value: spiral_core::serde_json::Value =
        spiral_core::serde_json::from_str(body).unwrap_or(spiral_core::serde_json::Value::Null);
    let ts = || {
        value
            .get("ts")
            .and_then(spiral_core::serde_json::Value::as_u64)
    };
    match code {
        Some(200..=299) => UpsertAnswer::Written {
            ts: ts().unwrap_or(0),
        },
        Some(409) => UpsertAnswer::Conflict {
            ts: ts().unwrap_or(0),
            value: value
                .get("value")
                .map(|value| {
                    spiral_core::serde_json::to_string(value).unwrap_or_else(|_| "null".into())
                })
                .unwrap_or_else(|| "null".into()),
        },
        Some(503) => UpsertAnswer::Busy,
        Some(_) => UpsertAnswer::Refused(
            value
                .get("error")
                .and_then(spiral_core::serde_json::Value::as_str)
                .unwrap_or("error")
                .to_string(),
        ),
        None => UpsertAnswer::Busy,
    }
}

/// The POST's (status, body) pair as the toast's answer (issue #141):
/// 200 names the item the manual run queued; every other status is one
/// structured, capped line from the refresh normalizer (issue #192) -
/// the API's own `message` for a JSON refusal, the gateway page's
/// plain-text title and the HTTP status for an HTML interstitial - and
/// markup never reaches the toast. Pure, so the tests can cover the
/// words without a server.
fn force_start_answer(status: u16, body: &str, endpoint: &str) -> Result<String, String> {
    if status == 200 {
        let value: spiral_core::serde_json::Value =
            spiral_core::serde_json::from_str(body).unwrap_or_default();
        let item = value
            .get("item")
            .and_then(|item| item.as_str())
            .unwrap_or("");
        Ok(format!("Force-started {item} - the manual run is queued."))
    } else {
        Err(
            spiral_core::refresh::normalize_response(status, None, body.as_bytes(), endpoint)
                .description,
        )
    }
}

/// The run control's answer: an accepted request names the item and
/// what was asked - never that the run already stopped or restarted - and
/// a refusal carries the API's own message. Pure, so the tests can cover
/// the words without a server.
fn run_control_answer(
    status: u16,
    body: &str,
    endpoint: &str,
    action: ControlAction,
) -> Result<String, String> {
    if status == 200 {
        let value: spiral_core::serde_json::Value =
            spiral_core::serde_json::from_str(body).unwrap_or_default();
        let item = value
            .get("item")
            .and_then(|item| item.as_str())
            .unwrap_or("");
        let asked = match action {
            ControlAction::Stop => "Stop requested",
            ControlAction::Resume => "Resume requested",
            ControlAction::Continue => "Continuation requested",
        };
        Ok(format!("{asked} for {item}."))
    } else {
        Err(
            spiral_core::refresh::normalize_response(status, None, body.as_bytes(), endpoint)
                .description,
        )
    }
}

/// One rename request (issue #1595): POST the title and the expected
/// revision to the serve process's rename endpoint with `curl`, the same
/// subprocess edge as the manual run - no credential headers, exactly the
/// loopback trust the shipped dashboard keeps. The answer goes to the
/// toast's words both ways: a success names the item and its new title,
/// a refusal carries the API's own message - the revision-conflict and
/// bad-title refusals' words among them - and an unreachable serve (no
/// `spiral serve` running, no `curl` on PATH) says so in plain text.
fn rename(
    base: &str,
    item: &ItemRef,
    title: &str,
    expected_revision: usize,
) -> Result<String, String> {
    let path = format!("/api/runs/{item}/rename");
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    // The endpoint reads the title and the expected revision from the
    // JSON body; the title is escaped by hand so a quote in it cannot
    // break the shape.
    let body = format!(
        "{{\"title\":{},\"actor\":\"owner\",\"expected_revision\":{expected_revision}}}",
        json_string(title)
    );
    let output = match std::process::Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "10",
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "-w",
            "\n%{http_code}",
            "-d",
            &body,
            &url,
        ])
        .output()
    {
        Ok(output) => output,
        Err(e) => return Err(format!("running curl for the rename: {e}")),
    };
    let text = String::from_utf8_lossy(&output.stdout).to_string();
    // `curl -w` appends the status as the last line; the body is all
    // before it. No line that parses means the POST never reached HTTP -
    // the stderr text is the honest words.
    let (body, code) = match text.rsplit_once('\n') {
        Some((body, status)) => (body, status.trim().parse::<u16>().ok()),
        None => ("", None),
    };
    match code {
        Some(status) => rename_answer(status, body, &path),
        None => Err(format!(
            "spiral serve on {base} did not answer: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

/// The POST's (status, body) pair as the toast's answer (issue #1595):
/// 200 names the item and the title it now carries; every other status
/// is one structured, capped line from the refresh normalizer (issue
/// #192) - the API's own `message` for a JSON refusal (the revision
/// conflict, the bad-title and bad-actor refusals' words among them),
/// the gateway page's plain-text title and the HTTP status for an HTML
/// interstitial - and markup never reaches the toast. Pure, so the
/// tests can cover the words without a server.
fn rename_answer(status: u16, body: &str, endpoint: &str) -> Result<String, String> {
    if status == 200 {
        let value: spiral_core::serde_json::Value =
            spiral_core::serde_json::from_str(body).unwrap_or_default();
        let item = value
            .get("item")
            .and_then(|item| item.as_str())
            .unwrap_or("");
        let title = value
            .get("title")
            .and_then(|title| title.as_str())
            .unwrap_or("");
        Ok(format!("Renamed {item} to “{title}”."))
    } else {
        Err(
            spiral_core::refresh::normalize_response(status, None, body.as_bytes(), endpoint)
                .description,
        )
    }
}

/// The rename's POST, answered (issue #1673). The body is the item and
/// the alias as the operator wrote it; the serve validates, writes the
/// table, stamps the trace and answers with the sentence the toast
/// shows - the same shape as the force-start answer. The app-side
/// `AliasFinished` carries the result both ways.
fn set_alias(base: &str, item: &ItemRef, alias: &str) -> Result<String, String> {
    let url = format!("{}/api/aliases", base.trim_end_matches('/'));
    // The JSON body, escaped by hand - the crate pins only serde, and
    // the two strings are the only things in it. The escape covers
    // what JSON requires (quotes, backslash, control bytes); an alias
    // with anything else in it passes through as UTF-8.
    let body = format!(
        "{{\"item\":{},\"alias\":{}}}",
        json_string(&item.to_string()),
        json_string(alias)
    );
    let output = match std::process::Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "10",
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "-w",
            "\n%{http_code}",
            "-d",
            &body,
            &url,
        ])
        .output()
    {
        Ok(output) => output,
        Err(e) => return Err(format!("running curl for the rename: {e}")),
    };
    let text = String::from_utf8_lossy(&output.stdout).to_string();
    let (body, code) = match text.rsplit_once('\n') {
        Some((body, status)) => (body, status.trim().parse::<u16>().ok()),
        None => ("", None),
    };
    match code {
        Some(status) => alias_answer(status, body),
        None => Err(format!(
            "spiral serve on {base} did not answer: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

/// The alias POST's answer: a 200 carries the serve's sentence, any
/// other status the `message` field (the serve's 400s explain: an
/// empty alias, an unparsable item, a body that is not an object).
fn alias_answer(status: u16, body: &str) -> Result<String, String> {
    let value: spiral_core::serde_json::Value =
        spiral_core::serde_json::from_str(body).unwrap_or_default();
    match status {
        200 => {
            let message = value
                .get("message")
                .and_then(|message| message.as_str())
                .unwrap_or("Renamed.")
                .to_string();
            Ok(message)
        }
        _ => {
            let message = value
                .get("message")
                .and_then(|message| message.as_str())
                .unwrap_or("")
                .to_string();
            if message.is_empty() {
                Err(format!("the rename request failed (HTTP {status})"))
            } else {
                Err(message)
            }
        }
    }
}

/// One JSON string, quoted and escaped - the minimal escape for the
/// two fields the rename body carries (issue #1673).
fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The app's copy of the alias table (issue #1673): read from the
/// store's table directly. This is a read, not a write, so the
/// subprocess edge does not apply - the same exemption LoadItems and
/// LoadHealth ride. A missing table is the empty one.
fn load_aliases(home: &Path) -> Result<std::collections::BTreeMap<String, String>, String> {
    let dir = home.join("aliases");
    let store = match spiral_store::alias_store::AliasStore::open_dir(&dir) {
        Ok(store) => store,
        Err(e) => return Err(format!("the alias table could not be opened: {e}")),
    };
    store
        .list()
        .map_err(|e| format!("the alias table could not be read: {e}"))
}

/// Every item's fold, kept while its trace file is unchanged. The app asks
/// every two seconds and the store holds thousands of items; only the few
/// files that moved are read again.
type FileStamp = (SystemTime, u64);
type ViewStamp = (FileStamp, Option<FileStamp>);

#[derive(Default)]
struct FoldCache(HashMap<ItemRef, (ViewStamp, ItemView)>);

impl FoldCache {
    /// The fleet for `Effect::LoadItems`: one fold per item in the store's
    /// order, merged over with the durable operator-hold store's active
    /// holds (issue #5965). The hold document's own `(mtime, len)` stamp
    /// rides inside every cache key, so setting or clearing a hold never
    /// serves a stale cached fold even if a trace span is not what moved.
    fn views(&mut self, home: &Path) -> Option<Vec<ItemView>> {
        let now_ms = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64);
        let holds = spiral_store::operator_hold_store::load_active_lossy(home, now_ms);
        if !home.join("traces").exists() {
            let mut views = Vec::new();
            for (key, hold) in &holds {
                let mut view = ItemView {
                    item: ItemRef::parse(key).ok(),
                    ..ItemView::default()
                };
                spiral_core::operator_hold::apply_hold_to_view(&mut view, hold, now_ms);
                views.push(view);
            }
            return Some(views);
        }
        let store = open_if_present(home)?;
        let items = store.list_items().ok()?;
        let hold_stamp = std::fs::metadata(
            home.join(spiral_store::operator_hold_store::DIR)
                .join(spiral_store::operator_hold_store::FILE),
        )
        .and_then(|meta| Ok((meta.modified()?, meta.len())))
        .ok();
        let mut kept = HashMap::with_capacity(items.len());
        let mut views = Vec::with_capacity(items.len() + holds.len());
        for item in items {
            // Stamped before the read: a write in between is read again.
            let file_stamp: Option<FileStamp> = std::fs::metadata(store.item_file_path(&item))
                .and_then(|meta| Ok((meta.modified()?, meta.len())))
                .ok();
            let stamp = file_stamp.map(|fs| (fs, hold_stamp));
            let held = self.0.remove(&item);
            let mut view = match (held, stamp) {
                (Some((at, view)), Some(stamp)) if at == stamp => view,
                _ => fold(&store.read_item(&item).spans),
            };
            if let Some(hold) = holds.get(&item.to_string()) {
                spiral_core::operator_hold::apply_hold_to_view(&mut view, hold, now_ms);
            }
            if view.item.is_some() {
                views.push(view.clone());
            }
            if let Some(stamp) = stamp {
                kept.insert(item, (stamp, view));
            }
        }
        self.0 = kept;
        if !holds.is_empty() {
            // A held item whose trace file is not listed still sits in
            // the fleet list immediately (issue #5965).
            let mut present: std::collections::BTreeSet<String> = views
                .iter()
                .filter_map(|view| view.item.as_ref().map(ToString::to_string))
                .collect();
            for (key, hold) in &holds {
                if !present.insert(key.clone()) {
                    continue;
                }
                let mut view = ItemView {
                    item: ItemRef::parse(key).ok(),
                    ..ItemView::default()
                };
                spiral_core::operator_hold::apply_hold_to_view(&mut view, hold, now_ms);
                views.push(view);
            }
            views.sort_by(|a, b| a.item.cmp(&b.item));
        }
        Some(views)
    }
}

/// One item's detail (ADR-0001 A3, issue #28): the item's spans read
/// from the store, handed to `spiral_core::app::detail` - pure - which
/// folds them into the [`ItemDetail`] the inspector paints. Every
/// failure - a missing store, a vanished item file - becomes the empty
/// detail (the item named, nothing else), never a panic.
fn load_detail(home: &Path, item: &ItemRef) -> ItemDetail {
    match open_if_present(home) {
        Some(store) => {
            let spans = store.read_item(item).spans;
            let mut loaded = detail(item, &spans);
            // A run's finish is on the fleet file: the controls read it,
            // the timeline shows the item's own trail.
            loaded.control = spiral_core::run_control::control_status(
                &spiral_exec::run_control::with_finish(spans, item, &store.fleet_spans()),
            );
            // Merge the operator-hold store's active hold over the detail
            // fold (issue #5965), so the inspector agrees with the fleet
            // list and the JSON API immediately after restart or choice.
            let now_ms = SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_millis() as u64);
            if let Some(hold) = spiral_store::operator_hold_store::load_active_lossy(home, now_ms)
                .get(&item.to_string())
            {
                spiral_core::operator_hold::apply_hold_to_view(&mut loaded.view, hold, now_ms);
            }
            loaded
        }
        None => detail(item, &[]),
    }
}

/// The factory view ([A6], issue #39): read `factory/` under the repo
/// checkout, then fold the whole trace store through the pure
/// `factory_view`, answering [`Msg::FactoryLoaded`] both ways - the
/// view, or the validation errors (as one text, the errors joined) the
/// screen shows when the files are missing or do not parse. Every
/// failure stays an answer, never a panic. The answer carries the
/// request's supersession token (`token`, issue #353).
pub fn load_factory_view(home: &Path, repo_root: &Path, token: u64) -> Msg {
    use spiral_core::supersession::Request;
    let factory = match load_factory(repo_root) {
        Ok((factory, _invariants, _version)) => factory,
        Err(errors) => {
            return Msg::FactoryLoaded(Box::new(Request::new(token, Err(errors.to_string()))))
        }
    };
    let (spans, cards) = read_all_spans(home);
    Msg::FactoryLoaded(Box::new(Request::new(
        token,
        Ok(factory_view(&factory, &spans, &cards)),
    )))
}

/// The merge-gate view read (issue #235), the worker side of
/// `Effect::LoadMergeGate`: the committed `[merge_gate]` definition of
/// the checkout the app runs in (mode, rules, and the rule set's
/// glob-gap warnings), plus every recorded gate outcome off the traces
/// the fleet spans and the item-bound ones. Fail-soft per the app's
/// contract (ADR-0001 D15):
///
/// - no loadable factory definition is an honest `off` with no rules -
///   the recorded outcomes still read;
/// - a store that does not open is the error string the screen shows;
/// - one unreadable span is skipped, never fatal.
pub fn read_merge_gate(home: &Path, root: &Path) -> Result<MergeGateView, String> {
    let (mode, rules, warnings) = match load_factory(root) {
        Ok((factory, _, _)) => {
            let mode = spiral_core::merge_gate::mode_word(factory.merge_gate.mode).to_string();
            let warnings = spiral_core::merge_gate::glob_gap_warnings(&factory.merge_gate);
            let rules = factory
                .merge_gate
                .rules
                .iter()
                .map(|rule| MergeGateRuleView {
                    id: rule.id.clone(),
                    reason: rule.reason.clone(),
                    path_globs: rule.path_globs.clone(),
                    content_patterns: rule.content_patterns.clone(),
                    max_added: rule.max_added,
                    max_removed: rule.max_removed,
                    exclude_paths: rule.exclude_paths.clone(),
                })
                .collect();
            (mode, rules, warnings)
        }
        Err(_) => ("off".to_string(), Vec::new(), Vec::new()),
    };
    // The recorded outcomes: the fleet spans (the item-less
    // evaluations) plus every item's spans, in store order.
    let store = TraceStore::open(home).map_err(|e| e.to_string())?;
    let mut holds: Vec<MergeGateOutcome> = Vec::new();
    let mut observations: Vec<MergeGateOutcome> = Vec::new();
    let mut evaluations = 0_usize;
    let mut note = |spans: &[Span]| {
        for span in spans {
            match span.kind.as_str() {
                "merge_gate_held" => holds.push(outcome_of(span)),
                "merge_gate_observed" => observations.push(outcome_of(span)),
                "merge_gate_evaluated" => evaluations += 1,
                _ => {}
            }
        }
    };
    for span in store.fleet_spans() {
        note(std::slice::from_ref(&span));
    }
    match store.read_all_items() {
        Ok(batch) => {
            let (spans_by_item, _) = batch.into_spans();
            for spans in spans_by_item.values() {
                note(spans);
            }
        }
        Err(e) => return Err(e.to_string()),
    }
    Ok(MergeGateView {
        mode,
        rules,
        warnings,
        holds,
        observations,
        evaluations,
    })
}

/// The DORA report read (issue #239), the worker side of
/// `Effect::LoadDora`: the whole trace store - every item's spans plus
/// the fleet file's item-less ones (`attrs.repo`-attributed rollback
/// records ride there) - folded by [`spiral_core::dora::dora_report`]
/// into per-repository ISO-week rows. Fail-soft per the app's contract
/// (ADR-0001 D15): a store that does not open is the error string the
/// screen shows, never a panic.
pub fn read_dora(home: &Path) -> Result<spiral_core::dora::DoraReport, String> {
    let store = TraceStore::open(home).map_err(|e| e.to_string())?;
    let (spans_by_item, _) = store
        .read_all_items()
        .map_err(|e| e.to_string())?
        .into_spans();
    let mut spans = spans_by_item.into_values().flatten().collect::<Vec<_>>();
    spans.extend(store.fleet_spans());
    Ok(spiral_core::dora::dora_report(&spans))
}

/// `Effect::LoadIntegrations` (issue #209): the resolved catalog plus
/// the persisted delivery health, merged per destination by the
/// store's one assembly ([`ObservabilityStore::integrations_view`]).
/// Fail-soft per the app's contract (ADR-0001 D15): a store that does
/// not open is the error string the screen shows, never a panic.
pub fn read_integrations(
    home: &Path,
) -> Result<spiral_core::observability::IntegrationsView, String> {
    let store = spiral_store::observability_store::ObservabilityStore::open(home)
        .map_err(|e| e.to_string())?;
    let resolved = spiral_store::observability_store::resolve_catalog(None);
    Ok(store.integrations_view(&resolved))
}

/// One recorded outcome: the span's item text (when it carried one),
/// its head, fired rule ids, run and stamp.
fn outcome_of(span: &Span) -> MergeGateOutcome {
    MergeGateOutcome {
        item: span.item.as_ref().map(|item| item.to_string()),
        sha: span
            .attrs
            .get("sha")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string(),
        rules: span
            .attrs
            .get("rules")
            .and_then(|value| value.as_array())
            .map(|rules| {
                rules
                    .iter()
                    .filter_map(|rule| rule.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        run: span.run,
        ts: span.ts.clone(),
    }
}

/// The trigger rules' view (issue #131): the rules table, the handoff
/// pointers and the counts, as the core's [`TriggersView`] the screen
/// paints. A missing store is the empty view with `present: false` -
/// the screen shows the setup hint.
pub fn read_triggers(home: &Path) -> Result<TriggersView, String> {
    let counts_of = |store_home: &Path| -> spiral_store::trigger_state::TriggerCounts {
        spiral_store::trigger_state::counts(store_home).unwrap_or_default()
    };
    let home = home.to_path_buf();
    match (
        spiral_store::trigger_state::list_rules(&home),
        spiral_store::trigger_state::all_handoffs(&home),
    ) {
        (Ok(rules), Ok(handoffs)) => {
            let present = spiral_store::trigger_state::present(&home);
            let counts = if present {
                counts_of(&home)
            } else {
                Default::default()
            };
            Ok(TriggersView {
                present,
                rules: rules.rules,
                handoffs,
                counts: TriggersCounts {
                    rules: counts.rules,
                    handoffs: counts.handoffs,
                    stages: counts.stages,
                    transitions: counts.transitions,
                    dispatches: counts.dispatches,
                },
            })
        }
        (Err(e), _) | (_, Err(e)) => Err(e.to_string()),
    }
}

/// Create one rule through the store's one path (issue #131): the
/// toast's success names the rule, the failure carries the error text.
/// A duplicate id is the failure "already exists" - the table keeps its
/// original rule.
pub fn create_trigger(home: &Path, rule: &TriggerRule) -> Result<String, String> {
    // The feature is strictly opt-in (issue #131): a write against an
    // unmigrated store refuses with the migration hint, before any I/O.
    if !spiral_store::trigger_state::present(home) {
        return Err("the trigger artifact is absent - run `spiral triggers up` first".into());
    }
    match spiral_store::trigger_state::add_rule(home, rule) {
        Ok(Some(_)) => Ok(format!("Created trigger {}", rule.id)),
        Ok(None) => Err(format!("Trigger {} already exists", rule.id)),
        Err(e) => Err(e.to_string()),
    }
}

/// Delete one rule by id (issue #131); an id the table does not hold is
/// the failure "no rule".
pub fn delete_trigger(home: &Path, id: &str) -> Result<String, String> {
    // The feature is strictly opt-in (issue #131): a write against an
    // unmigrated store refuses with the migration hint, before any I/O.
    if !spiral_store::trigger_state::present(home) {
        return Err("the trigger artifact is absent - run `spiral triggers up` first".into());
    }
    match spiral_store::trigger_state::delete_rule(home, id) {
        Ok(true) => Ok(format!("Deleted trigger {id}")),
        Ok(false) => Err(format!("No trigger of id {id:?}")),
        Err(e) => Err(e.to_string()),
    }
}

/// The pipelines view (issue #206): the `pipelines/` artifact's
/// definitions plus the live loop folds the trace holds - the same
/// fold the control plane's status endpoint makes (item spans and the
/// fleet file's, folded through [`live_loops`]) over every pipeline,
/// with `now` pinned to this read's clock. Every read failure - an
/// absent artifact, an unreadable trace - is honest in the view: an
/// empty definitions list loops nothing.
pub fn read_pipelines(home: &Path) -> Result<PipelinesView, String> {
    let present = spiral_store::pipeline_store::present(home);
    let definitions = spiral_store::pipeline_store::list(home);
    let mut spans: Vec<Span> = Vec::new();
    if let Some(store) = open_if_present(home) {
        match store.read_all_items() {
            Ok(items) => {
                let (per_item, _) = items.into_spans();
                for item_spans in per_item.into_values() {
                    spans.extend(item_spans);
                }
            }
            Err(e) => return Err(format!("trace store listing: {e}")),
        }
        spans.extend(store.fleet_spans());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as f64)
        .unwrap_or_default();
    let loops = live_loops(&spans, now);
    Ok(PipelinesView {
        present,
        definitions,
        loops,
    })
}

/// Store one pipeline definition (issue #206): the artifact is
/// opt-in, but unlike the trigger store a store creates its
/// `pipelines/` directory on the first definition - there is no
/// migration to refuse. The toast's words name a store and a replace
/// apart: the artifact eith held the definition's name before or it
/// did not.
pub fn store_pipeline(home: &Path, definition: &PipelineDefinition) -> Result<String, String> {
    let name = &definition.name;
    let existed = spiral_store::pipeline_store::list(home)
        .iter()
        .any(|old| &old.name == name);
    match spiral_store::pipeline_store::upsert(home, definition) {
        Ok(()) if existed => Ok(format!("Replaced pipeline {name}")),
        Ok(()) => Ok(format!("Stored pipeline {name}")),
        Err(e) => Err(e.to_string()),
    }
}

/// Delete one pipeline definition by name (issue #206); a name the
/// artifact does not hold is the failure "no pipeline".
pub fn delete_pipeline(home: &Path, name: &str) -> Result<String, String> {
    match spiral_store::pipeline_store::delete(home, name) {
        Ok(true) => Ok(format!("Deleted pipeline {name}")),
        Ok(false) => Err(format!("No pipeline of name {name:?}")),
        Err(e) => Err(e.to_string()),
    }
}

/// The automations panel's view (issue #1650): the `automation/`
/// store's declared automations with their live state, as the core's
/// [`AutomationsView`] the panel paints. The read is the store's own
/// peek - it never creates the directory, so a home without the store
/// answers the empty view with `present: false` (the panel shows the
/// setup hint). Every failure - an unreadable state file, a corrupt
/// document - becomes the error text the panel shows with its Retry
/// affordance (pitfall 3), never a panic.
pub fn read_automations(home: &Path) -> Result<AutomationsView, String> {
    let present = home.join("automation").is_dir();
    let state = spiral_store::automation_store::AutomationStore::peek_state(home)
        .map_err(|e| format!("automation state: {e}"))?;
    Ok(AutomationsView {
        present,
        automations: state.automations,
        revision: state.revision,
        error: None,
    })
}

/// Store one automation through the store's own plan/apply path
/// (issue #1650): the editor's YAML document is parsed, validated and
/// planned exactly the way `spiral automation plan`/`apply` walk it -
/// the same [`crate::automation::read_document`] and
/// [`crate::automation::validate`] the CLI's read uses - then the plan
/// token it prints is the token the apply is presented. Automations are
/// configuration, not spans: like the trigger rules and pipeline
/// definitions above, the write goes to the `automation/` store's own
/// table and never touches a trace file (ADR-0001 D15). The toast's
/// success names the store's new revision; every refusal - a parse
/// error, a validation failure, a non-executable plan, a stale token -
/// is the error text the toast carries.
pub fn store_automation(home: &Path, _editing: Option<&str>, body: &str) -> Result<String, String> {
    let doc = spiral_core::automation::read_document(body)
        .map_err(|error| format!("cannot parse the document: {error}"))?;
    spiral_core::automation::validate(&doc).map_err(|error| error.to_string())?;
    let store = spiral_store::automation_store::AutomationStore::open(home)
        .map_err(|error| format!("cannot open the automation store: {error}"))?;
    let plan = store.plan(&doc).map_err(|error| format!("{error}"))?;
    if !plan.executable() {
        return Err(format!(
            "the plan cannot be executed - review the deletions it names: {}",
            plan.warnings.join("; ")
        ));
    }
    match store.apply(&plan.token, &doc) {
        Ok(outcome) => {
            let revision = store
                .state()
                .map(|state| state.revision)
                .unwrap_or(outcome.revision);
            let names: Vec<&str> = doc
                .automations
                .iter()
                .map(|spec| spec.name.as_str())
                .collect();
            Ok(format!(
                "Applied {} automation(s) - revision {revision} ({})",
                names.len(),
                names.join(", ")
            ))
        }
        Err(error) => Err(format!("{error}")),
    }
}

/// The whole fleet's spans, in the store's item order, with the
/// scorecards folded one item at a time - run numbers restart per item,
/// so the runs of different items must not share a window. Every
/// failure - a missing store, an unreadable directory - reads as an
/// empty fleet, never a panic.
fn read_all_spans(home: &Path) -> (Vec<Span>, Vec<Scorecard>) {
    let Some(store) = open_if_present(home) else {
        return (Vec::new(), Vec::new());
    };
    let Ok(items) = store.list_items() else {
        return (Vec::new(), Vec::new());
    };
    let mut spans: Vec<Span> = Vec::new();
    let mut folded: Vec<Scorecard> = Vec::new();
    for item in &items {
        let item_spans = store.read_item(item).spans;
        folded.extend(scorecards(&item_spans));
        spans.extend(item_spans);
    }
    (spans, folded)
}

/// One tail read of the selected item's latest run log (ADR-0001 A4,
/// issue #30): find the log under the store home - `spiral ingest`
/// mirrors the daemon's `logs/runs/` files there (issue #82), so the
/// app reads only its own area and never the daemon's home - then read
/// at most [`TAIL_MAX_BYTES`] of complete lines from `offset`. When
/// that read yields nothing and the offset did not move - the line at
/// `offset` is longer than the whole read budget (issue #1565) - one
/// bounded chunk of the over-long line is read instead, so a
/// multi-megabyte single-line reply surfaces incrementally instead of
/// being skipped whole. Every failure - no mirror yet, no log, an
/// unreadable file - becomes the honest answer (`found: false` for a
/// missing log; an empty read with the offset held, never a move
/// backwards, for an unreadable one), never a panic.
fn tail_run_log(home: &Path, item: &ItemRef, run: u64, offset: u64) -> RunTail {
    let mut answer = RunTail {
        item: item.clone(),
        run,
        found: false,
        lines: Vec::new(),
        offset,
        // The finished-run snapshot gate (issue #117): what the store
        // knows about this run's archived snapshot, read here where the
        // bytes live - the fold combines it with the trace truth.
        snapshot: snapshot_for_run(home, run, item),
    };
    let Some(log) = find_run_log(home, run, item) else {
        return answer;
    };
    answer.found = true;
    match tail_lines(&log, offset, TAIL_MAX_BYTES) {
        Ok((lines, offset)) => {
            // Issue #304: the run logs are the daemon's raw transcript
            // and their tail goes straight to the UI, so it is the one
            // free-form surface the app renders - scrub it here, at the
            // same line it leaves the store.
            answer.lines = lines
                .into_iter()
                .map(|line| spiral_core::redact::redact(&line))
                .collect();
            answer.offset = offset;
        }
        Err(_) => {
            answer.lines = Vec::new();
            answer.offset = offset;
        }
    }
    // A single line longer than one read's budget (issue #1565) never
    // surfaces in the bounded read: it used to be skipped whole, and
    // the log's biggest span - a multi-megabyte agent reply on one
    // line - never reached the view at all. Now a bounded chunk of the
    // over-long line surfaces instead (redacted, never past the read
    // budget), so the fold turns it into one windowed block per read
    // and the tail keeps up with the log rather than stalling on it.
    if answer.lines.is_empty() && answer.offset == offset {
        answer = read_oversized_chunk(&log, answer);
    }
    answer
}

/// Read one bounded chunk of the over-long line the whole-lines read
/// could not surface (issue #1565): the first `max_bytes` bytes from
/// `offset`, snapped back to a UTF-8 code-point start so the chunk can
/// never cut a multi-byte character, redacted like every other line
/// here, and the offset advanced past the chunk. A chunk is returned
/// only when the byte past it is not a line break - the line's first
/// `max_bytes` bytes *are* a complete line and the whole-lines read
/// simply ran out of budget; the offset still moves and the line is
/// skipped whole, so the tail keeps up with the log.
fn read_oversized_chunk(log: &Path, mut answer: RunTail) -> RunTail {
    let mut file = match std::fs::File::open(log) {
        Ok(file) => file,
        Err(_) => return answer,
    };
    if file.seek(SeekFrom::Start(answer.offset)).is_err() {
        return answer;
    }
    let mut buffer = vec![0u8; TAIL_MAX_BYTES as usize];
    let read = match file.read(&mut buffer) {
        Ok(bytes) if bytes > 0 => bytes,
        _ => return answer,
    };
    // Snap the chunk end back to a code-point start: never mid-character.
    let mut end = read;
    while end > 0 && buffer[end - 1] & 0xC0 == 0x80 {
        end -= 1;
    }
    let chunk = &buffer[..end];
    if chunk.last() == Some(&b'\n') {
        // The budget ran out exactly on a line boundary: no partial line
        // to read - skip past the line the chunk ended, whole.
        answer.offset = answer.offset.saturating_add(end as u64);
        return answer;
    }
    let line = spiral_core::redact::redact(&String::from_utf8_lossy(chunk));
    answer.lines = vec![line];
    answer.offset = answer.offset.saturating_add(end as u64);
    answer
}

/// The worktree diff read (issue #1567): resolve the item's worktree
/// under the repo checkout and read its `git diff HEAD`. The worker is
/// the app's I/O edge - it reads the worktree directly, the raw-write
/// truth (pitfall 1). A missing checkout, missing worktree or git
/// failure answers an empty diff with `worktree: None`; the tab says
/// "no worktree" and the fold keeps whatever it had.
fn read_worktree_diff(home: &Path, item: &ItemRef) -> WorktreeDiff {
    let mut answer = WorktreeDiff {
        item: item.clone(),
        worktree: None,
        files: Vec::new(),
        complete: true,
        changed_at: None,
    };
    // Resolve the repo checkout from local.toml's [repos] map.
    let local_text = match std::fs::read_to_string(home.join("local.toml")) {
        Ok(text) => text,
        Err(_) => return answer,
    };
    let runner_home = match spiral_core::runner::runner_home_config(&local_text) {
        Some(rh) => rh,
        None => return answer,
    };
    let key = format!("{}/{}", item.owner, item.repo);
    let repo = match runner_home.repos.get(&key) {
        Some(path) => PathBuf::from(path),
        None => return answer,
    };
    // Resolve the worktree: scan wt/ for issue-{num}-*, newest first.
    let prefix = format!("issue-{}-", item.issue);
    let wt_dir = repo.join("wt");
    let worktree = match std::fs::read_dir(&wt_dir) {
        Ok(entries) => {
            let mut candidates: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_dir()
                        && p.file_name()
                            .map(|n| n.to_string_lossy().starts_with(&prefix))
                            .unwrap_or(false)
                })
                .collect();
            candidates.sort();
            candidates.pop()
        }
        Err(_) => None,
    };
    let worktree = match worktree {
        Some(wt) => wt,
        None => return answer,
    };
    answer.worktree = worktree
        .file_name()
        .map(|n| format!("wt/{}", n.to_string_lossy()));
    // Read the unified diff.
    let diff_output = std::process::Command::new("git")
        .arg("-C")
        .arg(&worktree)
        .args(["--no-pager", "diff", "HEAD"])
        .output();
    let diff_text = match diff_output {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).into_owned()
        }
        _ => return answer,
    };
    // Read the file list from porcelain status.
    let status_output = std::process::Command::new("git")
        .arg("-C")
        .arg(&worktree)
        .args(["status", "--porcelain", "--untracked-files=all"])
        .output();
    let files = match status_output {
        Ok(output) if output.status.success() => {
            let mut files: Vec<DiffFile> = String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter(|line| !line.trim().is_empty())
                .filter_map(|line| {
                    let status = line.get(0..2).unwrap_or("??");
                    let path = line
                        .get(3..)
                        .unwrap_or("")
                        .trim_start()
                        .rsplit(" -> ")
                        .next()
                        .unwrap_or("")
                        .to_string();
                    if path.is_empty() {
                        return None;
                    }
                    let kind = match status.trim() {
                        "??" => "added",
                        "D" | " D" => "removed",
                        _ => "modified",
                    };
                    Some(DiffFile {
                        path,
                        kind: kind.to_string(),
                        diff: diff_text.clone(),
                    })
                })
                .collect();
            files.truncate(DIFF_MAX_FILES);
            files
        }
        _ => Vec::new(),
    };
    answer.files = files;
    answer.complete = answer.files.len() < DIFF_MAX_FILES;
    // The freshness stamp: now, epoch seconds.
    answer.changed_at = Some(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64(),
    );
    answer
}

/// The file-count cap for the worker's diff read (issue #1567): the
/// same bound the serve route uses.
const DIFF_MAX_FILES: usize = 512;

/// One anchored window of a failed run's log (issue #193): the bare log
/// name the item's fold `failure_log` recorded, resolved through
/// `find_log_by_name` under the store's `logs/runs/` area and read with
/// `anchored_tail` - the last [`FAILURE_SLICE_BYTES`] of complete lines
/// ending at the file's end, or, with an `end` offset, ending there
/// (the "older lines" page-back). A name is never a path and no caller
/// path is reconstructed; an unresolvable name (rotated, deleted, or
/// the item's trace carries none) answers `found: false` and the panel
/// says the log is gone.
fn read_failure_slice(home: &Path, item: &ItemRef, name: &str, end: Option<u64>) -> FailureSlice {
    let mut slice = FailureSlice {
        item: item.clone(),
        name: name.to_string(),
        found: false,
        lines: Vec::new(),
        start: 0,
        end: 0,
        size: 0,
        before: false,
    };
    let Some(log) = find_log_by_name(home, name).filter(|log| log_belongs(log, item)) else {
        return slice;
    };
    slice.found = true;
    match anchored_tail(&log, end, FAILURE_SLICE_BYTES) {
        Ok(window) => {
            slice.lines = window.lines;
            slice.start = window.start;
            slice.end = window.end;
            slice.size = window.size;
            slice.before = window.before;
        }
        Err(_) => {
            slice.found = false;
            slice.lines = Vec::new();
        }
    }
    slice
}

/// The reactor health (ADR-0001 A1): the newest span timestamp across the
/// fleet, and the stream health. The trace store holds no stream spans
/// yet - the daemon's stream kinds arrive with [F3] - so the stream word
/// stays the honest `no-data` until then.
fn load_health(home: &Path, folds: &mut FoldCache) -> Option<ReactorHealth> {
    let mut last_ingest_ts: Option<String> = None;
    for ts in folds
        .views(home)?
        .into_iter()
        .filter_map(|view| view.last_ts)
    {
        if takes_over(ts.as_str(), last_ingest_ts.as_deref()) {
            last_ingest_ts = Some(ts);
        }
    }
    Some(ReactorHealth {
        last_ingest_ts,
        stream: StreamHealth::NoData,
    })
}

/// The live active-agent snapshot (issue #1709): the work items whose
/// folded state is Building/Verifying, stamped with a revision. The app's
/// fleet view and agent sheet both read this one fold, so the count and
/// the list cannot disagree (pitfall 1). The source is created fresh per
/// call (the revision still advances: consecutive snapshots of the same
/// data are valid "nothing changed" answers), and the app's tick drives
/// the refresh.
fn load_running(home: &Path, folds: &mut FoldCache) -> RunningSnapshot {
    let Some(views) = folds.views(home) else {
        return RunningSnapshot::default();
    };
    let mut states: Vec<(String, String)> = Vec::new();
    for view in views {
        let Some(state) = view.state else { continue };
        let Some(phase) = spiral_core::running::phase_of_state(state) else {
            continue;
        };
        let Some(agent_id) = view.item.as_ref().map(ToString::to_string) else {
            continue;
        };
        states.push((agent_id, phase.to_string()));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    // No lifecycle payload here (the app runs without the daemon): the
    // in-flight set is empty, so only the state fold's running items
    // count - the honest local view of the fleet.
    let lifecycle = spiral_core::running::empty_lifecycle();
    spiral_core::running::RunningAgentSource::new().snapshot(now, &lifecycle, &states)
}

/// Open the store only where it already exists. `TraceStore::open` would
/// create the home and its directories, and the app must not create
/// anything in `$SPIRAL_HOME` as a side effect of merely starting: a
/// missing `traces/` directory reads as an empty fleet.
fn open_if_present(home: &Path) -> Option<TraceStore> {
    if !home.join("traces").exists() {
        return None;
    }
    TraceStore::open(home).ok()
}

/// Does `candidate` sort strictly after `incumbent`? Both timestamps need
/// a sort key (`ts_key`); a keyed timestamp beats a keyless one, and a
/// keyless incumbent only ever keeps if the candidate is keyless too.
fn takes_over(candidate: &str, incumbent: Option<&str>) -> bool {
    match (ts_key(candidate), incumbent.map(ts_key)) {
        (Some(a), Some(Some(b))) => a > b,
        (Some(_), _) => true,
        (None, _) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The force-start endpoint, as the toast's records name it.
    const ENDPOINT: &str = "/api/runs/octo/widget#7/force-start";

    /// The queued answer the endpoint sends, as the toast's ok line.
    #[test]
    fn a_queued_answer_names_the_item() {
        assert_eq!(
            force_start_answer(
                200,
                r#"{"ok":true,"item":"octo/widget#7","span":"s1","state":"queued"}"#,
                ENDPOINT,
            ),
            Ok("Force-started octo/widget#7 - the manual run is queued.".into()),
        );
    }

    /// A JSON refusal carries the API's own words, the status and the
    /// endpoint - the structured record's one line (issue #192).
    #[test]
    fn a_refusal_carries_the_apis_words() {
        assert_eq!(
            force_start_answer(
                409,
                r#"{"error":"attempt_in_flight","message":"run 9 is still in flight - a manual run would collide with it"}"#,
                ENDPOINT,
            ),
            Err(concat!(
                "refresh failed: HTTP 409 from /api/runs/octo/widget#7/force-start - ",
                "says: run 9 is still in flight - a manual run would collide with it"
            )
            .into()),
        );
    }

    /// A body without the envelope - a gateway's HTML interstitial
    /// (issue #192) - condenses to one structured line: the status, the
    /// endpoint, the page's plain-text title, never markup.
    #[test]
    fn a_gateway_502_page_becomes_one_structured_line() {
        let words = force_start_answer(
            502,
            "<html><head><title>502 Bad Gateway</title></head><body>nginx</body></html>",
            ENDPOINT,
        )
        .expect_err("a 502 is refused");
        assert!(words.contains("gateway error"), "{words:?}");
        assert!(words.contains("HTTP 502"), "{words:?}");
        assert!(words.contains(ENDPOINT), "{words:?}");
        assert!(words.contains("Bad Gateway"), "{words:?}");
        assert!(
            !words.contains('<'),
            "no markup reaches the toast: {words:?}"
        );
        assert!(!words.contains("nginx"), "no page body: {words:?}");
        assert!(
            words.len() <= spiral_core::refresh::MAX_DESCRIPTION_BYTES,
            "{words:?}"
        );
    }

    /// A megabyte error body: the toast keeps the capped line only
    /// (issue #192's telemetry cap).
    #[test]
    fn a_huge_error_body_stays_under_the_cap() {
        let body = format!(
            "<html><title>503</title><p>{}</p></html>",
            "x".repeat(1 << 20)
        );
        let words = force_start_answer(503, &body, ENDPOINT).expect_err("a 503 is refused");
        assert!(
            words.len() <= spiral_core::refresh::MAX_DESCRIPTION_BYTES,
            "{words:?}"
        );
        assert!(!words.contains("xxxx"), "the fill stays out: {words:?}");
    }

    // -- The rename's answer shapes (issue #1595) -----------------------

    /// The rename endpoint, as the toast's records name it.
    const RENAME_ENDPOINT: &str = "/api/runs/octo/widget#7/rename";

    /// The success answer names the item and the title it now carries,
    /// the toast's ok line (issue #1595).
    #[test]
    fn a_renamed_answer_names_the_item_and_the_title() {
        assert_eq!(
            rename_answer(
                200,
                r#"{"ok":true,"item":"octo/widget#7","title":"Fix the widget","revision":3,"span":"s1"}"#,
                RENAME_ENDPOINT,
            ),
            Ok("Renamed octo/widget#7 to “Fix the widget”.".into()),
        );
    }

    /// The revision conflict - the API's own words, the status and the
    /// endpoint, one structured line (issue #192's shape, issue #1595's
    /// refusal).
    #[test]
    fn a_rename_conflict_carries_the_apis_words() {
        assert_eq!(
            rename_answer(
                409,
                r#"{"error":"revision_conflict","message":"the item is at revision 3; the editor asked for 2"}"#,
                RENAME_ENDPOINT,
            ),
            Err(concat!(
                "refresh failed: HTTP 409 from /api/runs/octo/widget#7/rename - ",
                "says: the item is at revision 3; the editor asked for 2"
            )
            .into()),
        );
    }

    /// A refusal whose body is not the JSON envelope at all - an unknown
    /// body shape - condenses to the status and the endpoint; no panic,
    /// no markup (issue #1595's unparseable-answer path).
    #[test]
    fn a_rename_refusal_with_an_unknown_body_stays_one_line() {
        let words = rename_answer(
            502,
            "<html><head><title>502 Bad Gateway</title></head><body>nginx</body></html>",
            RENAME_ENDPOINT,
        )
        .expect_err("a 502 is refused");
        assert!(words.contains("HTTP 502"), "{words:?}");
        assert!(words.contains(RENAME_ENDPOINT), "{words:?}");
        assert!(
            !words.contains('<'),
            "no markup reaches the toast: {words:?}"
        );
        assert!(
            words.len() <= spiral_core::refresh::MAX_DESCRIPTION_BYTES,
            "{words:?}"
        );
    }

    // -- The Stop control's answer shapes (issue #1570) ----------------

    /// The stop endpoint, as the toast's records name it.
    const STOP_ENDPOINT: &str = "/api/runs/octo/widget#7/stop";

    /// The accepted answer names the item and claims only the request
    /// (issues #1570, #4678).
    #[test]
    fn an_accepted_stop_answer_claims_the_request_only() {
        assert_eq!(
            run_control_answer(
                200,
                r#"{"ok":true,"item":"octo/widget#7","span":"s1","run":7}"#,
                STOP_ENDPOINT,
                ControlAction::Stop,
            ),
            Ok("Stop requested for octo/widget#7.".into()),
        );
    }

    /// The not-in-flight refusal carries the API's own words, the status
    /// and the endpoint - the structured record's one line (issue #192's
    /// shape, issue #1570's refusal).
    #[test]
    fn a_stop_refusal_carries_the_apis_words() {
        assert_eq!(
            run_control_answer(
                409,
                r#"{"error":"not_in_flight","message":"the run is not in flight - nothing to stop"}"#,
                STOP_ENDPOINT,
                ControlAction::Stop,
            ),
            Err(concat!(
                "refresh failed: HTTP 409 from /api/runs/octo/widget#7/stop - ",
                "says: the run is not in flight - nothing to stop"
            )
            .into()),
        );
    }

    /// A body that is not the JSON envelope at all - a gateway's HTML
    /// interstitial - condenses to one structured line: the status, the
    /// endpoint, the page's plain-text title, never markup (issue #1570's
    /// unparseable-answer path).
    #[test]
    fn a_gateway_502_page_becomes_one_structured_line_for_stop() {
        let words = run_control_answer(
            502,
            "<html><head><title>502 Bad Gateway</title></head><body>nginx</body></html>",
            STOP_ENDPOINT,
            ControlAction::Stop,
        )
        .expect_err("a 502 is refused");
        assert!(words.contains("HTTP 502"), "{words:?}");
        assert!(words.contains(STOP_ENDPOINT), "{words:?}");
        assert!(
            !words.contains('<'),
            "no markup reaches the toast: {words:?}"
        );
        assert!(
            words.len() <= spiral_core::refresh::MAX_DESCRIPTION_BYTES,
            "{words:?}"
        );
    }

    // -- The user-state client's answer shapes (issue #297) ------------

    /// A 200 map answers its entries as the merge's input (issue #297):
    /// every row's value kept as the exact JSON text the store stored.
    #[test]
    fn a_user_state_map_answers_its_entries() {
        let entries = user_state_answer(
            200,
            r#"{"user":"dashboard","entries":[{"namespace":"app","key":"shell","value":"/bin/zsh","ts":42},
                {"namespace":"dashboard","key":"other","value":true,"ts":7}]}"#,
        )
        .expect("a well-formed map answers");
        assert_eq!(
            entries,
            vec![
                RemoteEntry {
                    namespace: "app".into(),
                    key: "shell".into(),
                    value: "\"/bin/zsh\"".into(),
                    ts: 42,
                },
                RemoteEntry {
                    namespace: "dashboard".into(),
                    key: "other".into(),
                    value: "true".into(),
                    ts: 7,
                },
            ],
            "values arrive as the exact JSON text, namespaces included"
        );
    }

    /// Anything but a well-formed 200 is no answer (issue #297): an
    /// unreachable serve or a busy store says nothing, so the fold
    /// stays unfetched and re-asks on its cadence, never an invented
    /// empty map overwriting the local cache.
    #[test]
    fn anything_but_a_well_formed_200_is_no_answer() {
        assert!(user_state_answer(503, r#"{"error":"store_busy"}"#).is_none());
        assert!(user_state_answer(500, "boom").is_none());
        assert!(user_state_answer(200, "not json").is_none());
        assert!(user_state_answer(200, r#"{"entries":5}"#).is_none());
    }

    /// The upsert's answer (issue #297): a written write carries the
    /// backend's moment, a conflict its current entry, a busy store
    /// and an unreachable one park, a refusal names the error.
    #[test]
    fn an_upsert_answer_kinds_itself() {
        assert_eq!(
            user_state_upsert_answer(Some(200), r#"{"ok":true,"ts":900}"#),
            UpsertAnswer::Written { ts: 900 },
        );
        assert_eq!(
            user_state_upsert_answer(
                Some(409),
                r#"{"ok":false,"error":"conflict","ts":800,"value":"older","message":"stale"}"#
            ),
            UpsertAnswer::Conflict {
                ts: 800,
                value: "\"older\"".into(),
            },
            "the conflict's stored value arrives as the exact JSON text"
        );
        assert_eq!(
            user_state_upsert_answer(Some(503), r#"{"error":"store_busy"}"#),
            UpsertAnswer::Busy,
        );
        // No status (curl's own failure, or a body that never carried
        // the code): no answer.
        assert_eq!(user_state_upsert_answer(None, ""), UpsertAnswer::Busy,);
        assert!(matches!(
            user_state_upsert_answer(Some(422), r#"{"error":"bad_key"}"#),
            UpsertAnswer::Refused(reason) if reason == "bad_key"
        ));
    }

    /// The store reads (issue #192): a missing `traces/` directory is
    /// the empty fleet (a successful read), an unreadable store is the
    /// failed refresh (`None` - the fold keeps its cached list).
    #[test]
    fn a_missing_store_refreshes_and_an_unreadable_one_fails() {
        let empty = gate_home("refresh-empty");
        assert_eq!(FoldCache::default().views(&empty), Some(Vec::new()));
        assert_eq!(
            load_health(&empty, &mut FoldCache::default()),
            Some(ReactorHealth::default())
        );

        let broken = gate_home("refresh-broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("traces"), "not a directory").unwrap();
        assert_eq!(
            FoldCache::default().views(&broken),
            None,
            "the failed fleet refresh"
        );
        assert_eq!(
            load_health(&broken, &mut FoldCache::default()),
            None,
            "the failed health refresh"
        );
    }

    /// A readable store: the refresh answers the folded items.
    #[test]
    fn a_readable_store_refreshes_the_items() {
        let home = gate_home("refresh-ok");
        {
            let store = TraceStore::open(&home).unwrap();
            store
                .append(&gate_span(
                    Some("masoudghanbarii/spiral#192"),
                    Some(3),
                    "2026-12-10T10:00:00Z",
                    "event_seen",
                    "abc123def4567890",
                    &[],
                ))
                .unwrap();
        }
        let items = FoldCache::default()
            .views(&home)
            .expect("a readable store refreshes");
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0]
                .item
                .as_ref()
                .map(|item| item.to_string())
                .as_deref(),
            Some("masoudghanbarii/spiral#192"),
            "the folded item keeps its name"
        );
        assert!(load_health(&home, &mut FoldCache::default()).is_some());
    }

    /// The base URL: the loopback default, the variable's non-blank
    /// value over it.
    #[test]
    fn the_serve_base_holds_the_variable_over_the_default() {
        // The default is what a machine without the variable spells.
        let url = if std::env::var(SERVE_URL_VAR).is_ok() {
            std::env::remove_var(SERVE_URL_VAR);
            let url = serve_base();
            std::env::set_var(SERVE_URL_VAR, "left-over");
            url
        } else {
            serve_base()
        };
        assert_eq!(url, SERVE_URL);
    }

    /// The header line the daemon opens the fixtures' item's log with.
    const HEADER: &str = "# run 7 repo octo/widget issue #304\n";

    /// Issue #304: the lines the Run tab renders are scrubbed - a run
    /// log line that carries a secret-shaped token reaches the UI as
    /// the placeholder, and its neighbours pass through.
    #[test]
    fn a_run_log_tail_renders_redacted() {
        use spiral_core::redact::REDACTED;

        let home = std::env::temp_dir().join(format!("spiral-tail-redact-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let dir = home.join("logs/runs");
        let fixture = std::fs::create_dir_all(&dir).is_ok()
            && std::fs::write(
                dir.join("2026-12-18T10:00:00Z-run7-widget-fix-i304.log"),
                "# run 7 repo octo/widget issue #304\nstepping up\nauth refused for sk-Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6\ndone\n",
            )
            .is_ok();
        assert!(fixture, "the fixture log writes");
        let item = match ItemRef::parse("octo/widget#304") {
            Ok(item) => item,
            Err(e) => panic!("the item parses: {e}"),
        };
        let tail = tail_run_log(&home, &item, 7, 0);
        assert!(tail.found, "the fixture log is found");
        assert_eq!(tail.lines.len(), 4, "{:?}", tail.lines);
        assert_eq!(
            tail.lines[2],
            format!("auth refused for {REDACTED}"),
            "the secret line is scrubbed, not dropped"
        );
        assert_eq!(tail.lines[1], "stepping up", "the clean neighbour passes");
        assert!(!tail.lines.iter().any(|line| line.contains("Q1w2E3r4T5y6")));
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Issue #1565: an over-long single line (longer than one read's
    /// whole-lines budget) surfaces as a bounded chunk instead of being
    /// skipped whole - the redaction still applies, and the offset
    /// advances past the chunk so the next read picks up the rest.
    #[test]
    fn an_over_long_line_surfaces_a_bounded_chunk() {
        use spiral_core::redact::REDACTED;

        let home = std::env::temp_dir().join(format!("spiral-tail-chunk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let dir = home.join("logs/runs");
        // One line of 200 KiB with a secret-shaped token at its head:
        // the first read (64 KiB budget) must surface a redacted chunk
        // of the line, not skip the whole line.
        let huge = format!(
            "auth refused for sk-Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6 {}",
            "y".repeat(200 * 1024)
        );
        let fixture = std::fs::create_dir_all(&dir).is_ok()
            && std::fs::write(
                dir.join("2026-12-18T10:00:00Z-run7-widget-fix-i304.log"),
                format!("{HEADER}{huge}"),
            )
            .is_ok();
        assert!(fixture, "the fixture log writes");
        let item = match ItemRef::parse("octo/widget#304") {
            Ok(item) => item,
            Err(e) => panic!("the item parses: {e}"),
        };
        let tail = tail_run_log(&home, &item, 7, HEADER.len() as u64);
        assert!(tail.found, "the fixture log is found");
        assert_eq!(tail.lines.len(), 1, "one chunk of the over-long line");
        assert!(
            tail.lines[0].starts_with(&format!("auth refused for {REDACTED}")),
            "the chunk carries the redacted head: {:?}",
            tail.lines[0].chars().take(40).collect::<String>()
        );
        assert!(
            !tail.lines[0].contains("Q1w2E3r4T5y6"),
            "the chunk is scrubbed"
        );
        assert!(
            tail.lines[0].len() <= TAIL_MAX_BYTES as usize,
            "the chunk stays within the read budget"
        );
        assert_eq!(
            tail.offset,
            HEADER.len() as u64 + TAIL_MAX_BYTES,
            "the offset advances past the chunk"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Issue #1565: the chunked read resumes - a second read at the new
    /// offset surfaces the line's remainder, and once the line ends the
    /// whole-lines read takes over again.
    #[test]
    fn chunked_reads_resume_until_the_line_ends() {
        let home = std::env::temp_dir().join(format!("spiral-tail-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let dir = home.join("logs/runs");
        // A 100 KiB line followed by a normal line: two chunk reads
        // cover the over-long line, then the whole-lines read picks up
        // the tail.
        let log = format!("{}\nline after\n", "x".repeat(100 * 1024));
        let fixture = std::fs::create_dir_all(&dir).is_ok()
            && std::fs::write(
                dir.join("2026-12-18T10:00:00Z-run7-widget-fix-i304.log"),
                format!("{HEADER}{log}"),
            )
            .is_ok();
        assert!(fixture, "the fixture log writes");
        let item = match ItemRef::parse("octo/widget#304") {
            Ok(item) => item,
            Err(e) => panic!("the item parses: {e}"),
        };
        let mut offset = HEADER.len() as u64;
        let mut chunks = 0;
        let mut seen = Vec::new();
        for _ in 0..4 {
            let tail = tail_run_log(&home, &item, 7, offset);
            assert!(tail.found);
            if tail.lines.is_empty() {
                break;
            }
            chunks += 1;
            seen.extend(tail.lines.clone());
            assert!(
                tail.offset >= offset && tail.offset - offset <= TAIL_MAX_BYTES,
                "the chunk advances the offset by at most the read budget"
            );
            offset = tail.offset;
        }
        // One bounded chunk read, then the whole-lines read picks up the
        // rest of the over-long line and the line after it in one go.
        assert_eq!(chunks, 2, "a chunk read plus the whole-lines resume");
        assert_eq!(
            seen[0].len(),
            TAIL_MAX_BYTES as usize,
            "the first chunk fills the read budget"
        );
        assert_eq!(
            seen.len(),
            3,
            "the chunk, the line's tail, and the following line"
        );
        assert!(
            seen[1].starts_with('x') && !seen[1].ends_with('\n'),
            "the second chunk is the over-long line's tail"
        );
        assert_eq!(seen[2], "line after", "the resume returns the next line");
        // The chunk and the resumed lines together cover the whole
        // fixture exactly once: every line's bytes plus the file's two
        // line breaks.
        let covered: usize = seen.iter().map(|line| line.len()).sum::<usize>() + 2;
        assert_eq!(
            covered,
            100 * 1024 + 1 + "line after".len() + 1,
            "the reads cover the whole fixture, once each"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// One gate span for the read tests (`<owner>__<repo>` item file or
    /// the fleet file when there is no item).
    fn gate_span(
        item: Option<&str>,
        run: Option<u64>,
        ts: &str,
        kind: &str,
        sha: &str,
        rules: &[&str],
    ) -> Span {
        // `spiral_core` re-exports `serde_json` (the app itself never
        // depends on the crate - ADR-0001 D13's list): the attrs map
        // builds from the same json helper the store's readers use.
        let attrs = spiral_core::serde_json::json!({
            "sha": sha,
            "rules": rules,
        });
        Span::new(
            spiral_core::span::span_id("spiral", &format!("{ts}{kind}")),
            ts.into(),
            item.map(|item| item.parse().unwrap()),
            run,
            spiral_core::span::Stage::Verify,
            kind,
            "spiral",
            "v0",
            attrs.as_object().cloned().unwrap_or_default(),
        )
    }

    /// A fresh temp store home, unique per test.
    fn gate_home(tag: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!("spiral-gate-{}-{tag}", std::process::id(),));
        let _ = std::fs::remove_dir_all(&home);
        home
    }

    /// The gate read collects the recorded outcomes off the traces -
    /// the fleet hold, the item observation, the evaluated count - and
    /// reads honest `off` + no rules where no factory definition
    /// loads (the test crate's directory has none).
    #[test]
    fn the_gate_read_collects_the_outcomes_fail_soft() {
        let home = gate_home("read");
        {
            let store = TraceStore::open(&home).unwrap();
            store
                .append(&gate_span(
                    None,
                    Some(7),
                    "2026-12-10T10:00:00Z",
                    "merge_gate_held",
                    "abc123def4567890",
                    &["frozen-paths", "oversized-diff"],
                ))
                .unwrap();
            store
                .append(&gate_span(
                    Some("masoudghanbarii/spiral#235"),
                    None,
                    "2026-12-10T11:00:00Z",
                    "merge_gate_observed",
                    "abc123def4567890",
                    &["workflow-content"],
                ))
                .unwrap();
            for ts in ["2026-12-10T09:00:00Z", "2026-12-10T09:05:00Z"] {
                store
                    .append(&gate_span(
                        None,
                        None,
                        ts,
                        "merge_gate_evaluated",
                        "feed00",
                        &[],
                    ))
                    .unwrap();
            }
            // A work span of another kind never enters the gate's view.
            store
                .append(&gate_span(
                    Some("masoudghanbarii/spiral#235"),
                    Some(2),
                    "2026-12-10T12:00:00Z",
                    "event_seen",
                    "zz",
                    &[],
                ))
                .unwrap();
        }
        let view = read_merge_gate(&home, Path::new(".")).unwrap();

        // No factory definition loads from the test crate's directory:
        // the tripwire reads honestly off.
        assert_eq!(view.mode, "off");
        assert!(view.rules.is_empty());
        assert!(view.warnings.is_empty());

        // The fleet hold and the item-bound observation, in store
        // order, and the evaluated count.
        assert_eq!(view.holds.len(), 1);
        let hold = &view.holds[0];
        assert_eq!(hold.item, None);
        assert_eq!(hold.sha, "abc123def4567890");
        assert_eq!(
            hold.rules,
            vec!["frozen-paths".to_string(), "oversized-diff".to_string()]
        );
        assert_eq!(hold.run, Some(7));

        assert_eq!(view.observations.len(), 1);
        let observation = &view.observations[0];
        assert_eq!(
            observation.item,
            Some("masoudghanbarii/spiral#235".to_string())
        );
        assert_eq!(observation.rules, vec!["workflow-content".to_string()]);

        assert_eq!(view.evaluations, 2);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A store home that cannot open (the path is a file) is the error
    /// string the screen shows - never a panic, never a half read.
    #[test]
    fn a_store_home_that_cannot_open_reads_as_the_error_string() {
        let block = std::env::temp_dir().join(format!("spiral-gate-file-{}", std::process::id(),));
        let _ = std::fs::remove_file(&block);
        std::fs::write(&block, b"not a home").unwrap();

        let error = read_merge_gate(&block, Path::new(".")).unwrap_err();
        assert!(error.contains("could not create"), "got: {error}");
        let _ = std::fs::remove_file(&block);
    }

    /// The commands poll's parse (issue #1695): the `commands` array in
    /// the server's order, each entry's id and path.
    #[test]
    fn the_poll_parse_reads_the_command_array() {
        let claims = desktop_commands(
            r#"{"ok":true,"commands":[{"id":"c1","path":"/tmp/a","item":"x#1"},{"id":"c2","path":"/tmp/b"}],"dropped":[],"live_hosts":1}"#,
        );
        assert_eq!(claims.len(), 2);
        assert_eq!(claims[0].id, "c1");
        assert_eq!(claims[0].path, "/tmp/a");
        assert_eq!(claims[1].id, "c2");
        assert_eq!(claims[1].path, "/tmp/b");
    }

    /// A body that is not JSON, has no `commands`, or carries entries
    /// without an id or path yields no commands: the poll is
    /// best-effort by design.
    #[test]
    fn the_poll_parse_refuses_malformed_answers() {
        assert!(desktop_commands("not json").is_empty());
        assert!(desktop_commands(r#"{"ok":true}"#).is_empty());
        assert!(desktop_commands(
            r#"{"commands":[{"id":"c1"},{"path":"/p"},{"id":"","path":"/p2"}]}"#
        )
        .is_empty());
    }

    /// The delivered verdict (issue #1695): the folder is handed to a
    /// desktop host, and the toast says so.
    #[test]
    fn the_open_answer_names_the_delivered_folder() {
        assert_eq!(
            desktop_open_answer(200, r#"{"ok":true,"status":"delivered","command_id":"c1"}"#),
            Ok("Folder handed to the desktop host - it opens in the foreground.".into()),
        );
    }

    /// The not-delivered verdict: `ok: false` with no message falls
    /// back to the registered-hosts line - the request never opened
    /// anything in the background.
    #[test]
    fn the_no_host_answer_is_not_a_success() {
        assert_eq!(
            desktop_open_answer(200, r#"{"ok":false,"status":"no-host","command_id":"c1"}"#),
            Err("no live desktop host is registered".into()),
        );
    }

    /// A refusal carries the endpoint's own words, the path-refusal's
    /// among them.
    #[test]
    fn the_open_refusal_carries_the_apis_words() {
        assert_eq!(
            desktop_open_answer(
                400,
                r#"{"error":"path_refused","message":"/etc is not under a known Spiral directory"}"#,
            ),
            Err("/etc is not under a known Spiral directory".into()),
        );
    }

    /// A body without the envelope (an unexpected proxy page) falls
    /// back to the bare HTTP status: the words stay honest.
    #[test]
    fn the_open_unknown_body_reads_as_the_bare_status() {
        assert_eq!(
            desktop_open_answer(502, "<html>bad gateway</html>"),
            Err("the folder-open request failed (HTTP 502)".into()),
        );
    }

    /// The fold cache answers like a fresh read: a written item is folded
    /// again, a removed one leaves the list.
    #[test]
    fn the_fold_cache_follows_the_store() -> Result<(), Box<dyn std::error::Error>> {
        let home = std::env::temp_dir().join(format!("spiral-folds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let store = TraceStore::open(&home)?;
        let write =
            |issue: u64, id: &str, kind: &str| -> Result<ItemRef, Box<dyn std::error::Error>> {
                let item = ItemRef::parse(&format!("o/r#{issue}"))?;
                let span = Span::new(
                    spiral_core::span::span_id("test", id),
                    "2026-12-24T00:00:00Z".to_string(),
                    Some(item.clone()),
                    Some(1),
                    spiral_core::span::Stage::Run,
                    kind.to_string(),
                    "spiral".to_string(),
                    "1e2f3a4b5c6d".to_string(),
                    Default::default(),
                );
                store.append(&span)?;
                Ok(item)
            };
        let first = write(1, "a", "run_started")?;
        write(2, "b", "run_started")?;
        let mut folds = FoldCache::default();
        let before = folds.views(&home).ok_or("no views")?;
        assert_eq!(before.len(), 2);
        write(1, "c", "run_finished")?;
        let after = folds.views(&home).ok_or("no views")?;
        assert_eq!(after, FoldCache::default().views(&home).ok_or("no views")?);
        assert_ne!(after[0], before[0]);
        std::fs::remove_file(store.item_file_path(&first))?;
        assert_eq!(folds.views(&home).map(|v| v.len()), Some(1));
        std::fs::remove_dir_all(&home)?;
        Ok(())
    }

    /// Issue #5965: a hold written straight to the operator-hold store
    /// (without touching the trace file's mtime or length) still busts
    /// `FoldCache`'s cached view and merges into `load_detail`; clearing
    /// it restores the unheld fold. Also lists a held item with no trace
    /// file at all.
    #[test]
    fn fold_cache_and_detail_merge_operator_holds_without_stale_views(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use spiral_core::operator_hold::{HoldKind, OperatorHold};
        use spiral_store::operator_hold_store::OperatorHoldStore;

        let home = std::env::temp_dir().join(format!(
            "spiral-worker-hold-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let store = TraceStore::open(&home)?;
        let item: ItemRef = "octo/widget#41".parse()?;
        store.append(&Span::new(
            spiral_core::span::span_id("test", "hold-cache-seed"),
            "2026-12-21T00:00:00Z".to_string(),
            Some(item.clone()),
            None,
            spiral_core::span::Stage::Intake,
            "queued",
            "test",
            "fac0",
            Default::default(),
        ))?;

        let mut folds = FoldCache::default();
        let first = folds.views(&home).ok_or("views")?;
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].state, Some(spiral_core::state::ItemState::Queued));

        // Set a hold directly in the durable store (trace file unchanged).
        let now_ms = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let hold = OperatorHold::new(
            &item.to_string(),
            HoldKind::Snoozed,
            now_ms,
            Some(now_ms + 60_000),
        )?;
        OperatorHoldStore::open(&home)?.set(hold.clone())?;
        // Also a held item that has no trace file on disk.
        let traceless = OperatorHold::new("octo/widget#42", HoldKind::Parked, now_ms, None)?;
        OperatorHoldStore::open(&home)?.set(traceless)?;

        let held_views = folds.views(&home).ok_or("held views")?;
        assert_eq!(held_views.len(), 2, "held traceless item listed too");
        let held_view = held_views
            .iter()
            .find(|v| v.item.as_ref() == Some(&item))
            .ok_or("held item present")?;
        assert_eq!(held_view.state, Some(spiral_core::state::ItemState::Parked));
        assert_eq!(held_view.hold_kind, Some(HoldKind::Snoozed));

        // Detail view merges the same active hold.
        let detail = load_detail(&home, &item);
        assert_eq!(
            detail.view.state,
            Some(spiral_core::state::ItemState::Parked)
        );
        assert_eq!(detail.view.hold_kind, Some(HoldKind::Snoozed));

        // Clear the hold in the store only: cached fold must not stick.
        OperatorHoldStore::open(&home)?.clear(&item.to_string())?;
        let after_clear = folds.views(&home).ok_or("cleared views")?;
        let cleared_view = after_clear
            .iter()
            .find(|v| v.item.as_ref() == Some(&item))
            .ok_or("item still listed")?;
        assert_eq!(cleared_view.hold_kind, None);
        assert_eq!(
            cleared_view.state,
            Some(spiral_core::state::ItemState::Queued)
        );

        std::fs::remove_dir_all(&home)?;
        Ok(())
    }
}
