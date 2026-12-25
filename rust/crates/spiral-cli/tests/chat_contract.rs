//! Per-task chat contract tests (issue #187): the behaviors the issue
//! calls out, end to end over the JSON API (the live-server pattern of
//! `session_contract.rs`). The conversation rides the item's timeline
//! under the fold's chat write barrier and never moves the work item
//! it talks about; a typed request is classified at intake and
//! content-addressed (a resend is idempotent, a same-id different
//! payload 409s); a mutation or a run command answers `202
//! needs_confirmation` and the confirm edge executes it once — a run
//! command's binding validates at intake **and** revalidates at
//! execution against the latest spans, and a confirmed park or re-queue
//! appends the fold's real transition span without the chat barrier.
//! The questions hold, answer, and release past expiry with their
//! recorded fallback; every route maps its `read:chat`/`write:chat`
//! permission.

use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::chat::is_chat_span;
use spiral_core::retry::RETRY_KIND;
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::stage_history::{run_statuses, RunStatus};
use spiral_core::state::{fold, ItemState};
use spiral_store::trace::TraceStore;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

static TMP_N: AtomicUsize = AtomicUsize::new(0);

fn temp_home(tag: &str) -> PathBuf {
    let n = TMP_N.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!(
        "spiral-chat-contract-{}-{}-{}",
        std::process::id(),
        tag,
        n
    ))
}

fn item(text: &str) -> ItemRef {
    ItemRef::parse(text).unwrap()
}

/// One pipeline span appended the way ingest does.
fn fact(
    home: &Path,
    id_text: &str,
    ts: &str,
    item: &ItemRef,
    run: u64,
    kind: &str,
    attrs: serde_json::Value,
) {
    let store = TraceStore::open(home).unwrap();
    let span = Span::new(
        span_id("daemon", id_text),
        ts.into(),
        Some(item.clone()),
        Some(run),
        Stage::Run,
        kind,
        "daemon",
        "test-factory",
        attrs.as_object().cloned().unwrap_or_default(),
    );
    store.append(&span).unwrap();
}

/// Run 6: a failed run (terminal). Run 7: an in-flight one.
fn seed_runs(home: &Path, item: &ItemRef) {
    fact(
        home,
        "d1",
        "2026-12-14T09:00:00Z",
        item,
        6,
        "run_started",
        serde_json::json!({}),
    );
    fact(
        home,
        "d2",
        "2026-12-14T09:10:00Z",
        item,
        6,
        "run_finished",
        serde_json::json!({"status": "failed"}),
    );
    fact(
        home,
        "d3",
        "2026-12-15T09:00:00Z",
        item,
        7,
        "run_started",
        serde_json::json!({}),
    );
}

fn api_options(home: &Path) -> Options {
    Options {
        client_dir: String::new(),
        auth_token: String::new(),
        port: 0,
        bind: "127.0.0.1".to_string(),
        ledger: String::new(),
        logs_dir: String::new(),
        daemon_log: String::new(),
        daemon_dir: String::new(),
        daemon_dir_hint: String::new(),
        observability: String::new(),
        home: home.to_string_lossy().to_string(),
        factory_root: String::new(),
        requested_port: 0,
    }
}

