//! spiral-app::worker — the one background thread the app owns (ADR-0001
//! A1): it receives the core's [`Effect`]s, satisfies each by reading the
//! trace store through `spiral-store` and answers with messages over a
//! channel. Since [A5] (issue #31) it also performs the human actions the
//! palette asks for — a comment, a label add or removal — through
//! `spiral-exec`'s `GitHub`, and answers each with a
//! `Msg::ActionFinished` for the toast.
//!
//! Reads only, always (the app never writes spans to the trace store,
//! ADR-0001 D15). The trigger rules are the one exception (issue #131):
//! they are configuration, not spans — creating and deleting rules
//! writes only the `triggers/` artifact's own tables, never the trace
//! files. The manual run (issue #141) takes a third road that keeps the
//! letter of D15: a POST against the serve process's JSON API through
//! `curl` — the endpoint appends the `force_started` span, the intake
//! reconcile turns it into the elevated queue entry, and this thread
//! never writes a store file. Every failure — a missing store, an
//! unreadable directory, a vanished item file, a failed gh call, a
//! serve process that is not up or answers a refusal — becomes an
//! answer the app can show (an empty read, an error toast), never a
//! panic: the app shows "No traces yet. Run `spiral ingest`." and
//! nothing fails.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};

use spiral_core::app::{
    detail, factory_view, Effect, ItemDetail, Msg, ReactorHealth, RunTail, StreamHealth,
    TriggersCounts, TriggersView, TAIL_MAX_BYTES,
};
use spiral_core::scorecard::{scorecards, Scorecard};
use spiral_core::span::{ts_key, ItemRef, Span};
use spiral_core::state::fold;
use spiral_core::trigger_engine::TriggerRule;
use spiral_exec::github::{GhCli, GhError, GitHub};
use spiral_store::factory_files::load_factory;
use spiral_store::run_logs::{find_run_log, snapshot_for_run, tail_lines};
use spiral_store::trace::TraceStore;

/// The reader thread's whole life: one effect per message, one answer per
/// effect, until the app drops its end and the channel closes.
pub fn run(home: PathBuf, effects: Receiver<Effect>, out: Sender<Msg>) {
    // The one gh client the actions go through (issue #31); the token is
    // `gh`'s own, found on PATH (ADR-0001 D12).
    let gh = GhCli::default();
    while let Ok(effect) = effects.recv() {
        match effect {
            Effect::LoadItems => {
                let _ = out.send(Msg::ItemsLoaded(load_items(&home)));
            }
            Effect::LoadHealth => {
                let _ = out.send(Msg::HealthLoaded(load_health(&home)));
            }
            Effect::LoadDetail(item) => {
                let _ = out.send(Msg::DetailLoaded(Box::new(load_detail(&home, &item))));
            }
            // The factory view ([A6], issue #39): the factory files
            // under the repo root (the checkout the app runs in), the
            // whole trace store beside them.
            Effect::LoadFactory => {
                let _ = out.send(load_factory_view(&home, Path::new(".")));
            }
            // The trigger rules (issue #131): reads answer the screen's
            // view; the create/delete write only the rules table and
            // answer the toast's words both ways.
            Effect::LoadTriggers => {
                let _ = out.send(Msg::TriggersLoaded(read_triggers(&home)));
            }
            Effect::CreateTrigger(rule) => {
                let _ = out.send(Msg::TriggersWritten(create_trigger(&home, &rule)));
            }
            Effect::DeleteTrigger(id) => {
                let _ = out.send(Msg::TriggersWritten(delete_trigger(&home, &id)));
            }
            Effect::TailRunLog { item, run, offset } => {
                let _ = out.send(Msg::RunTailLoaded(tail_run_log(&home, &item, run, offset)));
            }
            // The human actions ([A5], issue #31): one gh call, one
            // ActionFinished answer — the toast's words both ways.
            Effect::Comment { .. } | Effect::AddLabel { .. } | Effect::RemoveLabel { .. } => {
                if let Some(answer) = run_action(&gh, &effect) {
                    let _ = out.send(answer);
                }
            }
            // The manual run (issue #141): one POST against the serve
            // process's force-start endpoint — the app performs it the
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
            // The rename (issue #1673): one POST against the serve
            // process's alias endpoint — again the subprocess edge, the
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
            // store's table — a read, so the subprocess edge does not
            // apply, exactly like LoadItems and LoadHealth. A missing
            // table is the empty one: the app shows item references
            // until the first rename lands.
            Effect::LoadAliases => {
                let _ = out.send(Msg::AliasesLoaded(load_aliases(&home)));
            }
            // Never reaches this thread: the shell opens the browser from
            // the paint pass ([A5], issue #31).
            Effect::OpenUrl(_) => {}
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
            // The settings file is written on the window thread (the
            // shell's own carry of the fold's effect, issue #50): the
            // reader thread only ever reads, so this arm is a stop.
            Effect::SaveSettings(_) => {}
        }
    }
}

