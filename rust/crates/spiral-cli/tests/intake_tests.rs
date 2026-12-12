//! `spiral intake` — the gates and the loop, in-process (issue #40).
//! The tests drive [`run_with`] and [`stream_loop`] with the scripted
//! fakes of `spiral-exec::stream`: no test spawns a process, and none
//! reaches the network (ADR-0001 D2). The signatures ride the two
//! offline-computed vectors (Python's `hmac`/`hashlib` over the exact
//! canonical body bytes), so the loop verifies against real HMACs.

use spiral_cli::intake::{run_with, stream_loop, LoopHooks, RunnerWiring};
use spiral_core::span::ItemRef;
use spiral_exec::stream::{FakeEventSource, FakeEventSourceFactory};
use spiral_store::trace::TraceStore;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path; cleaned up by each test's own remove_dir_all.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "spiral-intake-cli-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ))
}

/// The distinctive relay values the redaction test greps for: anything
/// that copied them into a span or a log line would show them.
const RELAY_URL: &str = "https://relay.example/redaction-probe";
const HOOK_SECRET: &str = "redaction-probe-secret-key-42";

/// A factory checkout under `root`, the proven pair of
/// `run_contract.rs`, with the intake mode set per test (`[modes] intake
/// "on"` is the only difference between the two shapes).
const FACTORY_TOML: &str = r#"schema = 1
trusted_authors = ["masoudghanbarii"]

[modes]            # off | shadow | on  (ADR-0001, D10)
verify = "off"
release = "off"
rollback = "off"
improve = "off"
intake = "{intake_mode}"

[promotion]
after = 5

[budgets]
retries_per_item = 3
run_minutes = 60
runs_per_hour = 10

[models]
chain = ["test/model"]

[release]
quiet_minutes = 5

[watch]
minutes = 10

[improve]
max_open = 5
trial_items = 2

[frozen]
paths = ["scripts/ci.sh"]

[[target]]
repo = "masoudghanbarii/spiral"
default_branch = "master"
release = "tag"
cd = false
"#;

const INVARIANTS_TOML: &str = r#"schema = 1

[ceilings]
retries_per_item = 5
run_minutes = 90
runs_per_hour = 20
improve_max_open = 10

[frozen]
paths = ["scripts/ci.sh"]
"#;

fn write_factory(root: &Path, intake_mode: &str) {
    let factory_dir = root.join("factory");
    std::fs::create_dir_all(&factory_dir).unwrap();
    std::fs::write(
        factory_dir.join("factory.toml"),
        FACTORY_TOML.replace("{intake_mode}", intake_mode),
    )
    .unwrap();
    std::fs::write(factory_dir.join("invariants.toml"), INVARIANTS_TOML).unwrap();
}

/// The local home's `local.toml` with the relay configuration.
fn write_local(home: &Path, relay: Option<(&str, &str)>) {
    let text = match relay {
        Some((url, secret)) => {
            format!("[intake]\nrelay_url = \"{url}\"\nhook_secret = \"{secret}\"\n")
        }
        None => String::new(),
    };
    std::fs::write(home.join("local.toml"), text).unwrap();
}

/// The webhook body the tests sign: issue `issue` of the watched repo,
/// opened by the trusted author. The exact byte order matters: the
/// digests below are computed over exactly this text.
fn body(issue: u64) -> String {
    format!(
        "{{\"action\":\"opened\",\"sender\":{{\"login\":\"masoudghanbarii\"}},\
         \"repository\":{{\"full_name\":\"masoudghanbarii/spiral\"}},\
         \"issue\":{{\"number\":{issue}}}}}"
    )
}

/// One smee-style SSE `data:` line: the parsed envelope the Python
/// relay forwards, `{headers, body}`, with the signature over *the
/// body's canonical bytes* — the probe secret's HMAC-SHA256.
fn envelope_line(delivery: &str, issue: u64, signature: &str) -> String {
    format!(
        "data: {{\"headers\":{{\"x-github-event\":\"issues\",\
         \"x-github-delivery\":\"{delivery}\",\
         \"x-hub-signature-256\":\"sha256={signature}\"}},\"body\":{}}}",
        body(issue)
    )
}