fn spawn(home: &Path) -> u16 {
    let httpd = AgentDashboard::new("127.0.0.1", 0, api_options(home)).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

fn request(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
    scopes: &[&str],
) -> (u16, serde_json::Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut head = format!(
        "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n"
    );
    for scope in scopes {
        head.push_str(&format!("X-Spiral-Scopes: {scope}\r\n"));
    }
    match body {
        Some(body) => {
            head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(body.as_bytes()).unwrap();
        }
        None => {
            head.push_str("\r\n");
            stream.write_all(head.as_bytes()).unwrap();
        }
    };
    stream.flush().unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("no header terminator");
    let status: u16 = String::from_utf8_lossy(&buf[..header_end])
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (
        status,
        serde_json::from_slice(&buf[header_end + 4..]).unwrap(),
    )
}

fn get(port: u16, path: &str) -> (u16, serde_json::Value) {
    request(port, "GET", path, None, &[])
}

fn post(port: u16, path: &str, body: &str) -> (u16, serde_json::Value) {
    request(port, "POST", path, Some(body), &[])
}

const ITEM: &str = "masoudghanbarii/spiral#187";
const ITEM_FAILED: &str = "masoudghanbarii/spiral#188";

fn chat_path(item_text: &str) -> String {
    format!("/api/items/{}", item_urlencoded(item_text)) + "/chat"
}

fn item_urlencoded(item: &str) -> String {
    item.replace('#', "%23")
}

/// The item's trace spans as the fold sees them.
fn spans_of(home: &Path, item: &ItemRef) -> Vec<Span> {
    TraceStore::open(home).unwrap().read_item(item).spans
}

/// The ledger record of one request id.
fn record_of(body: &serde_json::Value, request_id: &str) -> serde_json::Value {
    body["state"]["ledger"]
        .as_array()
        .expect("a ledger array")
        .iter()
        .find(|row| row["request_id"] == serde_json::json!(request_id))
        .cloned()
        .expect("the ledger entry")
}

// ------------------------------------------- the conversation reads back

/// A plain message and an observation flow over the API, land on the
/// item's trace timeline under the fold's chat write barrier, and
/// never move the work item they talk about.
#[test]
fn the_conversation_rides_the_timeline_and_never_moves_the_item() {
    let home = temp_home("flow");
    let item_ref = item(ITEM);
    seed_runs(&home, &item_ref);
    let port = spawn(&home);

    // A plain conversational message.
    let (status, body) = post(
        port,
        &chat_path(ITEM),
        r##"{"text": "hello there", "author": "ci"}"##,
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], serde_json::json!(true));
    let entry_id = body["entry_id"].as_str().unwrap().to_string();
    assert!(!entry_id.is_empty());

    // The observation executes at once (the policy's read-only lane):
    // the deterministic reply reads the folded state and the runs.
    let (status, body) = post(port, &chat_path(ITEM), r##"{"text": "status of run 7"}"##);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["class"], serde_json::json!("observe"));
    assert_eq!(body["status"], serde_json::json!("executed"));
    let request_id = body["request_id"].as_str().unwrap().to_string();
    let reply = body["reply"].as_str().unwrap().to_string();
    assert!(
        reply.contains("building"),
        "the reply reads the fold: {reply}"
    );
    assert!(
        reply.contains("in_flight"),
        "the reply reads run 7: {reply}"
    );

    // The read side: both entries in file order, the ledger entry
    // executed, no pending questions.
    let (status, body) = get(port, &chat_path(ITEM));
    assert_eq!(status, 200);
    let entries = body["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{body}");
    assert_eq!(entries[0]["text"], serde_json::json!("hello there"));
    assert_eq!(entries[0]["kind"], serde_json::json!("message"));
    assert_eq!(entries[0]["author"], serde_json::json!("ci"));
    assert_eq!(entries[1]["request_id"], serde_json::json!(request_id));
    assert_eq!(entries[1]["kind"], serde_json::json!("executed"));
    let record = record_of(&body, &request_id);
    assert_eq!(record["status"], serde_json::json!("executed"));
    assert_eq!(record["class"], serde_json::json!("observe"));
    assert!(
        record["payload_sha"].as_str().unwrap().len() == 64,
        "the payload is fingerprinted"
    );
    assert!(body["state"]["questions"].as_array().unwrap().is_empty());
    // The version rode two CAS rounds: the intake and the executed flip.
    assert_eq!(body["state"]["version"], serde_json::json!(2));

    // The timeline: the conversation rode the item's trace as
    // chat-barriered spans beside the run spans.
    let spans = spans_of(&home, &item_ref);
    let chat_spans = spans.iter().filter(|s| is_chat_span(s)).count();
    assert_eq!(
        chat_spans,
        2,
        "both entries mirrored: {:?}",
        spans
            .iter()
            .map(|s| (&s.kind, &s.attrs))
            .collect::<Vec<_>>()
    );
    // The fold and the run statuses are untouched by the conversation.
    let folded = fold(&spans);
    assert_eq!(folded.state, Some(ItemState::Building));
    assert_eq!(run_statuses(&spans).get(&7), Some(&RunStatus::InFlight));
    assert_eq!(run_statuses(&spans).get(&6), Some(&RunStatus::Failed));
}

// ----------------------------------------------- the confirmation gate

/// A mutation answers 202 and holds; the confirm edge executes it
/// exactly once, and every replay (of the POST or of the confirm) is
/// the recorded status, never a second execution.
#[test]
fn a_mutation_confirms_once_and_every_replay_replays_its_record() {
    let home = temp_home("confirm");
    let item_ref = item(ITEM);
    seed_runs(&home, &item_ref);
    let port = spawn(&home);

    // The mutation: held at intake.
    let (status, body) = post(
        port,
        &chat_path(ITEM),
        r##"{"text": "note fixed the typo in the readme", "author": "ci"}"##,
    );
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["class"], serde_json::json!("mutate"));
    assert_eq!(body["status"], serde_json::json!("needs_confirmation"));
    let request_id = body["request_id"].as_str().unwrap().to_string();

    // The re-send of the same mutation rides the same content-addressed
    // id and replays the hold (202, duplicate), never a second record.
    let (status, body) = post(
        port,
        &chat_path(ITEM),
        r##"{"text": "note fixed the typo in the readme", "author": "ci"}"##,
    );
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["request_id"], serde_json::json!(request_id));
    assert_eq!(body["duplicate"], serde_json::json!(true));

    // The ledger still holds exactly one record; the log still holds
    // exactly one request entry.
    let (_, read) = get(port, &chat_path(ITEM));
    assert_eq!(read["state"]["ledger"].as_array().unwrap().len(), 1);
    assert_eq!(
        read["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["request_id"] == serde_json::json!(request_id))
            .count(),
        1,
        "one request entry"
    );

    // The confirm edge: approve executes.
    let (status, body) = post(
        port,
        &chat_path(ITEM),
        &format!(r##"{{"confirm_request_id": "{request_id}", "approve": true}}"##),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], serde_json::json!("executed"));
    assert_eq!(body["class"], serde_json::json!("mutate"));

    // The replay of the confirm is the recorded status: idempotent,
    // nothing re-executes, no second executed entry lands.
    let (status, body) = post(
        port,
        &chat_path(ITEM),
        &format!(r##"{{"confirm_request_id": "{request_id}", "approve": true}}"##),
    );
    assert_eq!(status, 200);
    assert_eq!(body["duplicate"], serde_json::json!(true));
    assert_eq!(body["status"], serde_json::json!("executed"));
    let (_, read) = get(port, &chat_path(ITEM));
    let entry_count = read["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["request_id"] == serde_json::json!(request_id))
        .count();
    assert_eq!(entry_count, 2, "requested + executed, once each: {read}");
    let record = record_of(&read, &request_id);
    assert_eq!(record["status"], serde_json::json!("executed"));

    // The denial lane on a second mutation: deny records the refusal,
    // replays read denied, the fold never moved.
    let (status, body) = post(
        port,
        &chat_path(ITEM),
        r##"{"text": "note a second thing"}"##,
    );
    assert_eq!(status, 202, "{body}");
    let other_id = body["request_id"].as_str().unwrap().to_string();
    let (status, body) = post(
        port,
        &chat_path(ITEM),
        &format!(r##"{{"confirm_request_id": "{other_id}", "approve": false, "author": "ci"}}"##),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], serde_json::json!("denied"));
    // The replay reads denied.
    let (_, read) = get(port, &chat_path(ITEM));
    assert_eq!(
        record_of(&read, &other_id)["status"],
        serde_json::json!("denied")
    );
    // The fold never moved — chat actions only move the item through
    // their recorded run-command spans, never the conversation.
    assert_eq!(
        fold(&spans_of(&home, &item_ref)).state,
        Some(ItemState::Building)
    );
}

// ------------------------------------------------- the run-command lane

/// A confirmed run command is a state move: a park appends the fold's
/// real `parked` span (no chat barrier, `via: chat`), a re-queue
/// appends `retry_initiated` linked to its run — while the terminal
/// and in-flight bindings refuse at intake and a binding that invalid
/// mid-flight refuses again at execution.
#[test]
fn a_confirmed_run_command_moves_the_fold_and_revalidates_at_execution() {
    let home = temp_home("runcommand");
    let item_ref = item(ITEM);
    let failed_ref = item(ITEM_FAILED);
    seed_runs(&home, &item_ref);
    fact(
        &home,
        "e1",
        "2026-12-14T09:00:00Z",
        &failed_ref,
        5,
        "run_started",
        serde_json::json!({}),
    );
    fact(
        &home,
        "e2",
        "2026-12-14T09:10:00Z",
        &failed_ref,
        5,
        "run_finished",
        serde_json::json!({"status": "failed"}),
    );
    let port = spawn(&home);

    // The terminal binding refuses at intake: a cancel against the
    // finished run 6 is refused, and nothing enters the ledger.
    let (status, body) = post(port, &chat_path(ITEM), r##"{"text": "cancel run 6"}"##);
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"], serde_json::json!("run_terminal"));
    // The in-flight binding refuses a resubmission: retry against the
    // live run 7 is refused too, nothing recorded.
    let (status, body) = post(port, &chat_path(ITEM), r##"{"text": "retry run 7"}"##);
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"], serde_json::json!("run_in_flight"));
    let (_, read) = get(port, &chat_path(ITEM));
    assert!(
        read["state"]["ledger"].as_array().unwrap().is_empty(),
        "{read}"
    );

    // A run command against an unknown run refuses unread.
    let (status, body) = post(port, &chat_path(ITEM), r##"{"text": "pause run 9"}"##);
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"], serde_json::json!("run_unknown"));

    // The live action on the in-flight run: held at intake.
    let (status, body) = post(port, &chat_path(ITEM), r##"{"text": "park run 7"}"##);
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["class"], serde_json::json!("run_command"));
    assert_eq!(body["run"], serde_json::json!(7));
    let park_id = body["request_id"].as_str().unwrap().to_string();

    // The confirm edge executes it: the fold's real `parked` span
    // lands — a confirmed chat park **is** a state move — without the
    // chat barrier attr (the fold reads it) and with the request's
    // provenance.
    let (status, body) = post(
        port,
        &chat_path(ITEM),
        &format!(r##"{{"confirm_request_id": "{park_id}", "approve": true}}"##),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], serde_json::json!("executed"));
    assert_eq!(body["run"], serde_json::json!(7));
    let spans = spans_of(&home, &item_ref);
    let parked = spans
        .iter()
        .find(|s| s.kind == "parked")
        .expect("a parked span");
    assert!(
        !is_chat_span(parked),
        "the fold reads the park: {:?}",
        parked.attrs
    );
    assert_eq!(parked.attrs["via"], serde_json::json!("chat"));
    assert_eq!(parked.attrs["request_id"], serde_json::json!(park_id));
    let folded = fold(&spans);
    assert_eq!(folded.state, Some(ItemState::Parked), "the item parked");
    // The conversation record rides beside it, barriered as ever.
    assert_eq!(
        spans.iter().filter(|s| is_chat_span(s)).count(),
        2,
        "the request and the executed entries mirrored"
    );

    // The re-queue lane on the failed item: retry binds the terminal
    // run and the confirmed `retry_initiated` span re-queues it
    // (Failed → Queued), linked to the run.
    let (status, body) = post(
        port,
        &chat_path(ITEM_FAILED),
        r##"{"text": "retry run 5"}"##,
    );
    assert_eq!(status, 202, "{body}");
    let retry_id = body["request_id"].as_str().unwrap().to_string();
    let (status, body) = post(
        port,
        &chat_path(ITEM_FAILED),
        &format!(r##"{{"confirm_request_id": "{retry_id}", "approve": true}}"##),
    );
    assert_eq!(status, 200, "{body}");
    let spans = spans_of(&home, &failed_ref);
    let retried = spans
        .iter()
        .find(|s| s.kind == RETRY_KIND)
        .expect("a retry span");
    assert_eq!(
        retried.attrs[spiral_core::retry::OF_RUN_ATTR],
        serde_json::json!(5)
    );
    assert!(!is_chat_span(retried));
    let folded = fold(&spans);
    assert_eq!(
        folded.state,
        Some(ItemState::Queued),
        "the failed item re-queued"
    );
}

/// The execution-time revalidation (pitfall 5's second leg): a binding
/// that stood at intake and fails at confirm refuses the execution,
/// leaves the request pending, and records the refused note.
#[test]
fn a_run_that_finishes_between_intake_and_confirm_refuses_at_execution() {
    let home = temp_home("revalidate");
    let item_ref = item(ITEM);
    seed_runs(&home, &item_ref);
    let port = spawn(&home);

    // The cancel binds the in-flight run 7 at intake.
    let (status, body) = post(port, &chat_path(ITEM), r##"{"text": "cancel run 7"}"##);
    assert_eq!(status, 202, "{body}");
    let request_id = body["request_id"].as_str().unwrap().to_string();

    // The run finishes in between (another writer appends the finish).
    fact(
        &home,
        "d4",
        "2026-12-15T09:30:00Z",
        &item_ref,
        7,
        "run_finished",
        serde_json::json!({"status": "success"}),
    );

    // The confirm revalidates against the latest spans and refuses —
    // the enqueue-time check never stands alone.
    let (status, body) = post(
        port,
        &chat_path(ITEM),
        &format!(r##"{{"confirm_request_id": "{request_id}", "approve": true}}"##),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"], serde_json::json!("run_terminal"));

    // The request stays pending (the run may live on elsewhere), the
    // refusal recorded as a system note on the thread.
    let (_, read) = get(port, &chat_path(ITEM));
    let record = record_of(&read, &request_id);
    assert_eq!(record["status"], serde_json::json!("pending"));
    let noted = read["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == serde_json::json!("system"))
        .expect("the refusal noted");
    assert_eq!(noted["request_id"], serde_json::json!(request_id));
    assert!(
        noted["text"].as_str().unwrap().contains("terminal"),
        "{}",
        noted["text"]
    );
}

// ------------------------------------------- content addressing & CAS

/// The request ledger is content-addressed: the same id with the same
/// payload replays; the same id with a different payload is a conflict
/// (409), the recorded one stands.
#[test]
fn a_named_request_id_replays_and_conflicts_on_payload_change() {
    let home = temp_home("intake");
    let item_ref = item(ITEM);
    seed_runs(&home, &item_ref);
    let port = spawn(&home);

    // First send: an observe request executes at once.
    let (status, body) = post(
        port,
        &chat_path(ITEM),
        r##"{"request_id": "ops-1", "text": "status"}"##,
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["request_id"], serde_json::json!("ops-1"));

    // The exact re-send: the duplicate verdict.
    let (status, body) = post(
        port,
        &chat_path(ITEM),
        r##"{"request_id": "ops-1", "text": "status"}"##,
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["duplicate"], serde_json::json!(true));
    assert_eq!(body["status"], serde_json::json!("executed"));

    // The same id, a different payload: refused.
    let (status, body) = post(
        port,
        &chat_path(ITEM),
        r##"{"request_id": "ops-1", "text": "status", "action": "note"}"##,
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"], serde_json::json!("request_conflict"));

    // A different id, the same payload: a different request (the id
    // keys the ledger), executed on its own.
    let (status, body) = post(
        port,
        &chat_path(ITEM),
        r##"{"request_id": "ops-2", "text": "status"}"##,
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["request_id"], serde_json::json!("ops-2"));
    let (_, read) = get(port, &chat_path(ITEM));
    assert_eq!(
        read["state"]["ledger"].as_array().unwrap().len(),
        2,
        "{read}"
    );
}

// ------------------------------------------------------ the questions

/// A question holds until answered; a born-expired one releases on the
/// next edge with its recorded fallback; an answer to a gone question
/// is a 404. The releases are recorded in the thread log.
#[test]
fn questions_hold_release_on_answer_and_expire_with_their_fallback() {
    let home = temp_home("questions");
    let item_ref = item(ITEM);
    seed_runs(&home, &item_ref);
    let port = spawn(&home);

    // The bot asks, holding the in-flight run's answer slot.
    let (status, body) = post(
        port,
        &chat_path(ITEM),
        r##"{"ask": {"prompt": "stop run 7 or let it finish?", "expires_in_s": 3600, "run": 7, "fallback": "let it finish"}, "author": "spiral"}"##,
    );
    assert_eq!(status, 200, "{body}");
    let question_id = body["question_id"].as_str().unwrap().to_string();
    assert!(!question_id.is_empty());
    assert_eq!(body["fallback"], serde_json::json!("let it finish"));

    // The hold reads back with its run and expiry.
    let (_, read) = get(port, &chat_path(ITEM));
    let questions = read["state"]["questions"].as_array().unwrap();
    assert_eq!(questions.len(), 1, "{read}");
    assert_eq!(questions[0]["question_id"], serde_json::json!(question_id));
    assert_eq!(questions[0]["run"], serde_json::json!(7));

    // Answering an unknown question is a 404, unread.
    let (status, body) = post(
        port,
        &chat_path(ITEM),
        r##"{"question_id": "no-such", "answer": "yes"}"##,
    );
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"], serde_json::json!("unknown_question"));

    // The answered hold releases; the answer is recorded.
    let (status, body) = post(
        port,
        &chat_path(ITEM),
        &format!(r##"{{"question_id": "{question_id}", "answer": "stop it", "author": "ci"}}"##),
    );
    assert_eq!(status, 200, "{body}");
    let (_, read) = get(port, &chat_path(ITEM));
    assert!(
        read["state"]["questions"].as_array().unwrap().is_empty(),
        "{read}"
    );
    let answered = read["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == serde_json::json!("answer"))
        .expect("the answer recorded");
    assert_eq!(answered["text"], serde_json::json!("stop it"));

    // A born-expired question (expiry already past at the ask) holds
    // through its own POST — the sync ran before the hold — and
    // releases on the very next edge with the fallback recorded.
    let (status, body) = post(
        port,
        &chat_path(ITEM),
        r##"{"ask": {"prompt": "should I retry run 6?", "expires_in_s": 0, "run": 6, "fallback": "resume queued"}, "author": "spiral"}"##,
    );
    assert_eq!(status, 200, "{body}");
    let born_id = body["question_id"].as_str().unwrap().to_string();
    // Any next write edge syncs first: the hold is gone before the
    // message lands, the release recorded as a system entry.
    let (status, _) = post(
        port,
        &chat_path(ITEM),
        r##"{"text": "checking on the hold", "author": "ci"}"##,
    );
    assert_eq!(status, 200);
    let (_, read) = get(port, &chat_path(ITEM));
    assert!(
        read["state"]["questions"].as_array().unwrap().is_empty(),
        "{read}"
    );
    let release = read["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == serde_json::json!("system"))
        .expect("the release recorded");
    assert!(
        release["text"].as_str().unwrap().contains(&born_id),
        "{}",
        release["text"]
    );
    assert!(
        release["text"].as_str().unwrap().contains("resume queued"),
        "the fallback named: {}",
        release["text"]
    );
}

// ------------------------------------------------------- body hygiene

/// Malformed bodies answer 400 readable, an unknown request id is a
/// 404, and an oversized body is a 413 — the store never reads past
/// its cap.
#[test]
fn the_chat_edge_shaped_errors_read_back() {
    let home = temp_home("errors");
    let item_ref = item(ITEM);
    seed_runs(&home, &item_ref);
    let port = spawn(&home);

    // No text at all.
    let (status, body) = post(port, &chat_path(ITEM), r##"{"author": "ci"}"##);
    assert_eq!(status, 400, "{body}");
    // Not an object.
    let (status, body) = post(port, &chat_path(ITEM), "[1,2,3]");
    assert_eq!(status, 400, "{body}");
    // An ask without a prompt.
    let (status, body) = post(port, &chat_path(ITEM), r##"{"ask": {}}"##);
    assert_eq!(status, 400, "{body}");
    // A confirm without the approve bit.
    let (status, body) = post(port, &chat_path(ITEM), r##"{"confirm_request_id": "x"}"##);
    assert_eq!(status, 400, "{body}");
    // Confirming an unknown request id is a 404.
    let (status, body) = post(
        port,
        &chat_path(ITEM),
        r##"{"confirm_request_id": "no-such", "approve": true}"##,
    );
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"], serde_json::json!("unknown_request"));
    // A malformed item reference is the classified not-found (issue
    // #282, 404 `invalid_key`) — unread, never a bogus 500.
    let (status, body) = post(
        port,
        &chat_path("masoudghanbarii/spiral#-1"),
        r##"{"text": "hi"}"##,
    );
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"], serde_json::json!("invalid_key"));
    // An oversized body is refused unread with 413 (the declared
    // length is checked at the head, before any body byte is read —
    // the head-only socket the other endpoint tests use).
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let oversized_path = chat_path(ITEM);
    write!(
        stream,
        "POST {oversized_path} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Length: 999999\r\n\r\n"
    )
    .unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    let raw = String::from_utf8_lossy(&buf);
    assert!(
        raw.starts_with("HTTP/1.0 413") || raw.starts_with("HTTP/1.1 413"),
        "the oversized body is a 413: {raw}"
    );
    let json_start = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a header terminator");
    let oversized: serde_json::Value = serde_json::from_slice(&buf[json_start + 4..]).unwrap();
    assert_eq!(oversized["error"], serde_json::json!("body_too_large"));
    // The thread never recorded any of the refused shapes.
    let (_, read) = get(port, &chat_path(ITEM));
    assert!(read["entries"].as_array().unwrap().is_empty(), "{read}");
}

// ------------------------------------------------------ route mapping

/// The routes map their (action, resource) permissions: the read needs
/// `read:chat`, the write `write:chat`, and no other scope stands in.
#[test]
fn the_chat_routes_map_their_permissions() {
    let home = temp_home("perm");
    let item_ref = item(ITEM);
    seed_runs(&home, &item_ref);
    let port = spawn(&home);
    let path = chat_path(ITEM);

    // The read scoped to the wrong resource is the named refusal.
    let (status, body) = request(port, "GET", &path, None, &["write:chat"]);
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"], serde_json::json!("insufficient_scope"));
    assert_eq!(body["required_scope"], serde_json::json!("read:chat"));
    // ... the right one reads.
    let (status, _) = request(port, "GET", &path, None, &["read:chat"]);
    assert_eq!(status, 200);
    // The write without `write:chat` refuses, with it passes.
    let (status, body) = request(
        port,
        "POST",
        &path,
        Some(r##"{"text": "hi"}"##),
        &["read:chat"],
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["required_scope"], serde_json::json!("write:chat"));
    let (status, body) = request(
        port,
        "POST",
        &path,
        Some(r##"{"text": "hi"}"##),
        &["write:chat"],
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], serde_json::json!(true));
}