/// Perform one human-action effect through GitHub (ADR-0001 A5, issue
/// #31) and shape its answer: success names what was done, failure the
/// error text as is — the toast's words both ways. `None` for the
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
/// into a toast. The comment body goes as written — no marker (ADR-0001
/// D3) — so the daemon reads it as human input.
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
/// ride a subprocess edge — no credential headers, exactly the loopback
/// trust the shipped dashboard keeps (serve's anonymous-loopback
/// credential carries `write:runs`). The answer goes to the toast's
/// words both ways: a queued run names the item, a refusal carries the
/// API's own message, an unreachable serve (no `spiral serve` running,
/// no `curl` on PATH) says so in plain text.
fn force_start(base: &str, item: &ItemRef) -> Result<String, String> {
    let url = format!("{}/api/runs/{item}/force-start", base.trim_end_matches('/'));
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
    // before it. No line that parses means the POST never reached HTTP —
    // the stderr text is the honest words.
    let (body, code) = match text.rsplit_once('\n') {
        Some((body, status)) => (body, status.trim().parse::<u16>().ok()),
        None => ("", None),
    };
    match code {
        Some(status) => force_start_answer(status, body),
        None => Err(format!(
            "spiral serve on {base} did not answer: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

/// The POST's (status, body) pair as the toast's answer (issue #141):
/// 200 names the item the manual run queued; every other status carries
/// the endpoint's own `message` — the gate refusals' words among them —
/// and a body without one falls back to the bare HTTP status. Pure, so
/// the tests can cover the words without a server.
fn force_start_answer(status: u16, body: &str) -> Result<String, String> {
    let value: spiral_core::serde_json::Value =
        spiral_core::serde_json::from_str(body).unwrap_or_default();
    match status {
        200 => {
            let item = value
                .get("item")
                .and_then(|item| item.as_str())
                .unwrap_or("");
            Ok(format!("Force-started {item} — the manual run is queued."))
        }
        _ => {
            let message = value
                .get("message")
                .and_then(|message| message.as_str())
                .unwrap_or("")
                .to_string();
            if message.is_empty() {
                Err(format!("the force-start request failed (HTTP {status})"))
            } else {
                Err(message)
            }
        }
    }
}

/// The rename's POST, answered (issue #1673). The body is the item and
/// the alias as the operator wrote it; the serve validates, writes the
/// table, stamps the trace and answers with the sentence the toast
/// shows — the same shape as the force-start answer. The app-side
/// words (`Err`) only cover the edge failing: curl missing, serve
/// down, a status that is not an answer.
fn set_alias(base: &str, item: &ItemRef, alias: &str) -> Result<String, String> {
    let url = format!("{}/api/aliases", base.trim_end_matches('/'));
    // The JSON body, escaped by hand — the crate pins only serde, and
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

/// One JSON string, quoted and escaped — the minimal escape for the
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
/// subprocess edge does not apply — the same exemption LoadItems and
/// LoadHealth ride. A missing table is the empty one.
fn load_aliases(home: &Path) -> std::collections::BTreeMap<String, String> {
    let dir = home.join("aliases");
    let store = match spiral_store::alias_store::AliasStore::open_dir(&dir) {
        Ok(store) => store,
        Err(_) => return std::collections::BTreeMap::new(),
    };
    store.list().unwrap_or_default()
}

/// Fold every item the store holds, in the store's order (owner, repo,
/// issue). Items whose fold lost their identity (an empty or vanished
/// file) are dropped: the list only shows items it can name.
fn load_items(home: &Path) -> Vec<spiral_core::state::ItemView> {
    let Some(store) = open_if_present(home) else {
        return Vec::new();
    };
    let Ok(items) = store.list_items() else {
        return Vec::new();
    };
    items
        .iter()
        .map(|item| fold(&store.read_item(item).spans))
        .filter(|view| view.item.is_some())
        .collect()
}

/// One item's detail (ADR-0001 A3, issue #28): the item's spans read
/// from the store, handed to `spiral_core::app::detail` — pure — which
/// folds them into the [`ItemDetail`] the inspector paints. Every
/// failure — a missing store, a vanished item file — becomes the empty
/// detail (the item named, nothing else), never a panic.
fn load_detail(home: &Path, item: &ItemRef) -> ItemDetail {
    match open_if_present(home) {
        Some(store) => detail(item, store.read_item(item).spans.as_slice()),
        None => detail(item, &[]),
    }
}

/// The factory view ([A6], issue #39): read `factory/` under the repo
/// checkout, then fold the whole trace store through the pure
/// `factory_view`, answering [`Msg::FactoryLoaded`] both ways — the
/// view, or the validation errors (as one text, the errors joined) the
/// screen shows when the files are missing or do not parse. Every
/// failure stays an answer, never a panic.
pub fn load_factory_view(home: &Path, repo_root: &Path) -> Msg {
    let factory = match load_factory(repo_root) {
        Ok((factory, _invariants, _version)) => factory,
        Err(errors) => return Msg::FactoryLoaded(Err(errors.to_string())),
    };
    let (spans, cards) = read_all_spans(home);
    Msg::FactoryLoaded(Ok(factory_view(&factory, &spans, &cards)))
}

/// The trigger rules' view (issue #131): the rules table, the handoff
/// pointers and the counts, as the core's [`TriggersView`] the screen
/// paints. A missing store is the empty view with `present: false` —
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
/// A duplicate id is the failure "already exists" — the table keeps its
/// original rule.
pub fn create_trigger(home: &Path, rule: &TriggerRule) -> Result<String, String> {
    // The feature is strictly opt-in (issue #131): a write against an
    // unmigrated store refuses with the migration hint, before any I/O.
    if !spiral_store::trigger_state::present(home) {
        return Err("the trigger artifact is absent — run `spiral triggers up` first".into());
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
        return Err("the trigger artifact is absent — run `spiral triggers up` first".into());
    }
    match spiral_store::trigger_state::delete_rule(home, id) {
        Ok(true) => Ok(format!("Deleted trigger {id}")),
        Ok(false) => Err(format!("No trigger of id {id:?}")),
        Err(e) => Err(e.to_string()),
    }
}

/// The whole fleet's spans, in the store's item order, with the
/// scorecards folded one item at a time — run numbers restart per item,
/// so the runs of different items must not share a window. Every
/// failure — a missing store, an unreadable directory — reads as an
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
/// issue #30): find the log under the store home — `spiral ingest`
/// mirrors the daemon's `logs/runs/` files there (issue #82), so the
/// app reads only its own area and never the daemon's home — then read
/// at most [`TAIL_MAX_BYTES`] of complete lines from `offset`. Every
/// failure — no mirror yet, no log, an unreadable file — becomes the
/// honest answer (`found: false` for a missing log; an empty read with
/// the offset held, never a move backwards, for an unreadable one),
/// never a panic.
fn tail_run_log(home: &Path, item: &ItemRef, run: u64, offset: u64) -> RunTail {
    let mut answer = RunTail {
        item: item.clone(),
        run,
        found: false,
        lines: Vec::new(),
        offset,
        // The finished-run snapshot gate (issue #117): what the store
        // knows about this run's archived snapshot, read here where the
        // bytes live — the fold combines it with the trace truth.
        snapshot: snapshot_for_run(home, run, item.issue),
    };
    let Some(log) = find_run_log(home, run, item.issue) else {
        return answer;
    };
    answer.found = true;
    match tail_lines(&log, offset, TAIL_MAX_BYTES) {
        Ok((lines, offset)) => {
            answer.lines = lines;
            answer.offset = offset;
        }
        Err(_) => {
            answer.lines = Vec::new();
            answer.offset = offset;
        }
    }
    // A single line longer than one read's budget can never surface in
    // the bounded read: skip past it whole, so the tail keeps up with
    // the log rather than stalling on it.
    if answer.lines.is_empty() && answer.offset == offset {
        answer.offset = skip_oversized_line(&log, offset, TAIL_MAX_BYTES);
    }
    answer
}

/// The offset of the first line break past `offset + max_bytes`
/// ([`TAIL_MAX_BYTES`]), so an over-long single line is skipped whole;
/// an incomplete *tail* line (the writer is mid-line) and a line with no
/// break inside the scan horizon leave the offset where it was. The
/// scan is bounded at 16 MiB per call.
fn skip_oversized_line(log: &Path, offset: u64, max_bytes: u64) -> u64 {
    const SCAN_LIMIT: u64 = 16 * 1024 * 1024;
    let start = offset.saturating_add(max_bytes);
    let Ok(mut file) = std::fs::File::open(log) else {
        return offset;
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        return offset;
    }
    let mut buffer = [0u8; 8192];
    let mut scanned = 0u64;
    loop {
        match file.read(&mut buffer) {
            Ok(0) => return offset,
            Err(_) => return offset,
            Ok(bytes) => {
                if let Some(break_at) = buffer[..bytes].iter().position(|&byte| byte == b'\n') {
                    return start + scanned + break_at as u64 + 1;
                }
                scanned += bytes as u64;
                if scanned >= SCAN_LIMIT {
                    return offset;
                }
            }
        }
    }
}

/// The reactor health (ADR-0001 A1): the newest span timestamp across the
/// fleet, and the stream health. The trace store holds no stream spans
/// yet — the daemon's stream kinds arrive with [F3] — so the stream word
/// stays the honest `no-data` until then.
fn load_health(home: &Path) -> ReactorHealth {
    let Some(store) = open_if_present(home) else {
        return ReactorHealth::default();
    };
    let Ok(items) = store.list_items() else {
        return ReactorHealth::default();
    };

    let mut last_ingest_ts: Option<String> = None;
    for item in items {
        let view = fold(&store.read_item(&item).spans);
        if let Some(ts) = view.last_ts {
            if takes_over(ts.as_str(), last_ingest_ts.as_deref()) {
                last_ingest_ts = Some(ts);
            }
        }
    }

    ReactorHealth {
        last_ingest_ts,
        stream: StreamHealth::NoData,
    }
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

    /// The queued answer the endpoint sends, as the toast's ok line.
    #[test]
    fn a_queued_answer_names_the_item() {
        assert_eq!(
            force_start_answer(
                200,
                r#"{"ok":true,"item":"octo/widget#7","span":"s1","state":"queued"}"#,
            ),
            Ok("Force-started octo/widget#7 — the manual run is queued.".into()),
        );
    }

    /// A gate refusal carries the endpoint's own words, not a bare code.
    #[test]
    fn a_refusal_carries_the_apis_words() {
        assert_eq!(
            force_start_answer(
                409,
                r#"{"error":"attempt_in_flight","message":"run 9 is still in flight — a manual run would collide with it"}"#,
            ),
            Err("run 9 is still in flight — a manual run would collide with it".into()),
        );
    }

    /// A body without the envelope (an unexpected proxy page) falls back
    /// to the bare HTTP status: the words stay honest.
    #[test]
    fn an_unknown_body_reads_as_the_bare_status() {
        assert_eq!(
            force_start_answer(502, "<html>bad gateway</html>"),
            Err("the force-start request failed (HTTP 502)".into()),
        );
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
}