/// `sha256(redaction-probe-secret-key-42, body(40))`, computed offline
/// with Python's `hmac`/`hashlib`.
const D40: &str = "4e698f04ce17bb26f64c2297cac7d236b71d8a0bf2aac66221ccef66d8816ca0";
/// `sha256(redaction-probe-secret-key-42, body(41))`, computed offline.
const D41: &str = "e3082fcc56aeb94f74d8dfb303dc085f5d9a7cfd08c4fa6706d4111dd0a1b548";
/// A well-formed header over the wrong bytes: rejected (fail-closed).
const ZERO_DIGEST: &str = "0000000000000000000000000000000000000000000000000000000000000000";

// ---------------------------------------------------------------------------
// The gates: the capability is off, the factory is bad, the relay unset
// ---------------------------------------------------------------------------

#[test]
fn an_unknown_flag_exits_two() {
    let home = temp_dir("flags-home");
    std::fs::create_dir_all(&home).unwrap();
    let root = temp_dir("flags-root");
    std::fs::create_dir_all(&root).unwrap();
    write_factory(&root, "off");
    assert_eq!(run_with(&home, &root, &["--once".to_string()]), 2);
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_missing_factory_exits_two_and_spawns_nothing() {
    let home = temp_dir("norf-home");
    std::fs::create_dir_all(&home).unwrap();
    let root = temp_dir("norf-root");
    std::fs::create_dir_all(&root).unwrap();
    // No factory files at all: no intake, no store activity.
    assert_eq!(run_with(&home, &root, &[]), 2);
    let store = TraceStore::open(&home).unwrap();
    assert!(store.fleet_spans().is_empty());
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_capability_gate_exits_two_until_turned_on() {
    // The issue's acceptance: `spiral intake` exits 2 unless
    // `[modes] intake = "on"`.
    let home = temp_dir("off-home");
    std::fs::create_dir_all(&home).unwrap();
    write_local(&home, Some((RELAY_URL, HOOK_SECRET)));
    let root = temp_dir("off-root");
    std::fs::create_dir_all(&root).unwrap();
    write_factory(&root, "off");
    assert_eq!(run_with(&home, &root, &[]), 2);
    // The off gate is not a store error: the store exists, empty.
    let store = TraceStore::open(&home).unwrap();
    assert!(store.fleet_spans().is_empty());
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_missing_or_empty_relay_configuration_exits_two() {
    // No local.toml at all.
    let home = temp_dir("conf-missing");
    std::fs::create_dir_all(&home).unwrap();
    let root = temp_dir("conf-missing-root");
    std::fs::create_dir_all(&root).unwrap();
    write_factory(&root, "on");
    assert_eq!(run_with(&home, &root, &[]), 2);

    // A local.toml without the `[intake]` table.
    let home = temp_dir("conf-empty");
    std::fs::create_dir_all(&home).unwrap();
    write_local(&home, None);
    assert_eq!(run_with(&home, &root, &[]), 2);

    // An empty secret verifies nothing: refused like a missing one.
    let home = temp_dir("conf-empty-secret");
    std::fs::create_dir_all(&home).unwrap();
    write_local(&home, Some((RELAY_URL, "")));
    assert_eq!(run_with(&home, &root, &[]), 2);

    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

// ---------------------------------------------------------------------------
// The loop: gates, spans and the reconnect, scripted end to end
// ---------------------------------------------------------------------------

#[test]
fn the_loop_judges_events_and_lives_through_a_break() {
    let home = temp_dir("loop-home");
    std::fs::create_dir_all(&home).unwrap();
    write_local(&home, Some((RELAY_URL, HOOK_SECRET)));
    let root = temp_dir("loop-root");
    std::fs::create_dir_all(&root).unwrap();
    write_factory(&root, "on");
    let store = TraceStore::open(&home).unwrap();

    // Sources: one event then a break; a scripted failed open; one good
    // event plus one bad-signed event, then a break again.
    let source_one = FakeEventSource::new_broken(
        [
            ": relay keepalive".to_string(),
            String::new(),
            envelope_line("del-ok1", 40, D40),
            String::new(),
        ],
        "curl_exit_7",
    );
    let source_two = FakeEventSource::new_broken(
        [
            envelope_line("del-ok2", 41, D41),
            String::new(),
            envelope_line("del-bad", 40, ZERO_DIGEST),
            String::new(),
        ],
        "curl_exit_28",
    );
    let opener = FakeEventSourceFactory::new([Some(source_one), None, Some(source_two)]);
    let stop_opener = opener.clone();

    // The clock's calls, one per event or stream edge: 10.0 opens the
    // stream, 11.0 judges the first event, 60.0 the first break, 63.0
    // the reopen (the gap is 3.0), 64.0 and 65.0 the next two events,
    // 70.0 the last break.
    let epochs: Vec<f64> = vec![10.0, 11.0, 60.0, 63.0, 64.0, 65.0, 70.0];
    let epoch_queue = Rc::new(RefCell::new(VecDeque::from(epochs.clone())));
    let mut now_fn = {
        let queue = Rc::clone(&epoch_queue);
        move || {
            queue
                .borrow_mut()
                .pop_front()
                .expect("the script ran out of epochs")
        }
    };
    let sleeps = Rc::new(RefCell::new(Vec::new()));
    let mut sleep_fn = {
        let sleeps = Rc::clone(&sleeps);
        move |seconds: u64| sleeps.borrow_mut().push(seconds)
    };
    let mut stop_fn = move || stop_opener.is_exhausted();
    let mut hooks = LoopHooks {
        now: &mut now_fn,
        sleep: &mut sleep_fn,
        stop: &mut stop_fn,
    };
    let state = stream_loop(
        &opener,
        HOOK_SECRET,
        &store,
        &factory_of(&root),
        "loop-version",
        &mut hooks,
        None,
    );

    // The queue: exactly the two signed events, in order.
    let deliveries: Vec<String> = state.queue.iter().map(|job| job.delivery.clone()).collect();
    assert_eq!(deliveries, vec!["del-ok1", "del-ok2"]);
    assert_eq!(state.queue[0].item.issue, 40);
    assert_eq!(state.queue[1].item.issue, 41);
    assert_eq!(state.queue[0].queued_epoch, 11.0);
    assert_eq!(state.queue[1].queued_epoch, 64.0);
    // The cooldown and cap windows are fed by the enqueues, and the
    // bad-signed delivery is recorded nowhere.
    assert_eq!(state.run_timestamps, vec![11.0, 64.0]);
    assert!(state.deliveries.contains_key("del-ok1"));
    assert!(state.deliveries.contains_key("del-ok2"));
    assert!(!state.deliveries.contains_key("del-bad"));
    assert_eq!(state.last_run_by_item.len(), 2);

    // The item files: the signed events' event_seen/queued pairs, and
    // the bad event's transport skip on #40. Two spans of one event
    // share the event's ts, so the store orders pairs by span id — the
    // kinds are compared as sets.
    let item40 = store.read_item(&ItemRef::parse("masoudghanbarii/spiral#40").unwrap());
    let mut kinds40: Vec<&str> = item40.spans.iter().map(|span| span.kind.as_str()).collect();
    kinds40.sort_unstable();
    assert_eq!(kinds40, ["event_seen", "queued", "skipped"]);
    let skip = item40
        .spans
        .iter()
        .find(|span| span.kind.as_str() == "skipped")
        .unwrap();
    assert_eq!(
        skip.attrs.get("reason"),
        Some(&serde_json::json!("bad_signature"))
    );
    let item41 = store.read_item(&ItemRef::parse("masoudghanbarii/spiral#41").unwrap());
    let mut kinds41: Vec<&str> = item41.spans.iter().map(|span| span.kind.as_str()).collect();
    kinds41.sort_unstable();
    assert_eq!(kinds41, ["event_seen", "queued"]);

    // The fleet file: the connection lifecycle. One `stream_recovered`
    // carrying the 3.0-second gap (the issue's acceptance), the breaks
    // by their safe classes.
    let fleet = store.fleet_spans();
    let kinds: Vec<&str> = fleet.iter().map(|span| span.kind.as_str()).collect();
    assert_eq!(
        kinds,
        vec![
            "stream_open",
            "stream_error",
            "stream_recovered",
            "stream_error"
        ]
    );
    assert_eq!(
        fleet[1].attrs.get("error"),
        Some(&serde_json::json!("curl_exit_7"))
    );
    assert_eq!(
        fleet[3].attrs.get("error"),
        Some(&serde_json::json!("curl_exit_28"))
    );
    assert_eq!(fleet[2].attrs.get("gap_s"), Some(&serde_json::json!(3.0)));

    // The backoffs: 1, 2 across the first outage, 1 after the reopen,
    // and 2 for the outage of the final disconnect the script ends on —
    // the loop sleeps once more before it notices the stop.
    assert_eq!(*sleeps.borrow(), vec![1, 2, 1, 2]);

    // The redaction acceptance: neither the secret nor the relay URL
    // reached any span — every trace file the store holds, read as
    // text, carries neither.
    for entry in walk(&home.join("traces")) {
        let text = std::fs::read_to_string(&entry).unwrap();
        assert!(
            !text.contains(HOOK_SECRET),
            "the secret leaked into {}",
            entry.display()
        );
        assert!(
            !text.contains(RELAY_URL),
            "the relay URL leaked into {}",
            entry.display()
        );
        assert!(
            !text.contains("local.toml"),
            "a config path leaked into {}",
            entry.display()
        );
    }

    // The spans are valid schema-wise: every ts is RFC 3339, id hex.
    for span in fleet.iter().chain(item40.spans.iter()) {
        assert!(span.validate().is_ok(), "{:?}", span.kind);
    }

    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

/// The factory of the temp checkout, loaded once for the loop tests.
fn factory_of(root: &Path) -> spiral_core::factory::Factory {
    let (factory, _, _) = spiral_store::factory_files::load_factory(root).unwrap();
    factory
}

/// Every file of a directory tree, sorted.
fn walk(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                files.extend(walk(&path));
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

#[test]
fn the_loop_recovered_gap_counts_the_whole_outage() {
    // Two back-to-back failed opens extend the outage; the recovered
    // span counts from the break, not the last failed open.
    let home = temp_dir("gap-home");
    std::fs::create_dir_all(&home).unwrap();
    let root = temp_dir("gap-root");
    std::fs::create_dir_all(&root).unwrap();
    write_factory(&root, "on");
    let store = TraceStore::open(&home).unwrap();

    let opener = FakeEventSourceFactory::new([
        Some(FakeEventSource::new_broken(
            Vec::<String>::new(),
            "curl_exit_7",
        )),
        // The reopen: an empty stream that immediately closes again.
        Some(FakeEventSource::new_broken(
            Vec::<String>::new(),
            "curl_exit_28",
        )),
    ]);
    let stop_opener = opener.clone();
    let epoch_queue = Rc::new(RefCell::new(VecDeque::from(vec![5.0, 8.0, 30.0, 31.0])));
    let mut now_fn = {
        let queue = Rc::clone(&epoch_queue);
        move || queue.borrow_mut().pop_front().expect("out of epochs")
    };
    let mut sleep_fn = |_: u64| {};
    let mut stop_fn = move || stop_opener.is_exhausted();
    let mut hooks = LoopHooks {
        now: &mut now_fn,
        sleep: &mut sleep_fn,
        stop: &mut stop_fn,
    };
    let _ = stream_loop(
        &opener,
        HOOK_SECRET,
        &store,
        &factory_of(&root),
        "gap-version",
        &mut hooks,
        None,
    );

    let fleet = store.fleet_spans();
    let kinds: Vec<&str> = fleet.iter().map(|span| span.kind.as_str()).collect();
    assert_eq!(
        kinds,
        vec![
            "stream_open",
            "stream_error",
            "stream_recovered",
            "stream_error"
        ]
    );
    // Break at 8.0, reopen at 30.0: 22 seconds.
    assert_eq!(fleet[2].attrs.get("gap_s"), Some(&serde_json::json!(22.0)));
    assert_eq!(
        fleet[3].attrs.get("error"),
        Some(&serde_json::json!("curl_exit_28"))
    );

    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

// ---------------------------------------------------------------------------
// The runner wiring (issue #41): queued jobs take ids at enqueue, and
// the queued-ack comment lands warn-only
// ---------------------------------------------------------------------------

#[test]
fn a_queued_job_takes_its_run_id_and_posts_the_ack() {
    let home = temp_dir("wired-home");
    std::fs::create_dir_all(&home).unwrap();
    write_local(&home, Some((RELAY_URL, HOOK_SECRET)));
    let root = temp_dir("wired-root");
    std::fs::create_dir_all(&root).unwrap();
    write_factory(&root, "on");
    let store = TraceStore::open(&home).unwrap();

    // One source: one signed event, then the stream breaks.
    let source = FakeEventSource::new_broken(
        [envelope_line("del-wired", 41, D41), String::new()],
        "curl_exit_7",
    );
    let opener = FakeEventSourceFactory::new([Some(source)]);
    let stop_opener = opener.clone();

    // The wiring: the shared queue, the factory's chain, the marker,
    // and the recording fake as the comment edge.
    let fake = spiral_exec::github::FakeGitHub::new();
    let wiring = RunnerWiring {
        queue: spiral_exec::runner::JobQueue::new(),
        chain: vec!["test/model".to_string()],
        marker: "<!-- probe-runner -->".to_string(),
        github: Some(&fake),
    };

    // The clock: the open, the event's judgement, the break.
    let epoch_queue = Rc::new(RefCell::new(VecDeque::from(vec![1.0, 10.0, 20.0])));
    let mut now_fn = {
        let queue = Rc::clone(&epoch_queue);
        move || {
            queue
                .borrow_mut()
                .pop_front()
                .expect("the script ran out of epochs")
        }
    };
    let mut sleep_fn = |_: u64| {};
    let mut stop_fn = move || stop_opener.is_exhausted();
    let mut hooks = LoopHooks {
        now: &mut now_fn,
        sleep: &mut sleep_fn,
        stop: &mut stop_fn,
    };
    let state = stream_loop(
        &opener,
        HOOK_SECRET,
        &store,
        &factory_of(&root),
        "wire-version",
        &mut hooks,
        Some(&wiring),
    );

    // The intake's own ledger queued the job as before...
    assert_eq!(state.queue.len(), 1);
    assert_eq!(state.queue[0].item.issue, 41);
    // ...and the wiring's queue holds it with its run id, assigned the
    // moment it was pushed (the daemon's id fix).
    assert_eq!(wiring.queue.len(), 1);
    let (popped, run) = wiring.queue.try_pop().expect("the queued job pops");
    assert_eq!(popped.item.issue, 41);

    // The ack comment: the queued phase through the wiring's GitHub,
    // the chain's first model as the model, the position, the idle
    // current, the marker last.
    let comments = fake.comments();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].repo, "masoudghanbarii/spiral");
    assert_eq!(comments[0].issue, 41);
    assert!(comments[0].body.starts_with(&format!(
        "⏭ **Issue agent · run {run} · queued** · `test/model`"
    )));
    assert!(comments[0].body.contains(
        "Queued `issues/opened` · position 1 in queue · current: idle · \
         your run starts when the current one exits."
    ));
    assert!(comments[0].body.ends_with("<!-- probe-runner -->"));

    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_unwired_loop_queues_without_comments() {
    // No wiring: the intake judges and queues exactly as issue #40
    // left it — no run id, no ack comment, no GitHub traffic.
    let home = temp_dir("unwired-home");
    std::fs::create_dir_all(&home).unwrap();
    write_local(&home, Some((RELAY_URL, HOOK_SECRET)));
    let root = temp_dir("unwired-root");
    std::fs::create_dir_all(&root).unwrap();
    write_factory(&root, "on");
    let store = TraceStore::open(&home).unwrap();

    let source = FakeEventSource::new_broken(
        [envelope_line("del-unwired", 41, D41), String::new()],
        "curl_exit_7",
    );
    let opener = FakeEventSourceFactory::new([Some(source)]);
    let stop_opener = opener.clone();
    let fake = spiral_exec::github::FakeGitHub::new();

    let epoch_queue = Rc::new(RefCell::new(VecDeque::from(vec![1.0, 10.0, 20.0])));
    let mut now_fn = {
        let queue = Rc::clone(&epoch_queue);
        move || {
            queue
                .borrow_mut()
                .pop_front()
                .expect("the script ran out of epochs")
        }
    };
    let mut sleep_fn = |_: u64| {};
    let mut stop_fn = move || stop_opener.is_exhausted();
    let mut hooks = LoopHooks {
        now: &mut now_fn,
        sleep: &mut sleep_fn,
        stop: &mut stop_fn,
    };
    let state = stream_loop(
        &opener,
        HOOK_SECRET,
        &store,
        &factory_of(&root),
        "unwire-version",
        &mut hooks,
        None,
    );

    assert_eq!(state.queue.len(), 1);
    assert!(fake.comments().is_empty());

    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
