//! `spiral intake` - the gates and the loop, in-process (issue #40).
//! The tests drive [`run_with`] and [`stream_loop`] with the scripted
//! fakes of `spiral-exec::stream`: no test spawns a process, and none
//! reaches the network (ADR-0001 D2). The signatures ride the two
//! offline-computed vectors (Python's `hmac`/`hashlib` over the exact
//! canonical body bytes), so the loop verifies against real HMACs.

use spiral_cli::intake::{
    base_branch_tick, cross_definition_warnings, definition_id, run_claims, run_with, stream_loop,
    LoopFrame, LoopHooks, RunnerWiring,
};
use spiral_core::intake_registry::ClaimOutcome;
use spiral_core::span::ItemRef;
use spiral_exec::stream::{FakeEventSource, FakeEventSourceFactory};
use spiral_store::intake_claims::IntakeClaimStore;
use spiral_store::trace::TraceStore;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path; cleaned up by each test's own remove_dir_all.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-intake-cli-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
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
{budgets}

[models]
chain = ["test/model"]

[release]
quiet_minutes = 5

[watch]
minutes = 10
{loop_guard}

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

/// The factory body with every placeholder filled (`""` fills): the
/// single splicing point, so a factory writer never ships a literal
/// `{budgets}` into TOML.
fn factory_text(intake_mode: &str) -> String {
    FACTORY_TOML
        .replace("{intake_mode}", intake_mode)
        .replace("{budgets}", "")
        .replace("{loop_guard}", "")
}

fn write_factory(root: &Path, intake_mode: &str) {
    write_factory_with(root, intake_mode, "", "");
}

/// The factory writer with the loop-guard overrides (issue #139):
/// `budgets` is spliced after the `[budgets]` keys, `loop_guard` before
/// `[improve]` at the top level (both `""` when the test needs none).
fn write_factory_with(root: &Path, intake_mode: &str, budgets: &str, loop_guard: &str) {
    let factory_dir = root.join("factory");
    std::fs::create_dir_all(&factory_dir).unwrap();
    std::fs::write(
        factory_dir.join("factory.toml"),
        FACTORY_TOML
            .replace("{intake_mode}", intake_mode)
            .replace("{budgets}", budgets)
            .replace("{loop_guard}", loop_guard),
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
/// body's canonical bytes* - the probe secret's HMAC-SHA256.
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

/// The agent's own comment on #40 (issue #139): unmarked - the marker
/// gate would never stop it - but bearing a numeric account id, the
/// stable identity the loop guard judges. Byte order as signed.
const AGENT_COMMENT_BODY: &str = "{\"action\":\"created\",\"comment\":{\"body\":\"status note (unmarked)\"},\"issue\":{\"number\":40},\"repository\":{\"full_name\":\"masoudghanbarii/spiral\"},\"sender\":{\"id\":4242,\"login\":\"spiral-agent\",\"type\":\"User\"}}";
/// The agent comment's signature, computed offline (as above).
const D_AGENT_COMMENT: &str = "c6416d700c6a05a5bb51808629588ba7a1058fecad39c445b3d0a1e560bc6041";

/// A one-word ping comment on #41 (issue #169): the health-check shape
/// the fast path resolves. Byte order as signed, the probe secret.
const PING_COMMENT_BODY: &str = "{\"action\":\"created\",\"comment\":{\"body\":\"ping\"},\"issue\":{\"number\":41},\"repository\":{\"full_name\":\"masoudghanbarii/spiral\"},\"sender\":{\"login\":\"masoudghanbarii\"}}";
/// `sha256(redaction-probe-secret-key-42, PING_COMMENT_BODY)`, offline.
const D_PING_COMMENT: &str = "1aee65cf7007ac4b5f583d4167566a8af1e021a875081de8cc164cf678b40757";

/// One smee line carrying a signed `issue_comment` body (`envelope_line`
/// names `issues`; the comment events name themselves).
fn comment_envelope_line(delivery: &str, body_text: &str, signature: &str) -> String {
    format!(
        "data: {{\"headers\":{{\"x-github-event\":\"issue_comment\",\
         \"x-github-delivery\":\"{delivery}\",\
         \"x-hub-signature-256\":\"sha256={signature}\"}},\"body\":{body_text}}}"
    )
}

/// Three `status` bodies carrying the same commit hash in three
/// spellings (issue #139): a short form nothing explains (`f00d0000`),
/// a short prefix of the store's known commit, and the known commit's
/// full form.
const STATUS_UNKNOWN_BODY: &str = "{\"action\":\"success\",\"repository\":{\"full_name\":\"masoudghanbarii/spiral\"},\"sender\":{\"login\":\"masoudghanbarii\"},\"sha\":\"f00d0000\"}";
const STATUS_SHORT_BODY: &str = "{\"action\":\"success\",\"repository\":{\"full_name\":\"masoudghanbarii/spiral\"},\"sender\":{\"login\":\"masoudghanbarii\"},\"sha\":\"e5c9ee7\"}";
const STATUS_FULL_BODY: &str = "{\"action\":\"success\",\"repository\":{\"full_name\":\"masoudghanbarii/spiral\"},\"sender\":{\"login\":\"masoudghanbarii\"},\"sha\":\"e5c9ee7a0bea4cb4827a44d7bf2e2f0f9644c9d1\"}";
/// Their signatures, computed offline (as above).
const D_STATUS_UNKNOWN: &str = "0c0ef83989313eadf5b86e1bc72d43ad3ced0018a3dea5dbf8d9957a990f51db";
const D_STATUS_SHORT: &str = "3f1d9540806a8fdfa4a8aef7a038a0c5c59b119010147205f5903fda04106bfe";
const D_STATUS_FULL: &str = "bdd0442470d93d092d03fd3420d1fe85eafe946c79e4ffee317072796074f438";

/// The runaway's comments (issue #139): three distinct bodies on one
/// item - the re-trigger shape, each body its own delivery, signed so
/// each claims its own intake key on the way through.
fn runaway_body(what: &str) -> String {
    format!(
        "{{\"action\":\"created\",\"comment\":{{\"body\":\"{what}\"}},\
         \"issue\":{{\"number\":40}},\
         \"repository\":{{\"full_name\":\"masoudghanbarii/spiral\"}},\
         \"sender\":{{\"login\":\"masoudghanbarii\"}}}}"
    )
}
/// `sha256(redaction-probe-secret-key-42, runaway_body(...))`, computed
/// offline (as above).
const D_RUNAWAY_1: &str = "35fe1ff60484ccbb9903b3d1e2977a08ecb70857b7a252cde5e96512fcf23036";
const D_RUNAWAY_2: &str = "bb09cf9c3655ac7b067c7a3b3583ab83966b89498f93e7537d09b11486149e25";
const D_RUNAWAY_3: &str = "41170de81ee96bfc7626f3f76cad4441805d2c4bc67cbf07ee20bf1580a427b4";

/// One smee-style line of the runaway's comment (issue #139): the
/// signed body its digest names.
fn runaway_envelope(delivery: &str, what: &str, signature: &str) -> String {
    format!(
        "data: {{\"headers\":{{\"x-github-event\":\"issue_comment\",\
         \"x-github-delivery\":\"{delivery}\",\
         \"x-hub-signature-256\":\"sha256={signature}\"}},\"body\":{}}}",
        runaway_body(what)
    )
}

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
fn a_relay_that_refuses_us_is_parked() {
    let home = temp_dir("parked-home");
    let root = temp_dir("parked-root");
    for dir in [&home, &root] {
        let _ = std::fs::create_dir_all(dir);
    }
    write_factory(&root, "on");
    let Ok(store) = TraceStore::open(&home) else {
        return assert!(home.is_file(), "the trace store did not open");
    };
    let refused = || FakeEventSource::new_broken(Vec::<String>::new(), "http_403");
    let opener = FakeEventSourceFactory::new([refused(), refused(), refused(), refused()]);
    let stop_opener = opener.clone();
    let mut now_fn = || 10.0;
    let mut sleeps = Vec::new();
    let mut sleep_fn = |seconds: u64| sleeps.push(seconds);
    let mut stop_fn = move || stop_opener.is_exhausted();
    let mut hooks = LoopHooks {
        now: &mut now_fn,
        sleep: &mut sleep_fn,
        stop: &mut stop_fn,
        factory_changed: None,
    };
    let factory = factory_of(&root);
    let claims = claims_of(&home);
    let admissions = admissions_of(&home);
    let owners = spiral_core::owners::TargetOwners::default();
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: "loop-version",
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, None);
    // Two refusals climb the ladder; the next two park, five seconds at
    // a time. The script's end is no refusal and ends the parking.
    let mut expected = vec![0, 1];
    expected.extend([5; 120]);
    expected.push(8);
    assert_eq!(sleeps, expected);
    // Up to the refusal: the scripted end's own failed open comes after.
    let mut spans = store.fleet_spans();
    spans.retain(|span| span.attrs.get("error") != Some(&serde_json::json!("open_failed")));
    let parked = spiral_core::intake::stream_supervisor_state(&spans);
    assert_eq!(
        parked.as_ref().and_then(|state| state["state"].as_str()),
        Some("parked")
    );
    let _ = std::fs::remove_dir_all(home);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_definition_change_ends_a_parked_wait() {
    let home = temp_dir("parked-reload-home");
    let root = temp_dir("parked-reload-root");
    for dir in [&home, &root] {
        let _ = std::fs::create_dir_all(dir);
    }
    write_factory(&root, "on");
    let Ok(store) = TraceStore::open(&home) else {
        return assert!(home.is_file(), "the trace store did not open");
    };
    let refused = || FakeEventSource::new_broken(Vec::<String>::new(), "http_404");
    let opener = FakeEventSourceFactory::new([refused(), refused(), refused(), refused()]);
    let mut now_fn = || 10.0;
    let sleeps = RefCell::new(Vec::new());
    let mut sleep_fn = |seconds: u64| sleeps.borrow_mut().push(seconds);
    let mut stop_fn = || false;
    // The change lands during the parked wait's first slice.
    let mut changed = || sleeps.borrow().contains(&5);
    let mut hooks = LoopHooks {
        now: &mut now_fn,
        sleep: &mut sleep_fn,
        stop: &mut stop_fn,
        factory_changed: Some(&mut changed),
    };
    let factory = factory_of(&root);
    let claims = claims_of(&home);
    let admissions = admissions_of(&home);
    let owners = spiral_core::owners::TargetOwners::default();
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: "loop-version",
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, None);
    assert_eq!(*sleeps.borrow(), [0, 1, 5]);
    let _ = std::fs::remove_dir_all(home);
    let _ = std::fs::remove_dir_all(root);
}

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
    // stream, 11.0 judges the first event, 60.0 the first break, 61.0
    // the failed open, 63.0
    // the reopen (the gap is 3.0), 64.0 and 65.0 the next two events,
    // 70.0 the last break.
    let epochs: Vec<f64> = vec![10.0, 11.0, 60.0, 61.0, 63.0, 64.0, 65.0, 70.0, 71.0];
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
        factory_changed: None,
    };
    let factory = factory_of(&root);
    let claims = claims_of(&home);
    let owners = spiral_core::owners::TargetOwners::default();
    let admissions = admissions_of(&home);
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: "loop-version",
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    let state = stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, None);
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
    // share the event's ts, so the store orders pairs by span id - the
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
            "stream_error",
            "stream_recovered",
            "stream_error",
            "stream_error"
        ]
    );
    assert_eq!(
        fleet[1].attrs.get("error"),
        Some(&serde_json::json!("curl_exit_7"))
    );
    assert_eq!(
        fleet[4].attrs.get("error"),
        Some(&serde_json::json!("curl_exit_28"))
    );
    // The break classes, classified (issue #123): the structured
    // class/status/message name the failure - the dashboard renders
    // the classification, and no relay URL or body rides anywhere.
    assert_eq!(
        fleet[1].attrs.get("class"),
        Some(&serde_json::json!("connection_refused"))
    );
    assert_eq!(fleet[1].attrs.get("status"), Some(&serde_json::json!(0)));
    let message = fleet[1]
        .attrs
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    assert!(message.contains("connection refused"), "message={message}");
    assert_eq!(
        fleet[4].attrs.get("class"),
        Some(&serde_json::json!("timeout"))
    );
    let line = serde_json::to_string(&fleet[4]).unwrap();
    assert!(
        !line.contains('<'),
        "no raw error text may reach a span: {line}"
    );
    assert_eq!(fleet[3].attrs.get("gap_s"), Some(&serde_json::json!(3.0)));

    // The waits: the 50-second session ran long enough to be stable, so
    // its loss reconnects at once; the failed open waits 1, the short
    // second session 2, and the script's exhaustion 4.
    assert_eq!(*sleeps.borrow(), vec![0, 1, 2, 4]);

    // The redaction acceptance: neither the secret nor the relay URL
    // reached any span - every trace file the store holds, read as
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

// ---------------------------------------------------------- the loop guard
//                                                           (issue #139)

#[test]
fn the_agents_own_unmarked_comment_cannot_loop_the_intake() {
    let home = temp_dir("guard-self-home");
    std::fs::create_dir_all(&home).unwrap();
    write_local(&home, Some((RELAY_URL, HOOK_SECRET)));
    let root = temp_dir("guard-self-root");
    std::fs::create_dir_all(&root).unwrap();
    // The guard's identity is the agent's numeric account id: even the
    // marker-free comment - the one the marker gate lets through -
    // rejects on who the sender is (issue #139).
    write_factory_with(&root, "on", "", "[loop_guard]\nagent_account_id = 4242\n");
    let store = TraceStore::open(&home).unwrap();

    // One human run, then the agent's own unmarked comment on the same
    // item - twice, as a loop would: the comment the run posts and the
    // comment that run's comment would trigger.
    let source = FakeEventSource::new_broken(
        [
            envelope_line("del-ok1", 40, D40),
            String::new(),
            format!(
                "data: {{\"headers\":{{\"x-github-event\":\"issue_comment\",\
                 \"x-github-delivery\":\"del-agent1\",\
                 \"x-hub-signature-256\":\"sha256={D_AGENT_COMMENT}\"}},\"body\":{AGENT_COMMENT_BODY}}}"
            ),
            String::new(),
            format!(
                "data: {{\"headers\":{{\"x-github-event\":\"issue_comment\",\
                 \"x-github-delivery\":\"del-agent2\",\
                 \"x-hub-signature-256\":\"sha256={D_AGENT_COMMENT}\"}},\"body\":{AGENT_COMMENT_BODY}}}"
            ),
            String::new(),
        ],
        "curl_exit_139",
    );
    let opener = FakeEventSourceFactory::new([Some(source)]);
    let stop_opener = opener.clone();

    let epochs: Vec<f64> = vec![10.0, 11.0, 12.0, 13.0, 20.0, 60.0, 70.0];
    let epoch_queue = Rc::new(RefCell::new(VecDeque::from(epochs)));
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
        factory_changed: None,
    };
    let factory = factory_of(&root);
    let claims = claims_of(&home);
    let owners = spiral_core::owners::TargetOwners::default();
    let admissions = admissions_of(&home);
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: "loop-version",
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    let state = stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, None);

    // The loop is broken: exactly the human event queued - the agent's
    // own comments enqueued nothing, however many they come.
    let deliveries: Vec<String> = state.queue.iter().map(|job| job.delivery.clone()).collect();
    assert_eq!(deliveries, vec!["del-ok1"]);

    // The comments were judged (seen) and rejected as the agent's own
    // identity - their own span kind, no ordinary `skipped` verdict.
    assert!(state.deliveries.contains_key("del-agent1"));
    assert!(state.deliveries.contains_key("del-agent2"));
    let item40 = store.read_item(&ItemRef::parse("masoudghanbarii/spiral#40").unwrap());
    let mut kinds40: Vec<&str> = item40.spans.iter().map(|span| span.kind.as_str()).collect();
    kinds40.sort_unstable();
    assert_eq!(
        kinds40,
        [
            "event_seen",
            "event_seen",
            "event_seen",
            "loop_guard_rejection",
            "loop_guard_rejection",
            "queued"
        ]
    );
    let rejections: Vec<&spiral_core::span::Span> = item40
        .spans
        .iter()
        .filter(|span| span.kind == "loop_guard_rejection")
        .collect();
    assert_eq!(rejections.len(), 2);
    for rejection in &rejections {
        assert_eq!(
            rejection.attrs.get("reason"),
            Some(&serde_json::json!("agent_self_identity"))
        );
        assert_eq!(
            rejection.attrs.get("author_id"),
            Some(&serde_json::json!(4242)),
            "the numeric account id is the verdict's identity"
        );
        // The comment is marker-free: the identity gate alone stopped it.
        let line = serde_json::to_string(rejection).unwrap();
        assert!(
            !line.contains("issue-agent:autonomous-run"),
            "no marker rode the comment: {line}"
        );
    }
    // The payload's display login never named the verdict.
    for rejection in &rejections {
        assert!(rejection.attrs.get("author_login").is_none());
    }

    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_runaway_item_stops_at_the_run_count_ceiling() {
    let home = temp_dir("guard-count-home");
    std::fs::create_dir_all(&home).unwrap();
    write_local(&home, Some((RELAY_URL, HOOK_SECRET)));
    let root = temp_dir("guard-count-root");
    std::fs::create_dir_all(&root).unwrap();
    // The cooldown is off (a runaway re-triggers without pause): the
    // count is the only bound in this test - two enqueues per item
    // inside the window, the third rejects (issue #139).
    write_factory_with(
        &root,
        "on",
        "cooldown_seconds = 0\n",
        "[loop_guard]\nmax_runs_per_item = 2\n",
    );
    let store = TraceStore::open(&home).unwrap();

    // Three consecutive comment events for one item - each a distinct
    // comment, so each claims its own key: the self-re-trigger shape
    // the ceiling exists for (issue #139).
    let source = FakeEventSource::new_broken(
        [
            runaway_envelope("del-c1", "please retry 1", D_RUNAWAY_1),
            String::new(),
            runaway_envelope("del-c2", "please retry 2", D_RUNAWAY_2),
            String::new(),
            runaway_envelope("del-c3", "please retry 3", D_RUNAWAY_3),
            String::new(),
        ],
        "curl_exit_139",
    );
    let opener = FakeEventSourceFactory::new([Some(source)]);
    let stop_opener = opener.clone();

    let epochs: Vec<f64> = vec![10.0, 11.0, 12.0, 13.0, 20.0, 60.0, 70.0];
    let epoch_queue = Rc::new(RefCell::new(VecDeque::from(epochs)));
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
        factory_changed: None,
    };
    let factory = factory_of(&root);
    let claims = claims_of(&home);
    let owners = spiral_core::owners::TargetOwners::default();
    let admissions = admissions_of(&home);
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: "loop-version",
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    let state = stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, None);

    // Two enqueues stood when the third event arrived; it enqueued
    // nothing, yet it was judged (seen) - the ceiling rejects, the
    // stream goes on.
    let deliveries: Vec<String> = state.queue.iter().map(|job| job.delivery.clone()).collect();
    assert_eq!(deliveries, vec!["del-c1", "del-c2"]);
    assert!(state.deliveries.contains_key("del-c3"));

    let item40 = store.read_item(&ItemRef::parse("masoudghanbarii/spiral#40").unwrap());
    let mut kinds40: Vec<&str> = item40.spans.iter().map(|span| span.kind.as_str()).collect();
    kinds40.sort_unstable();
    assert_eq!(
        kinds40,
        [
            "event_seen",
            "event_seen",
            "event_seen",
            "loop_guard_rejection",
            "queued",
            "queued"
        ]
    );
    let rejection = item40
        .spans
        .iter()
        .find(|span| span.kind == "loop_guard_rejection")
        .expect("the ceiling's verdict is its own span");
    assert_eq!(
        rejection.attrs.get("reason"),
        Some(&serde_json::json!("runs_per_item"))
    );
    assert_eq!(
        rejection.attrs.get("runs_in_window"),
        Some(&serde_json::json!(2)),
        "the count the verdict judged"
    );
    assert_eq!(rejection.attrs.get("ceiling"), Some(&serde_json::json!(2)));
    assert_eq!(
        rejection.attrs.get("count_window_seconds"),
        Some(&serde_json::json!(3600))
    );

    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_sha_no_known_commit_explains_is_named_not_dropped() {
    let home = temp_dir("guard-sha-home");
    std::fs::create_dir_all(&home).unwrap();
    write_local(&home, Some((RELAY_URL, HOOK_SECRET)));
    let root = temp_dir("guard-sha-root");
    std::fs::create_dir_all(&root).unwrap();
    write_factory(&root, "on");
    let store = TraceStore::open(&home).unwrap();

    // The trace store's known commit (issue #139): what a previous
    // run's evidence recorded, the exact-match currency the payload's
    // hash normalises against.
    let mut attrs = serde_json::Map::new();
    attrs.insert(
        "sha".into(),
        serde_json::json!("e5c9ee7a0bea4cb4827a44d7bf2e2f0f9644c9d1"),
    );
    store
        .append(&spiral_core::span::Span::new(
            spiral_core::span::span_id("github", "seed-commit"),
            "2026-12-01T00:00:00Z".into(),
            None,
            None,
            spiral_core::span::Stage::Intake,
            "note",
            "github",
            "factory0000",
            attrs,
        ))
        .unwrap();

    // Three status events: a short hash nothing explains (`unmatched_webhook`),
    // then the known commit's short prefix and its full form - both
    // normalise, no verdict.
    let source = FakeEventSource::new_broken(
        [
            format!(
                "data: {{\"headers\":{{\"x-github-event\":\"status\",\
                 \"x-github-delivery\":\"del-u1\",\
                 \"x-hub-signature-256\":\"sha256={D_STATUS_UNKNOWN}\"}},\"body\":{STATUS_UNKNOWN_BODY}}}"
            ),
            String::new(),
            format!(
                "data: {{\"headers\":{{\"x-github-event\":\"status\",\
                 \"x-github-delivery\":\"del-u2\",\
                 \"x-hub-signature-256\":\"sha256={D_STATUS_SHORT}\"}},\"body\":{STATUS_SHORT_BODY}}}"
            ),
            String::new(),
            format!(
                "data: {{\"headers\":{{\"x-github-event\":\"status\",\
                 \"x-github-delivery\":\"del-u3\",\
                 \"x-hub-signature-256\":\"sha256={D_STATUS_FULL}\"}},\"body\":{STATUS_FULL_BODY}}}"
            ),
            String::new(),
        ],
        "curl_exit_139",
    );
    let opener = FakeEventSourceFactory::new([Some(source)]);
    let stop_opener = opener.clone();

    let epochs: Vec<f64> = vec![10.0, 11.0, 12.0, 13.0, 20.0, 60.0, 70.0];
    let epoch_queue = Rc::new(RefCell::new(VecDeque::from(epochs)));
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
        factory_changed: None,
    };
    let factory = factory_of(&root);
    let claims = claims_of(&home);
    let owners = spiral_core::owners::TargetOwners::default();
    let admissions = admissions_of(&home);
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: "loop-version",
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, None);

    // The mismatch is on the record: one span names the raw spelling.
    let fleet = store.fleet_spans();
    let unmatched: Vec<&spiral_core::span::Span> = fleet
        .iter()
        .filter(|span| span.kind == "unmatched_webhook")
        .collect();
    assert_eq!(unmatched.len(), 1, "no other delivery mismatched");
    assert_eq!(
        unmatched[0].attrs.get("provided"),
        Some(&serde_json::json!("f00d0000"))
    );
    assert_eq!(
        unmatched[0].attrs.get("delivery"),
        Some(&serde_json::json!("del-u1"))
    );

    // Observed, not dropped: every delivery - matched or not - was
    // still judged (its event_seen rides the fleet store; a status
    // payload names no issue, so the repo/item gate is its verdict).
    for delivery in ["del-u1", "del-u2", "del-u3"] {
        assert!(
            fleet.iter().any(|span| span.kind == "event_seen"
                && span.attrs.get("delivery") == Some(&serde_json::json!(delivery))),
            "{delivery} was judged, never silently dropped"
        );
        assert!(
            fleet.iter().any(|span| span.kind == "skipped"
                && span.attrs.get("delivery") == Some(&serde_json::json!(delivery))),
            "{delivery} still flowed through the gates"
        );
    }

    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

/// The factory of the temp checkout, loaded once for the loop tests.
fn factory_of(root: &Path) -> spiral_core::factory::Factory {
    let (factory, _, _) = spiral_store::factory_files::load_factory(root).unwrap();
    factory
}

/// The claim registry of the local home, open for the loop tests (the
/// factory.toml quality budget counts panicking calls, so the shared
/// helper panics once instead of once per call site).
fn admissions_of(home: &Path) -> spiral_store::intake_admissions::IntakeAdmissionStore {
    match spiral_store::intake_admissions::IntakeAdmissionStore::open(home) {
        Ok(admissions) => admissions,
        Err(e) => panic!("the admission ledger opens not: {e}"),
    }
}

fn claims_of(home: &Path) -> spiral_store::intake_claims::IntakeClaimStore {
    match spiral_store::intake_claims::IntakeClaimStore::open(home) {
        Ok(claims) => claims,
        Err(e) => panic!("the intake claim registry opens not: {e}"),
    }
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
    let epoch_queue = Rc::new(RefCell::new(VecDeque::from(vec![
        5.0, 8.0, 30.0, 31.0, 40.0,
    ])));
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
        factory_changed: None,
    };
    let factory = factory_of(&root);
    let claims = claims_of(&home);
    let owners = spiral_core::owners::TargetOwners::default();
    let admissions = admissions_of(&home);
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: "gap-version",
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    let _ = stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, None);
    let fleet = store.fleet_spans();
    let kinds: Vec<&str> = fleet.iter().map(|span| span.kind.as_str()).collect();
    assert_eq!(
        kinds,
        vec![
            "stream_open",
            "stream_error",
            "stream_recovered",
            "stream_error",
            // The script's exhaustion is one more failed open.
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
        provenance: spiral_store::provenance::ProvenanceIndex::new(),
        github: Some(&fake),
        runner: None,
        selection: spiral_core::runner_resolve::RunnerSelection::default(),
        workspace_runners: Default::default(),
        runner_default: String::new(),
        selector: std::cell::RefCell::new(spiral_core::runner_resolve::RunnerSelector::new(
            Box::new(|_: &str| None),
        )),
    };

    // The clock: the open, the event's judgement, the break.
    let epoch_queue = Rc::new(RefCell::new(VecDeque::from(vec![1.0, 10.0, 20.0, 30.0])));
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
        factory_changed: None,
    };
    let factory = factory_of(&root);
    let claims = claims_of(&home);
    let owners = spiral_core::owners::TargetOwners::default();
    let admissions = admissions_of(&home);
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: "wire-version",
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    let state = stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, Some(&wiring));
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

/// A ping resolves on the fast path and never queues (issue #169,
/// pitfall 2): the loop answers the health check in place - one
/// `fast_path_resolved` span, one marked comment, the ledger's
/// `acknowledged` disposition - while both queues stay empty and the
/// fold answers `answered` with the intent. No run id, no build job.
#[test]
fn a_ping_resolves_on_the_fast_path_without_queuing() {
    let home = temp_dir("fast-path-home");
    std::fs::create_dir_all(&home).unwrap();
    write_local(&home, Some((RELAY_URL, HOOK_SECRET)));
    let root = temp_dir("fast-path-root");
    std::fs::create_dir_all(&root).unwrap();
    write_factory(&root, "on");
    let store = TraceStore::open(&home).unwrap();

    // One source: one signed ping comment, then the stream breaks.
    let source = FakeEventSource::new_broken(
        [
            comment_envelope_line("del-ping", PING_COMMENT_BODY, D_PING_COMMENT),
            String::new(),
        ],
        "curl_exit_7",
    );
    let opener = FakeEventSourceFactory::new([Some(source)]);
    let stop_opener = opener.clone();

    let fake = spiral_exec::github::FakeGitHub::new();
    let wiring = RunnerWiring {
        queue: spiral_exec::runner::JobQueue::new(),
        chain: vec!["test/model".to_string()],
        marker: "<!-- probe-runner -->".to_string(),
        provenance: spiral_store::provenance::ProvenanceIndex::new(),
        github: Some(&fake),
        runner: None,
        selection: spiral_core::runner_resolve::RunnerSelection::default(),
        workspace_runners: Default::default(),
        runner_default: String::new(),
        selector: std::cell::RefCell::new(spiral_core::runner_resolve::RunnerSelector::new(
            Box::new(|_: &str| None),
        )),
    };

    let epoch_queue = Rc::new(RefCell::new(VecDeque::from(vec![1.0, 10.0, 20.0, 30.0])));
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
        factory_changed: None,
    };
    let factory = factory_of(&root);
    let claims = claims_of(&home);
    let owners = spiral_core::owners::TargetOwners::default();
    let admissions = admissions_of(&home);
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: "wire-version",
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    let state = stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, Some(&wiring));

    // The queue gets nothing: the ping never became a build job.
    assert_eq!(state.queue.len(), 0);
    assert_eq!(wiring.queue.len(), 0);

    // The trail: the event seen, then the fast-path resolution - the
    // `queued` span never lands.
    let item: ItemRef = "masoudghanbarii/spiral#41".parse().unwrap();
    let kinds: Vec<String> = store
        .read_item(&item)
        .spans
        .iter()
        .map(|span| span.kind.clone())
        .collect();
    assert!(kinds.contains(&"fast_path_resolved".to_string()));
    assert!(!kinds.contains(&"queued".to_string()));
    let span = store
        .read_item(&item)
        .spans
        .into_iter()
        .find(|span| span.kind == "fast_path_resolved")
        .expect("the fast-path span appends");
    assert_eq!(
        span.attrs.get("intent").and_then(serde_json::Value::as_str),
        Some("health_check")
    );
    let response = span
        .attrs
        .get("response")
        .and_then(serde_json::Value::as_str)
        .expect("the resolution's response rides the span");
    assert!(response.contains("pong"));

    // The fold: the item answers `answered`, carrying the intent - the
    // same shape `/api/workitems` reads (issue #169).
    let view = spiral_core::state::fold(&store.read_item(&item).spans);
    assert_eq!(view.state, Some(spiral_core::state::ItemState::Answered));
    assert_eq!(
        view.intent,
        Some(spiral_core::intent::TaskIntent::HealthCheck)
    );
    assert!(view.recovery_instructions.is_none());

    // The comment: the fast-path ack, the marker last - a comment the
    // loop guard can never read as user speech.
    let comments = fake.comments();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].repo, "masoudghanbarii/spiral");
    assert_eq!(comments[0].issue, 41);
    assert!(comments[0].body.contains("resolved (no run scheduled)"));
    assert!(comments[0].body.contains("`health_check`"));
    assert!(comments[0].body.contains("pong"));
    assert!(comments[0].body.ends_with("<!-- probe-runner -->"));

    // The ledger: the event is consumed with an acknowledged disposition
    // (the note keys the same identity the lead admission carried).
    let records = admissions_of(&home).records().expect("the ledger reads");
    let lead = records
        .iter()
        .find(|record| record.item.as_deref() == Some("masoudghanbarii/spiral#41"))
        .expect("the ping was admitted");
    let noted = records
        .iter()
        .find(|record| {
            record.event_key == lead.event_key
                && record.disposition == Some(spiral_core::admission::Disposition::Acknowledged)
        })
        .expect("the disposition is noted");
    assert!(noted.run.is_none(), "the fast path never took a run id");

    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_unwired_loop_queues_without_comments() {
    // No wiring: the intake judges and queues exactly as issue #40
    // left it - no run id, no ack comment, no GitHub traffic.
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

    let epoch_queue = Rc::new(RefCell::new(VecDeque::from(vec![1.0, 10.0, 20.0, 30.0])));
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
        factory_changed: None,
    };
    let factory = factory_of(&root);
    let claims = claims_of(&home);
    let owners = spiral_core::owners::TargetOwners::default();
    let admissions = admissions_of(&home);
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: "unwire-version",
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    let state = stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, None);
    assert_eq!(state.queue.len(), 1);
    assert!(fake.comments().is_empty());

    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

// ---------------------------------------------------------------------------
// The contention guard (issue #224): a rerun or reply event arriving
// while its item's run is queued or in flight, resolved by `[contention]`
// `policy` - reject, defer (the default) or replace
// ---------------------------------------------------------------------------

/// The shared shape of the contention tests: two signed comment events
/// for the same item (the rerun-or-reply shape - each comment claims
/// its own intake key, where a second `issues.opened` would hit the
/// registry's held claim and never reach the judge), driven through the
/// loop with the wiring's queue live. The caller names every binding
/// (`$policy` spliced into the factory text; `""` keeps the shipped
/// defaults - no `[contention]` section).
macro_rules! contention_loop {
    ($policy:literal, $home:ident, $root:ident, $store:ident, $wiring:ident, $fake:ident, $state:ident, $factory:ident) => {
        let $home = temp_dir("contention-home");
        std::fs::create_dir_all(&$home).unwrap();
        write_local(&$home, Some((RELAY_URL, HOOK_SECRET)));
        let $root = temp_dir("contention-root");
        std::fs::create_dir_all(&$root).unwrap();
        // The cooldown is off (a rerun re-triggers without pause) and
        // the policy spliced where factory text has room - `""` for the
        // default, the test's `[contention]` section otherwise.
        write_factory_with(&$root, "on", "cooldown_seconds = 0\n", $policy);
        let $store = TraceStore::open(&$home).unwrap();
        let $fake = spiral_exec::github::FakeGitHub::new();
        let $wiring = RunnerWiring {
            queue: spiral_exec::runner::JobQueue::new(),
            chain: vec!["test/model".to_string()],
            marker: "<!-- probe-runner -->".to_string(),
            provenance: spiral_store::provenance::ProvenanceIndex::new(),
            github: Some(&$fake),
            selection: spiral_core::runner_resolve::RunnerSelection::default(),
            workspace_runners: Default::default(),
            runner_default: String::new(),
            selector: std::cell::RefCell::new(spiral_core::runner_resolve::RunnerSelector::new(
                Box::new(|_: &str| None),
            )),
            runner: None,
        };
        let $factory = factory_of(&$root);
        let claims = claims_of(&$home);
        let owners = spiral_core::owners::TargetOwners::default();
        // The reruns: issue #40's two replies, distinct texts (their
        // digests ride the pre-computed vectors), distinct deliveries.
        let source = FakeEventSource::new_broken(
            [
                runaway_envelope("del-c1", "please retry 1", D_RUNAWAY_1),
                String::new(),
                runaway_envelope("del-c2", "please retry 2", D_RUNAWAY_2),
                String::new(),
            ],
            "curl_exit_7",
        );
        let opener = FakeEventSourceFactory::new([Some(source)]);
        let stop_opener = opener.clone();
        // The clock: two events judged - the loop stops when the source
        // runs dry, so the extra epochs dangle harmlessly.
        let epoch_queue = Rc::new(RefCell::new(VecDeque::from(vec![
            1.0, 10.0, 20.0, 30.0, 40.0, 50.0, 60.0, 70.0, 80.0, 90.0, 100.0, 110.0, 120.0, 130.0,
            140.0,
        ])));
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
            factory_changed: None,
        };
        let admissions = admissions_of(&$home);
        let frame = LoopFrame {
            store: &$store,
            claims: &claims,
            admissions: &admissions,
            factory: &$factory,
            version: "contention-version",
            owners: &owners,
            definition: "test-checkout",
            sync: None,
            plugins: None,
        };
        let $state = stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, Some(&$wiring));
    };
}

/// Five issues arrive one after the other with room for two waiting jobs.
/// `finish_each` plays the runner: it takes the job off the queue before the
/// next event is judged. Returns how many events queued and how many dropped.
fn five_events(label: &str, stage_capacity: Option<u64>, finish_each: bool) -> (usize, usize) {
    let home = temp_dir(&format!("{label}-home"));
    std::fs::create_dir_all(&home).unwrap();
    write_local(&home, Some((RELAY_URL, HOOK_SECRET)));
    let root = temp_dir(&format!("{label}-root"));
    std::fs::create_dir_all(&root).unwrap();
    write_factory_with(&root, "on", "max_pending = 2\n", "");
    let store = TraceStore::open(&home).unwrap();
    let fake = spiral_exec::github::FakeGitHub::new();
    let wiring = RunnerWiring {
        queue: spiral_exec::runner::JobQueue::new(),
        chain: vec!["test/model".to_string()],
        marker: "<!-- probe-runner -->".to_string(),
        provenance: spiral_store::provenance::ProvenanceIndex::new(),
        github: Some(&fake),
        selection: spiral_core::runner_resolve::RunnerSelection::default(),
        workspace_runners: Default::default(),
        runner_default: String::new(),
        selector: std::cell::RefCell::new(spiral_core::runner_resolve::RunnerSelector::new(
            Box::new(|_: &str| None),
        )),
        runner: None,
    };
    let mut factory = factory_of(&root);
    if let Some(capacity) = stage_capacity {
        factory.pipeline.stages = vec![spiral_core::stage_pipeline::StageDef {
            key: "build".into(),
            steps: Vec::new(),
            capacity: Some(capacity),
            auto_advance: false,
        }];
    }
    let mut lines = Vec::new();
    for issue in 60..65 {
        let text = body(issue);
        let signed = spiral_core::intake::sign(HOOK_SECRET, text.as_bytes());
        let digest = signed.trim_start_matches("sha256=");
        lines.push(envelope_of(&format!("del-{issue}"), digest, &text));
        lines.push(String::new());
    }
    let opener =
        FakeEventSourceFactory::new([Some(FakeEventSource::new_broken(lines, "curl_exit_7"))]);
    let stop_opener = opener.clone();
    // The loop reads the clock once per event, before the gates.
    let mut tick = 0.0;
    let runner_side = wiring.queue.clone();
    let mut now_fn = move || {
        if finish_each {
            while runner_side.try_pop().is_some() {}
        }
        tick += 1.0;
        tick
    };
    let mut sleep_fn = |_: u64| {};
    let mut stop_fn = move || stop_opener.is_exhausted();
    let mut hooks = LoopHooks {
        now: &mut now_fn,
        sleep: &mut sleep_fn,
        stop: &mut stop_fn,
        factory_changed: None,
    };
    let claims = claims_of(&home);
    let owners = spiral_core::owners::TargetOwners::default();
    let admissions = admissions_of(&home);
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: "capacity-version",
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, Some(&wiring));
    let count = |kind: &str| {
        (60..65)
            .flat_map(|issue| kinds_of(&store, issue))
            .filter(|found| found == kind)
            .count()
    };
    let counts = (count("queued"), count("queue_full_drop"));
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
    counts
}

/// Issue #4694: a job that left the runner's queue stops counting against
/// `max_pending`, so a long-lived daemon keeps accepting events.
#[test]
fn finished_jobs_do_not_fill_the_queue() {
    assert_eq!(five_events("pending-finished", None, true), (5, 0));
}

#[test]
fn jobs_that_really_wait_still_fill_the_queue() {
    assert_eq!(five_events("pending-waiting", None, false), (2, 3));
}

/// The entry stage's own capacity counts the same waiting jobs.
#[test]
fn the_entry_stage_capacity_counts_only_waiting_jobs() {
    assert_eq!(five_events("stage-finished", Some(1), true), (5, 0));
    assert_eq!(five_events("stage-waiting", Some(1), false), (1, 4));
}

/// The run id an ack comment names: the bodies start
/// `⏭ **Issue agent · run N · queued**` - the guard's assertions need
/// the contender's id, and the counter is global (each test's ids ride
/// whatever earlier tests took).
fn ack_run(body: &str) -> u64 {
    let start = body.find("run ").expect("the ack names its run") + "run ".len();
    let rest = &body[start..];
    let end = rest.find(' ').expect("the run id ends in spaces");
    rest[..end].parse().expect("the run id is numeric")
}

#[test]
fn a_rerun_while_its_run_waits_defers_by_default_and_names_the_contender() {
    contention_loop!("", home, root, store, wiring, fake, state, factory);
    // The default policy queues the rerun exactly as pre-#224 did -
    // both events in the queue, both acks posted - its contention now
    // visible as its own span.
    assert_eq!(state.queue.len(), 2);
    assert_eq!(wiring.queue.len(), 2);
    let comments = fake.comments();
    assert_eq!(comments.len(), 2);
    assert!(comments[1].body.contains("position 2 in queue"));
    let contender = ack_run(&comments[0].body);
    assert_eq!(
        factory.contention.policy,
        spiral_core::factory::ContentionPolicy::Defer,
        "no `[contention]` section is `defer`"
    );

    // The verdict span: policy and resolution named apart, the
    // contender's run id with the state it was seen in, nothing
    // retired.
    let item = store.read_item(&ItemRef::parse("masoudghanbarii/spiral#40").unwrap());
    let mut kinds: Vec<&str> = item.spans.iter().map(|span| span.kind.as_str()).collect();
    kinds.sort_unstable();
    assert_eq!(
        kinds,
        ["contention", "event_seen", "event_seen", "queued", "queued"]
    );
    let contention = item
        .spans
        .iter()
        .find(|span| span.kind == "contention")
        .expect("the rerun's contention is its own span");
    assert_eq!(
        contention.attrs.get("policy"),
        Some(&serde_json::json!("defer"))
    );
    assert_eq!(
        contention.attrs.get("resolution"),
        Some(&serde_json::json!("deferred"))
    );
    assert_eq!(
        contention.attrs.get("existing_run"),
        Some(&serde_json::json!(contender)),
        "the waiting run's id names the contender"
    );
    assert_eq!(
        contention.attrs.get("existing_state"),
        Some(&serde_json::json!("queued"))
    );
    assert!(
        contention.attrs.get("retired_run").is_none(),
        "nothing was retired under defer"
    );

    // The fold keeps the count and the newest resolution on the item.
    let view = spiral_core::state::fold(&item.spans);
    assert_eq!(view.contentions, 1);
    assert_eq!(view.last_contention.as_deref(), Some("deferred"));

    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_reject_policy_refuses_the_rerun_but_names_the_contender() {
    contention_loop!(
        "[contention]\npolicy = \"reject\"\n",
        home,
        root,
        store,
        wiring,
        fake,
        state,
        factory
    );
    // The active run carries on alone: the rerun never queued - the
    // ledger holds one job, the wiring's queue one - yet the event was
    // judged (seen) and its verdict spanned. No second ack.
    assert_eq!(state.queue.len(), 1);
    assert_eq!(state.queue[0].delivery, "del-c1");
    assert_eq!(wiring.queue.len(), 1);
    assert!(state.deliveries.contains_key("del-c2"));
    assert_eq!(fake.comments().len(), 1);
    // The contender is the sole queued job - its id goes into the span.
    let (_, contender) = wiring.queue.try_pop().expect("the sole job pops");

    let item = store.read_item(&ItemRef::parse("masoudghanbarii/spiral#40").unwrap());
    let mut kinds: Vec<&str> = item.spans.iter().map(|span| span.kind.as_str()).collect();
    kinds.sort_unstable();
    assert_eq!(
        kinds,
        ["contention", "event_seen", "event_seen", "queued"],
        "the refusal queues nothing: one queued span, its verdict"
    );
    let contention = item
        .spans
        .iter()
        .find(|span| span.kind == "contention")
        .expect("the refusal's verdict is its own span");
    assert_eq!(
        contention.attrs.get("policy"),
        Some(&serde_json::json!("reject"))
    );
    assert_eq!(
        contention.attrs.get("resolution"),
        Some(&serde_json::json!("rejected"))
    );
    assert_eq!(
        contention.attrs.get("existing_run"),
        Some(&serde_json::json!(contender))
    );
    assert_eq!(
        contention.attrs.get("existing_state"),
        Some(&serde_json::json!("queued"))
    );

    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_replace_policy_retires_the_waiting_run_and_takes_the_head() {
    contention_loop!(
        "[contention]\npolicy = \"replace\"\n",
        home,
        root,
        store,
        wiring,
        fake,
        state,
        factory
    );
    // One job only in the live queue: the first event's wait died with
    // the rerun's arrival, and the rerun took the queue's head (its ack
    // says position 1 - the elevated push). The intake's own ledger
    // keeps both events' records - append-only like the trail, whose
    // two queued spans also stay.
    assert_eq!(state.queue.len(), 2);
    assert_eq!(wiring.queue.len(), 1);
    let (popped, run) = wiring.queue.try_pop().expect("the replacement pops");
    assert_eq!(popped.delivery, "del-c2", "the newest event is the run");
    let comments = fake.comments();
    assert_eq!(comments.len(), 2);
    assert!(comments[1].body.contains("position 1 in queue"));
    // The contender's id rides its own ack; the replacement's id is
    // fresh (a retired wait's id never re-issues).
    let contender = ack_run(&comments[0].body);
    assert_ne!(run, contender, "the retired wait's id never re-issues");

    let item = store.read_item(&ItemRef::parse("masoudghanbarii/spiral#40").unwrap());
    let mut kinds: Vec<&str> = item.spans.iter().map(|span| span.kind.as_str()).collect();
    kinds.sort_unstable();
    assert_eq!(
        kinds,
        ["contention", "event_seen", "event_seen", "queued", "queued"]
    );
    let contention = item
        .spans
        .iter()
        .find(|span| span.kind == "contention")
        .expect("the replacement's verdict is its own span");
    assert_eq!(
        contention.attrs.get("policy"),
        Some(&serde_json::json!("replace"))
    );
    assert_eq!(
        contention.attrs.get("resolution"),
        Some(&serde_json::json!("replaced"))
    );
    assert_eq!(
        contention.attrs.get("existing_run"),
        Some(&serde_json::json!(contender))
    );
    assert_eq!(
        contention.attrs.get("existing_state"),
        Some(&serde_json::json!("queued"))
    );
    assert_eq!(
        contention.attrs.get("retired_run"),
        Some(&serde_json::json!(contender)),
        "the retired wait is named: its queue-ack's promise died"
    );

    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

// ---------------------------------------------------------------------------
// The base-branch watch (issue #224): a checkout's branch moving while
// the daemon stays up lands as a `base_branch_changed` span
// ---------------------------------------------------------------------------

/// One git invocation inside `dir`, hard-failing on a non-zero exit -
/// the fixtures build their own checkouts (`git init`, a branch
/// switch); nothing else a test reaches out with.
fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A real git checkout on branch `branch`, one empty commit in - the
/// branch watch's fixture.
fn git_checkout(label: &str, branch: &str) -> PathBuf {
    let dir = temp_dir(label);
    std::fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "-b", branch]);
    git(&dir, &["config", "user.email", "agent@example.com"]);
    git(&dir, &["config", "user.name", "spiral-test"]);
    git(&dir, &["commit", "--allow-empty", "-m", "fixture"]);
    dir
}

#[test]
fn a_branch_move_while_the_daemon_stays_up_is_spanned() {
    let checkout = git_checkout("branch-watch-home", "trunk");
    let home = spiral_core::runner::runner_home_config(&format!(
        "[repos]\n\"octo/spiral\" = \"{}\"\n",
        checkout.display()
    ))
    .expect("the runner home parses");
    let store = TraceStore::open(temp_dir("branch-watch-store")).unwrap();
    let queue = spiral_exec::runner::JobQueue::new();
    // Run 5 in flight on the watched checkout: the change routes to its
    // item with the run's number on it.
    queue.set_current(Some(spiral_exec::runner::Current {
        run: 5,
        repo: "octo/spiral".to_string(),
        issue: 7,
        started_epoch: 0.0,
        agent: None,
    }));
    let mut known = std::collections::HashMap::new();

    // The first sight of the repo is the baseline: remembered, spanned
    // not.
    assert_eq!(
        base_branch_tick(&queue, &store, &home, "watch-version", &mut known),
        0
    );
    let item = ItemRef::parse("octo/spiral#7").unwrap();
    assert!(store.read_item(&item).spans.is_empty());

    // The branch moved under the daemon: one span, old and new named,
    // the in-flight run's number on it.
    git(&checkout, &["checkout", "-b", "feature-next"]);
    assert_eq!(
        base_branch_tick(&queue, &store, &home, "watch-version", &mut known),
        1
    );
    let trail = store.read_item(&item);
    assert_eq!(trail.spans.len(), 1);
    let change = &trail.spans[0];
    assert_eq!(change.kind, "base_branch_changed");
    assert_eq!(change.run, Some(5));
    assert_eq!(
        change.attrs.get("repo"),
        Some(&serde_json::json!("octo/spiral"))
    );
    assert_eq!(change.attrs.get("old"), Some(&serde_json::json!("trunk")));
    assert_eq!(
        change.attrs.get("new"),
        Some(&serde_json::json!("feature-next"))
    );

    // Unchanged ticks are silence.
    assert_eq!(
        base_branch_tick(&queue, &store, &home, "watch-version", &mut known),
        0
    );
    assert_eq!(store.read_item(&item).spans.len(), 1);

    // The fold keeps the branch current on the item view.
    let view = spiral_core::state::fold(&trail.spans);
    assert_eq!(view.base_branch.as_deref(), Some("feature-next"));
    assert_eq!(view.branch_changes, 1);

    std::fs::remove_dir_all(checkout).unwrap();
}

#[test]
fn the_branch_watch_anchors_a_waiting_run_too() {
    let checkout = git_checkout("branch-watch-wait", "main-wait");
    let home = spiral_core::runner::runner_home_config(&format!(
        "[repos]\n\"octo/spiral\" = \"{}\"\n",
        checkout.display()
    ))
    .expect("the runner home parses");
    let store = TraceStore::open(temp_dir("branch-watch-wait-store")).unwrap();
    let queue = spiral_exec::runner::JobQueue::new();
    // Nothing in flight: a waiting run's item anchors its repo's watch.
    queue.push(spiral_core::intake::IntakeJob {
        item: ItemRef::parse("octo/spiral#9").unwrap(),
        event: "issue_comment".into(),
        action: "created".into(),
        delivery: "del-wait".into(),
        queued_epoch: 1.0,
        payload: None,
        owner: None,
        runner: None,
        model: None,
        force_start: false,
        stage: String::new(),
        step: String::new(),
    });
    let mut known = std::collections::HashMap::new();

    // Baseline first, then the move: the span routes to the waiting
    // item, no run id on it (nothing is in flight).
    assert_eq!(
        base_branch_tick(&queue, &store, &home, "watch-version", &mut known),
        0
    );
    git(&checkout, &["checkout", "-b", "feature-later"]);
    assert_eq!(
        base_branch_tick(&queue, &store, &home, "watch-version", &mut known),
        1
    );
    let item = ItemRef::parse("octo/spiral#9").unwrap();
    let trail = store.read_item(&item);
    assert_eq!(trail.spans.len(), 1);
    assert_eq!(trail.spans[0].kind, "base_branch_changed");
    assert_eq!(trail.spans[0].run, None);
    assert_eq!(
        trail.spans[0].attrs.get("old"),
        Some(&serde_json::json!("main-wait"))
    );
    assert_eq!(
        trail.spans[0].attrs.get("new"),
        Some(&serde_json::json!("feature-later"))
    );

    std::fs::remove_dir_all(checkout).unwrap();
}

// ---------------------------------------------------------------------------
// Task-to-run provenance (issue #113): the creation stamp at the intake
// ---------------------------------------------------------------------------

/// `HMAC-SHA256(redaction-probe-secret-key-42, canonical bytes of
/// `marked_body(50)`)`, computed offline with Python's `hmac`/`hashlib`.
const D50: &str = "b079c8039b427b9ed50b9cbae320ee533fed69efa4173e9a2daf6dfc40587de9";
/// The same over `plain_body(51)`.
const D51: &str = "0c49fc614f4b8b466223aab60a972a65f2281ec48a172710e233feb525104384";

/// The webhook body of a follow-up issue the automation opened: the
/// marker in the body is the automation's self-identification (snapshot
/// §5's convention, the same marker the reporter comments carry).
/// Signed bodies are the exact bytes: `\\n` is the JSON escape.
fn marked_body(issue: u64, run: u64, marker: &str) -> String {
    format!(
        "{{\"action\":\"opened\",\"sender\":{{\"login\":\"masoudghanbarii\"}},\
         \"repository\":{{\"full_name\":\"masoudghanbarii/spiral\"}},\
         \"issue\":{{\"number\":{issue},\"body\":\"spawned by run {run}\\n{marker}\"}}}}"
    )
}

/// The webhook body of a follow-up with no marker: a task nothing
/// names as its own (issue #113: no self-identification, no stamp).
fn plain_body(issue: u64) -> String {
    format!(
        "{{\"action\":\"opened\",\"sender\":{{\"login\":\"masoudghanbarii\"}},\
         \"repository\":{{\"full_name\":\"masoudghanbarii/spiral\"}},\
         \"issue\":{{\"number\":{issue},\"body\":\"another follow-up\"}}}}"
    )
}

fn envelope_of(delivery: &str, signature: &str, body: &str) -> String {
    format!(
        "data: {{\"headers\":{{\"x-github-event\":\"issues\",\
         \"x-github-delivery\":\"{delivery}\",\
         \"x-hub-signature-256\":\"sha256={signature}\"}},\"body\":{body}}}"
    )
}

fn item_of(issue: u64) -> ItemRef {
    ItemRef::parse(&format!("masoudghanbarii/spiral#{issue}")).unwrap()
}

#[test]
fn a_self_identified_followup_is_stamped_with_the_inflight_run() {
    let home = temp_dir("provenance-home");
    std::fs::create_dir_all(&home).unwrap();
    write_local(&home, Some((RELAY_URL, HOOK_SECRET)));
    let root = temp_dir("provenance-root");
    std::fs::create_dir_all(&root).unwrap();
    write_factory(&root, "on");
    let store = TraceStore::open(&home).unwrap();

    // Two `issues.opened` follow-ups, both from the trusted author: one
    // carrying the automation's marker, one not. A run is in flight,
    // unpinned - the automation's name can only come from its marker.
    let source = FakeEventSource::new_broken(
        [
            envelope_of(
                "del-stamp-1",
                D50,
                &marked_body(50, 452, "<!-- probe-runner -->"),
            ),
            String::new(),
            envelope_of("del-stamp-2", D51, &plain_body(51)),
            String::new(),
        ],
        "curl_exit_7",
    );
    let opener = FakeEventSourceFactory::new([Some(source)]);
    let stop_opener = opener.clone();
    let fake = spiral_exec::github::FakeGitHub::new();

    let wiring = RunnerWiring {
        queue: spiral_exec::runner::JobQueue::new(),
        chain: vec!["test/model".to_string()],
        marker: "<!-- probe-runner -->".to_string(),
        provenance: spiral_store::provenance::ProvenanceIndex::new(),
        github: Some(&fake),
        runner: None,
        selection: spiral_core::runner_resolve::RunnerSelection::default(),
        workspace_runners: Default::default(),
        runner_default: String::new(),
        selector: std::cell::RefCell::new(spiral_core::runner_resolve::RunnerSelector::new(
            Box::new(|_: &str| None),
        )),
    };
    // The in-flight slot the runner thread keeps: run 452, unpinned.
    wiring.queue.set_current(Some(spiral_exec::runner::Current {
        run: 452,
        repo: "masoudghanbarii/spiral".to_string(),
        issue: 41,
        started_epoch: 1.0,
        agent: None,
    }));

    // A clock that never runs out of epochs.
    let clock = Rc::new(RefCell::new(1.0f64));
    let mut now_fn = {
        let clock = Rc::clone(&clock);
        move || {
            let mut now = clock.borrow_mut();
            let current = *now;
            *now += 11.0;
            current
        }
    };
    let mut sleep_fn = |_: u64| {};
    let mut stop_fn = move || stop_opener.is_exhausted();
    let mut hooks = LoopHooks {
        now: &mut now_fn,
        sleep: &mut sleep_fn,
        stop: &mut stop_fn,
        factory_changed: None,
    };
    let factory = factory_of(&root);
    let claims = claims_of(&home);
    let owners = spiral_core::owners::TargetOwners::default();
    let admissions = admissions_of(&home);
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: "provenance-version",
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    let state = stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, Some(&wiring));
    // Both follow-ups queued (the marker gate guards the automation's
    // own comments, not its issues).
    assert_eq!(state.queue.len(), 2);

    // The marker-bearing task: its first spans - the very first bytes
    // written about it - carry the creating run, stamped before any
    // other processing of the task.
    let labelled = store.read_item(&item_of(50));
    assert_eq!(labelled.parse_errors, 0);
    for span in &labelled.spans {
        if span.kind == "event_seen" || span.kind == "queued" {
            assert_eq!(
                span.created_by_run,
                Some(452),
                "{kind} carries the creating run",
                kind = span.kind
            );
            assert_eq!(
                span.created_by_automation.as_deref(),
                Some("probe-runner"),
                "an unpinned run names the automation its marker carries"
            );
        }
    }
    assert!(labelled.spans.len() >= 2);

    // The plain follow-up a human could have filed: stamped with
    // nothing - correlation alone invents no provenance (issue #113).
    let plain = store.read_item(&item_of(51));
    for span in &plain.spans {
        assert_eq!(span.created_by_run, None, "{} is unstamped", span.kind);
        assert_eq!(span.created_by_automation, None);
    }

    // The index saw both stamps land: the labelled task answers without
    // the store, the plain one answers nothing, and the reverse mapping
    // names exactly the one task the run created here.
    let found = wiring
        .provenance
        .lookup(&store, &item_of(50))
        .expect("labelled");
    assert_eq!(found.created_by_run, Some(452));
    assert_eq!(found.created_by_automation.as_deref(), Some("probe-runner"));
    assert!(wiring.provenance.lookup(&store, &item_of(51)).is_none());
    assert_eq!(wiring.provenance.tasks_of(452).len(), 1);

    // The run's own item (41, in flight here) has no file at all - the
    // stamp names the run that CREATES a task, it never stamps the
    // in-flight work itself.
    assert!(store.read_item(&item_of(41)).spans.is_empty());

    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

// ---------------------------------------------------------------------------
// The owner gate (issue #126)
// ---------------------------------------------------------------------------

/// One more clock epoch helper: the stream-loop tests script the clock
/// one call per event or stream edge.
#[test]
fn the_owner_gate_queues_the_resolved_and_skips_the_unresolved() {
    let home = temp_dir("owner-home");
    std::fs::create_dir_all(&home).unwrap();
    write_local(&home, Some((RELAY_URL, HOOK_SECRET)));
    let root = temp_dir("owner-root");
    std::fs::create_dir_all(&root).unwrap();
    write_factory(&root, "on");
    // The target names an owner: the intake resolves it at start.
    std::fs::write(
        root.join("factory/factory.toml"),
        factory_text("on").replace("cd = false", "cd = false\nowner = \"who@example.com\""),
    )
    .unwrap();
    let factory = spiral_store::factory_files::load_factory(&root).unwrap().0;

    // A directory that carries the owner: the resolution answers.
    let directory =
        spiral_core::owners::AccountDirectory::build(vec![spiral_core::owners::Account::human(
            1,
            "who@example.com",
            "Masoud Ghanbari",
        )])
        .unwrap();
    let owners = directory.resolve_targets(&factory);

    let source = FakeEventSource::new_broken(
        [envelope_line("del-ok1", 40, D40), String::new()],
        "curl_exit_7",
    );
    let opener = FakeEventSourceFactory::new([Some(source)]);
    let stop_opener = opener.clone();
    let epochs: Vec<f64> = vec![10.0, 11.0, 60.0, 61.0];
    let epoch_queue = Rc::new(RefCell::new(VecDeque::from(epochs)));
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
        factory_changed: None,
    };
    let store = TraceStore::open(&home).unwrap();
    let claims = claims_of(&home);
    let admissions = admissions_of(&home);
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: "owner-version",
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    let state = stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, None);

    // The resolved job queues, and the resolved email - never the
    // opaque id - is what it carries.
    assert_eq!(state.queue.len(), 1);
    assert_eq!(state.queue[0].owner.as_deref(), Some("who@example.com"));
    drop(state);
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_owner_gate_skips_the_unresolved_and_leaves_no_queue_entry() {
    // The same fixture, but the directory is empty: the owner does not
    // resolve, and the gate rejects this target's event with the named
    // reason while the rest of the intake is untouched.
    let home = temp_dir("owner-fail-home");
    std::fs::create_dir_all(&home).unwrap();
    write_local(&home, Some((RELAY_URL, HOOK_SECRET)));
    let root = temp_dir("owner-fail-root");
    std::fs::create_dir_all(root.join("factory")).unwrap();
    std::fs::write(
        root.join("factory/factory.toml"),
        factory_text("on").replace("cd = false", "cd = false\nowner = \"who@example.com\""),
    )
    .unwrap();
    let invariants = INVARIANTS_TOML;
    std::fs::write(root.join("factory/invariants.toml"), invariants).unwrap();
    let factory = spiral_store::factory_files::load_factory(&root).unwrap().0;
    // An empty directory: known-but-absent.
    let directory = spiral_core::owners::AccountDirectory::default();
    let owners = directory.resolve_targets(&factory);
    assert_eq!(owners.failures.len(), 1, "the fixture is a failing one");

    let source = FakeEventSource::new_broken(
        [envelope_line("del-ok1", 40, D40), String::new()],
        "curl_exit_7",
    );
    let opener = FakeEventSourceFactory::new([Some(source)]);
    let stop_opener = opener.clone();
    let epochs: Vec<f64> = vec![10.0, 11.0, 60.0, 61.0];
    let epoch_queue = Rc::new(RefCell::new(VecDeque::from(epochs)));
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
        factory_changed: None,
    };
    let store = TraceStore::open(&home).unwrap();
    let claims = claims_of(&home);
    let admissions = admissions_of(&home);
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: "owner-fail-version",
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    let state = stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, None);

    // No queue entry; one skipped span with the configured email on
    // `owner` and the named reason on `owner_reason`.
    assert!(state.queue.is_empty(), "the job never queued");
    drop(state);
    let spans = store.read_item(&item_of(40)).spans;
    let skipped: Vec<&spiral_core::span::Span> =
        spans.iter().filter(|s| s.kind == "skipped").collect();
    assert_eq!(skipped.len(), 1, "one skip: {spans:?}");
    let attrs = &skipped[0].attrs;
    assert_eq!(
        attrs
            .get("reason")
            .and_then(spiral_core::serde_json::Value::as_str),
        Some("owner_unresolved"),
        "the gate's reason"
    );
    assert_eq!(
        attrs
            .get("owner")
            .and_then(spiral_core::serde_json::Value::as_str),
        Some("who@example.com"),
        "the configured email, never a placeholder"
    );
    assert_eq!(
        attrs
            .get("owner_reason")
            .and_then(spiral_core::serde_json::Value::as_str),
        Some("unknown_email"),
        "the directory's verdict"
    );
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

// The cross-definition intake registry (issue #127): the claim before the
// queue, the routing gate, the claims inspection and the load-time overlap
// ---------------------------------------------------------------------------

/// The registry's identity of the loop tests' `issues.opened` #40 event:
/// item, event, action - the delivery id deliberately left out, so the
/// same event delivered by another relay claims the same slot.
const KEY_EVENT: &str = "masoudghanbarii/spiral#40:issues:opened";

/// The webhook body of the routed events: issue 40 opened by the trusted
/// author, the issue carrying the routing label. The exact byte order
/// matters: the digest below is over exactly this text.
fn labeled_body() -> String {
    "{\"action\":\"opened\",\"sender\":{\"login\":\"masoudghanbarii\"},\
     \"repository\":{\"full_name\":\"masoudghanbarii/spiral\"},\
     \"issue\":{\"number\":40,\"labels\":[{\"name\":\"agent-run\"}]}}"
        .to_string()
}

/// The SSE envelope line of the labeled body.
fn labeled_envelope_line(delivery: &str, signature: &str) -> String {
    format!(
        "data: {{\"headers\":{{\"x-github-event\":\"issues\",\
         \"x-github-delivery\":\"{delivery}\",\
         \"x-hub-signature-256\":\"sha256={signature}\"}},\"body\":{}}}",
        labeled_body()
    )
}

/// `sha256(redaction-probe-secret-key-42, labeled_body())`, computed
/// offline with Python's `hmac`/`hashlib`.
const D_LABELED: &str = "234293ab2cb7134837f1854c48c38b5939a578012fd39dac1b1a37ab4b45a59e";

/// A directory into existence (a fresh checkout's base), panicking the
/// test when the tree cannot build (the quality budget counts panicking
/// calls, so the helpers panic once instead of a call site each).
fn ensure(path: &Path) {
    if let Err(e) = std::fs::create_dir_all(path) {
        panic!("{} is unbuilt: {e}", path.display());
    }
}

/// One text file's write, panicking the test when it cannot.
fn put(path: &Path, text: &str) {
    if let Err(e) = std::fs::write(path, text) {
        panic!("{} writes not: {e}", path.display());
    }
}

/// The test's temp tree, gone when the test ends.
fn clean(path: &Path) {
    let _ = std::fs::remove_dir_all(path);
}

/// The trace store of a home, panicking the test when it cannot open.
fn store_of(home: &Path) -> TraceStore {
    match TraceStore::open(home) {
        Ok(store) => store,
        Err(e) => panic!("the trace store opens not: {e}"),
    }
}

/// One claim, panicking the test on a registry error.
fn claim(store: &IntakeClaimStore, key: &str, definition: &str) -> ClaimOutcome {
    match store.claim(key, definition, "1970-01-01T00:00:00+00:00") {
        Ok(outcome) => outcome,
        Err(e) => panic!("the claim of {key} fails not: {e}"),
    }
}

/// The claim records read back, key and claimant per record.
fn claim_records(store: &IntakeClaimStore) -> Vec<(String, String)> {
    match store.claims() {
        Ok(claims) => claims
            .into_iter()
            .map(|record| (record.key, record.definition))
            .collect(),
        Err(e) => panic!("the claim log reads not: {e}"),
    }
}

/// The item's span kinds, sorted (two spans of one event share the ts,
/// so kinds are compared as sets).
fn kinds_of(store: &TraceStore, issue: u64) -> Vec<String> {
    let mut kinds: Vec<String> = store
        .read_item(&item_of(issue))
        .spans
        .iter()
        .map(|span| span.kind.clone())
        .collect();
    kinds.sort();
    kinds
}

/// The one skipped span of the item carrying `reason`, failing the test
/// when the verdict is missing.
fn skip_of(store: &TraceStore, issue: u64, reason: &str) -> spiral_core::span::Span {
    store
        .read_item(&item_of(issue))
        .spans
        .into_iter()
        .find(|span| {
            span.kind == "skipped" && span.attrs.get("reason") == Some(&serde_json::json!(reason))
        })
        .unwrap_or_else(|| panic!("no {reason} skip of #{issue}"))
}

/// The factory of `root` with an `[intake_routing]` section appended
/// (issue #127): the plain pair written first, the routing over it.
fn write_routed_factory(root: &Path, intake_mode: &str, routing_toml: &str) {
    write_factory(root, intake_mode);
    put(
        &root.join("factory").join("factory.toml"),
        &format!(
            "{}\n[intake_routing]\n{routing_toml}",
            factory_text(intake_mode)
        ),
    );
}

/// The scripted loop of a single broken relay connection: the opener
/// hands out `source`, then the scripted failed open, then exhaustion -
/// the loop's one exit. The epochs are the clock.
fn loop_for_source(
    source: FakeEventSource,
    epochs: &[f64],
    home: &Path,
    root: &Path,
    version: &str,
) -> (
    TraceStore,
    spiral_store::intake_claims::IntakeClaimStore,
    spiral_core::intake::IntakeState,
) {
    // The opener scripts exactly one working stream plus one scripted
    // failed open: the loop stops at the exhausted script, so the same
    // frames are never judged twice.
    let opener = FakeEventSourceFactory::new([Some(source), None]);
    let stop_opener = opener.clone();
    let epoch_queue = Rc::new(RefCell::new(VecDeque::from(epochs.to_vec())));
    let mut now_fn = {
        let queue = Rc::clone(&epoch_queue);
        move || queue.borrow_mut().pop_front().unwrap_or(999.0)
    };
    let mut sleep_fn = |_: u64| {};
    let mut stop_fn = move || stop_opener.is_exhausted();
    let mut hooks = LoopHooks {
        now: &mut now_fn,
        sleep: &mut sleep_fn,
        stop: &mut stop_fn,
        factory_changed: None,
    };
    let store = store_of(home);
    let claims = claims_of(home);
    let factory = factory_of(root);
    let owners = spiral_core::owners::TargetOwners::default();
    let admissions = admissions_of(home);
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version,
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    let state = stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, None);
    (store, claims, state)
}

#[test]
fn an_event_held_by_another_definition_never_queues_here() {
    let home = temp_dir("claim-held-home");
    ensure(&home);
    let root = temp_dir("claim-held-root");
    ensure(&root);
    write_factory(&root, "on");

    // The registry, seeded by the other checkout's claim of the very
    // same event: the file's authority, set before this loop ever ran.
    let seeded = claims_of(&home);
    assert_eq!(
        claim(&seeded, KEY_EVENT, "another-checkout"),
        ClaimOutcome::Won
    );

    let source = FakeEventSource::new_broken(
        [
            ": relay keepalive".to_string(),
            String::new(),
            envelope_line("del-fresh", 40, D40),
            String::new(),
        ],
        "curl_exit_7",
    );
    let (store, claims, state) =
        loop_for_source(source, &[10.0, 11.0, 60.0], &home, &root, "claim-version");

    // The event arrived, passed the gates - and stayed off the queue:
    // another definition's run will make it, not this checkout's.
    assert!(state.queue.is_empty(), "a held event queues nowhere");
    let kinds = kinds_of(&store, 40);
    assert_eq!(kinds, vec!["event_seen", "skipped"], "{kinds:?}");
    let skip = skip_of(&store, 40, "claimed_elsewhere");
    assert_eq!(
        skip.attrs.get("claiming_definition"),
        Some(&serde_json::json!("another-checkout")),
        "the verdict names the true claimant"
    );

    // The registry never re-append-ed: the first record stays the
    // authority, so a re-delivery consults the same fact.
    assert_eq!(
        claim_records(&claims),
        vec![(KEY_EVENT.to_string(), "another-checkout".to_string())]
    );

    clean(&home);
    clean(&root);
}

#[test]
fn one_event_delivered_twice_queues_once() {
    // The dedupe across relays (issue #127): two deliveries carry the
    // same webhook - the same item, event, action and body, the event
    // key's whole identity - under two different delivery ids, because
    // two relays happened to see one origin event. The registry owes
    // one run per event, not per arrival.
    let home = temp_dir("dedupe-home");
    ensure(&home);
    let root = temp_dir("dedupe-root");
    ensure(&root);
    write_factory(&root, "on");

    let source = FakeEventSource::new_broken(
        [
            envelope_line("del-relay-a", 40, D40),
            String::new(),
            envelope_line("del-relay-b", 40, D40),
            String::new(),
        ],
        "curl_exit_7",
    );
    // The second judging rides past the item's cooldown window, so the
    // claim - not the budget - is what holds it.
    let (store, claims, state) = loop_for_source(
        source,
        &[10.0, 11.0, 432.0, 900.0],
        &home,
        &root,
        "dedupe-version",
    );

    let deliveries: Vec<String> = state.queue.iter().map(|job| job.delivery.clone()).collect();
    assert_eq!(deliveries, vec!["del-relay-a"], "one arrival, one job");
    let kinds = kinds_of(&store, 40);
    assert_eq!(
        kinds,
        vec!["event_seen", "event_seen", "queued", "skipped"],
        "{kinds:?}"
    );
    let skip = skip_of(&store, 40, "already_admitted");
    // Issue #249: the ledger is the pre-queue authority - the second
    // relay's copy of the same occurrence refuses at the admission
    // ledger, with the disposition the first delivery's entry holds
    // (no wiring here: admitted, run-less).
    assert_eq!(
        skip.attrs.get("disposition"),
        Some(&serde_json::json!("admitted")),
        "the refusal names the entry's disposition"
    );
    assert!(
        !skip.attrs.contains_key("admitted_run"),
        "no wiring, no run ever noted"
    );
    // One claim record, one key: the held fork appended nothing - to
    // the registry or the ledger.
    assert_eq!(
        claim_records(&claims),
        vec![(KEY_EVENT.to_string(), "test-checkout".to_string())]
    );

    clean(&home);
    clean(&root);
}

#[test]
fn the_routing_gate_skips_events_off_the_route() {
    // The single source of truth, the routing half (issue #127): the
    // definition narrowed its intake to the `agent-run` label - the
    // plain event is another definition's to judge, the labeled one
    // this checkout's, claimed and queued.
    let home = temp_dir("routing-home");
    ensure(&home);
    let root = temp_dir("routing-root");
    ensure(&root);
    write_routed_factory(&root, "on", "labels = [\"agent-run\"]\n");

    let source = FakeEventSource::new_broken(
        [
            envelope_line("del-unrouted", 40, D40),
            String::new(),
            labeled_envelope_line("del-routed", D_LABELED),
            String::new(),
        ],
        "curl_exit_7",
    );
    let (store, claims, state) = loop_for_source(
        source,
        &[10.0, 11.0, 12.0, 900.0],
        &home,
        &root,
        "routing-version",
    );

    let deliveries: Vec<String> = state.queue.iter().map(|job| job.delivery.clone()).collect();
    assert_eq!(
        deliveries,
        vec!["del-routed"],
        "only the routed event queues"
    );
    let kinds = kinds_of(&store, 40);
    assert_eq!(
        kinds,
        vec!["event_seen", "event_seen", "queued", "skipped"],
        "{kinds:?}"
    );
    assert!(skip_of(&store, 40, "not_routed")
        .attrs
        .get("reason")
        .is_some());
    // The unrouted event reached no claim record: the registry holds
    // exactly what was claimed, and the held event is never a claim.
    assert_eq!(
        claim_records(&claims),
        vec![(KEY_EVENT.to_string(), "test-checkout".to_string())]
    );

    clean(&home);
    clean(&root);
}

#[test]
fn the_claims_listing_and_lookups_exit_by_their_findings() {
    let home = temp_dir("claims-listing-home");
    ensure(&home);
    let claims = claims_of(&home);

    // An empty registry lists, exit 0. A claimed key answers 0, an
    // unclaimed one answers 1 - the script's contract - and a query
    // that is not one query is usage, 2.
    assert_eq!(run_claims(&home, &[]), 0);
    assert_eq!(
        claim(
            &claims,
            "masoudghanbarii/spiral#7:issues:opened",
            "/checkouts/one"
        ),
        ClaimOutcome::Won
    );
    assert_eq!(run_claims(&home, &[]), 0);
    assert_eq!(
        run_claims(
            &home,
            &["masoudghanbarii/spiral#7:issues:opened".to_string()]
        ),
        0
    );
    assert_eq!(
        run_claims(
            &home,
            &["masoudghanbarii/spiral#8:issues:opened".to_string()]
        ),
        1
    );
    assert_eq!(run_claims(&home, &["a".into(), "b".into()]), 2);

    clean(&home);
}

/// The `spiral intake claims` binary's answer, run at a temp home.
fn claims_binary_output(home: &Path, args: &[&str]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_spiral"));
    command.arg("intake").arg("claims");
    for arg in args {
        command.arg(arg);
    }
    match command.env("SPIRAL_HOME", home).output() {
        Ok(output) => output,
        Err(e) => panic!("the spiral binary runs not: {e}"),
    }
}

#[test]
fn the_claims_binary_answers_one_question_per_line() {
    let home = temp_dir("claims-bin-home");
    ensure(&home);
    let claims = claims_of(&home);
    assert_eq!(
        claim(&claims, KEY_EVENT, "/checkouts/bin"),
        ClaimOutcome::Won
    );

    // The listing: one line per claim with its claimant, then the count.
    let listing = claims_binary_output(&home, &[]);
    assert_eq!(listing.status.code().unwrap_or(-1), 0);
    let text = String::from_utf8_lossy(&listing.stdout);
    assert!(
        text.contains(&format!("{KEY_EVENT} claimed by /checkouts/bin")),
        "{text}"
    );
    assert!(text.contains("1 intake claim(s)"), "{text}");

    // An unclaimed key: the question answered, exit 1 for the script.
    let unclaimed = claims_binary_output(&home, &["masoudghanbarii/spiral#9:issues:opened"]);
    assert_eq!(unclaimed.status.code().unwrap_or(-1), 1);
    let text = String::from_utf8_lossy(&unclaimed.stdout);
    assert!(text.contains("unclaimed"), "{text}");

    clean(&home);
}

#[test]
fn the_load_warns_of_the_sibling_definitions_one_repo_is_mine_too() {
    let home = temp_dir("xdr-home");
    ensure(&home);
    let root = temp_dir("xdr-root");
    ensure(&root);
    write_factory(&root, "on");
    let sibling = temp_dir("xdr-sibling");
    ensure(&sibling);
    write_factory(&sibling, "on");
    // A directory with no factory at all: checked and passed by - no
    // definition there, so no warning either.
    let empty = temp_dir("xdr-empty");
    ensure(&empty);
    put(
        &home.join("local.toml"),
        &format!(
            "[repos]\n\"masoudghanbarii/spiral\" = \"{}\"\n\"masoudghanbarii/other\" = \"{}\"\n",
            sibling.display(),
            empty.display(),
        ),
    );

    // Two wildcard definitions of one watched repo: the load-time
    // warning of issue #127, naming both checkouts and the repo.
    let factory = factory_of(&root);
    let warnings = cross_definition_warnings(&home, &root, &factory);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains(&definition_id(&root)), "{warnings:?}");
    assert!(
        warnings[0].contains(&sibling.display().to_string()),
        "{warnings:?}"
    );
    assert!(
        warnings[0].contains("masoudghanbarii/spiral"),
        "{warnings:?}"
    );

    clean(&home);
    clean(&root);
    clean(&sibling);
    clean(&empty);
}

#[test]
fn disjoint_routings_of_one_repo_warn_of_nothing() {
    let home = temp_dir("xdr-disjoint-home");
    ensure(&home);
    let root = temp_dir("xdr-disjoint-root");
    ensure(&root);
    write_routed_factory(&root, "on", "labels = [\"documentation\"]\n");
    let sibling = temp_dir("xdr-disjoint-sibling");
    ensure(&sibling);
    write_routed_factory(&sibling, "on", "labels = [\"bug\"]\n");
    put(
        &home.join("local.toml"),
        &format!(
            "[repos]\n\"masoudghanbarii/spiral\" = \"{}\"\n",
            sibling.display()
        ),
    );

    // Two label narrowings of disjoint labels: two responsibilities, no
    // overlap - the warning stays out of every load.
    let factory = factory_of(&root);
    assert!(
        cross_definition_warnings(&home, &root, &factory).is_empty(),
        "two disjoint labels are two responsibilities"
    );

    clean(&home);
    clean(&root);
    clean(&sibling);
}

#[test]
fn a_sibling_whose_factory_does_not_parse_warns_of_itself() {
    let home = temp_dir("xdr-broken-home");
    ensure(&home);
    let root = temp_dir("xdr-broken-root");
    ensure(&root);
    write_factory(&root, "on");
    let sibling = temp_dir("xdr-broken-sibling");
    ensure(&sibling);
    ensure(&sibling.join("factory"));
    put(
        &sibling.join("factory").join("factory.toml"),
        "schema = 3\n",
    );
    put(
        &home.join("local.toml"),
        &format!(
            "[repos]\n\"masoudghanbarii/spiral\" = \"{}\"\n",
            sibling.display()
        ),
    );

    // The drift that would pass silently is named: the sibling's own
    // unparseability is its warning, and the load answer is still one
    // warning short of none - never silent.
    let factory = factory_of(&root);
    let warnings = cross_definition_warnings(&home, &root, &factory);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("sibling definition"), "{warnings:?}");
    assert!(
        warnings[0].contains(&sibling.display().to_string()),
        "{warnings:?}"
    );

    clean(&home);
    clean(&root);
    clean(&sibling);
}

#[test]
fn the_daemon_prints_the_overlap_before_the_relay_gate() {
    // The run's order (issue #127): the load-time validation prints
    // before the relay configuration is ever consulted, so a definition
    // that overlaps its siblings is named on every start - here the run
    // then stops at the empty relay gate, exit 2, having printed it.
    let home = temp_dir("xdr-bin-home");
    ensure(&home);
    let root = temp_dir("xdr-bin-root");
    ensure(&root);
    write_factory(&root, "on");
    let sibling = temp_dir("xdr-bin-sibling");
    ensure(&sibling);
    write_factory(&sibling, "on");
    put(
        &home.join("local.toml"),
        &format!(
            "[repos]\n\"masoudghanbarii/spiral\" = \"{}\"\n",
            sibling.display()
        ),
    );

    let output = match Command::new(env!("CARGO_BIN_EXE_spiral"))
        .arg("intake")
        .current_dir(&root)
        .env("SPIRAL_HOME", &home)
        .output()
    {
        Ok(output) => output,
        Err(e) => panic!("the spiral binary runs not: {e}"),
    };
    assert_eq!(output.status.code().unwrap_or(-1), 2);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("intake overlap:"), "{stderr}");
    assert!(stderr.contains(&sibling.display().to_string()), "{stderr}");

    clean(&home);
    clean(&root);
    clean(&sibling);
}

// --------------------------------------------------- fleet access (#208)

/// The wiring of one factory's fleet half (issue #208): the test repo's
/// target explicitly selecting a restricted `sec` fleet, the target's
/// owner the principal, the fleet's members as spelled.
fn fleet_wiring<'a>(
    queue: &spiral_exec::runner::JobQueue,
    fake: &'a spiral_exec::github::FakeGitHub,
    members: &[&str],
) -> RunnerWiring<'a> {
    let mut selection = spiral_core::runner_resolve::RunnerSelection::default();
    selection
        .targets
        .insert("masoudghanbarii/spiral".to_string(), "sec".to_string());
    selection.owners.insert(
        "masoudghanbarii/spiral".to_string(),
        "owner@example.com".to_string(),
    );
    selection.fleets.insert(
        "sec".to_string(),
        spiral_core::factory::RunnerFleet {
            name: "sec".to_string(),
            members: members.iter().map(|m| m.to_string()).collect(),
            max_concurrent: None,
            subscription: false,
        },
    );
    let fleets = selection.fleets.clone();
    RunnerWiring {
        queue: queue.clone(),
        chain: vec!["test/model".to_string()],
        marker: "<!-- probe-runner -->".to_string(),
        provenance: spiral_store::provenance::ProvenanceIndex::new(),
        github: Some(fake),
        selection,
        workspace_runners: Default::default(),
        runner_default: String::new(),
        selector: std::cell::RefCell::new(spiral_core::runner_resolve::RunnerSelector::new(
            Box::new(move |name: &str| fleets.get(name).cloned()),
        )),
        runner: None,
    }
}

#[test]
fn an_event_for_a_fleet_its_owner_is_no_member_of_never_queues() {
    let home = temp_dir("fleet-deny-home");
    ensure(&home);
    write_local(&home, Some((RELAY_URL, HOOK_SECRET)));
    let root = temp_dir("fleet-deny-root");
    ensure(&root);
    write_factory(&root, "on");
    let store = store_of(&home);

    let source = FakeEventSource::new_broken(
        [envelope_line("del-fleet-1", 41, D41), String::new()],
        "curl_exit_7",
    );
    let opener = FakeEventSourceFactory::new([Some(source), None]);
    let stop_opener = opener.clone();
    let fake = spiral_exec::github::FakeGitHub::new();
    let wiring_queue = spiral_exec::runner::JobQueue::new();
    let wiring = fleet_wiring(&wiring_queue, &fake, &["other@example.com"]);

    let epoch_queue = Rc::new(RefCell::new(VecDeque::from(vec![
        1.0, 10.0, 20.0, 30.0, 40.0,
    ])));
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
        factory_changed: None,
    };
    let factory = factory_of(&root);
    let claims = claims_of(&home);
    let owners = spiral_core::owners::TargetOwners::default();
    let admissions = admissions_of(&home);
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: "fleet-version",
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    let state = stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, Some(&wiring));

    // The event never queues: one skipped span carries the fleet it
    // named and the stable access reason - seen recorded, no ack
    // comment, no label, no rerun onto another fleet.
    assert_eq!(state.queue.len(), 0);
    let spans = store.read_item(&item_of(41)).spans;
    let skipped = spans
        .iter()
        .find(|span| span.kind == "skipped")
        .expect("the event's skip span");
    assert_eq!(
        skipped.attrs.get("reason").and_then(|v| v.as_str()),
        Some("fleet_unauthorized")
    );
    assert_eq!(
        skipped.attrs.get("fleet").and_then(|v| v.as_str()),
        Some("sec")
    );
    assert_eq!(
        skipped.attrs.get("access_reason").and_then(|v| v.as_str()),
        Some("not_a_member")
    );
    assert!(fake.comments().is_empty());

    clean(&home);
    clean(&root);
}

#[test]
fn a_member_owner_queues_under_the_targets_fleet() {
    let home = temp_dir("fleet-ok-home");
    ensure(&home);
    write_local(&home, Some((RELAY_URL, HOOK_SECRET)));
    let root = temp_dir("fleet-ok-root");
    ensure(&root);
    write_factory(&root, "on");
    let store = store_of(&home);

    let source = FakeEventSource::new_broken(
        [envelope_line("del-fleet-2", 41, D41), String::new()],
        "curl_exit_7",
    );
    let opener = FakeEventSourceFactory::new([Some(source), None]);
    let stop_opener = opener.clone();
    let fake = spiral_exec::github::FakeGitHub::new();
    let wiring_queue = spiral_exec::runner::JobQueue::new();
    let wiring = fleet_wiring(&wiring_queue, &fake, &["owner@example.com"]);

    let epoch_queue = Rc::new(RefCell::new(VecDeque::from(vec![
        1.0, 10.0, 20.0, 30.0, 40.0,
    ])));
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
        factory_changed: None,
    };
    let factory = factory_of(&root);
    let claims = claims_of(&home);
    let owners = spiral_core::owners::TargetOwners::default();
    let admissions = admissions_of(&home);
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: "fleet-version",
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    let state = stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, Some(&wiring));

    // The owner is a member: the event queues, and the record names
    // the fleet with its resolution's step (the target's own pick).
    assert_eq!(state.queue.len(), 1);
    let queued = store
        .read_item(&item_of(41))
        .spans
        .into_iter()
        .find(|span| span.kind == "queued")
        .expect("the queued record");
    assert_eq!(
        queued.attrs.get("runner").and_then(|v| v.as_str()),
        Some("sec")
    );
    assert_eq!(
        queued.attrs.get("runner_via").and_then(|v| v.as_str()),
        Some("target")
    );

    clean(&home);
    clean(&root);
}

// ---------------------------------------------------------------------------
// The durable event-admission ledger (issue #249)
// ---------------------------------------------------------------------------

#[test]
fn the_durable_ledger_refuses_a_redelivery_after_the_jobs_are_gone() {
    let home = temp_dir("ledger-lifecycle-home");
    ensure(&home);
    write_local(&home, Some((RELAY_URL, HOOK_SECRET)));
    let root = temp_dir("ledger-lifecycle-root");
    ensure(&root);
    write_factory(&root, "on");

    let body = plain_body(51);

    // LOOP 1: the occurrence admits, queues, takes its run id and its
    // queued-ack comment lands - the ledger holds the whole truth.
    let source = FakeEventSource::new_broken(
        [envelope_of("del-ledger-1", D51, &body), String::new()],
        "curl_exit_7",
    );
    let opener = FakeEventSourceFactory::new([Some(source)]);
    let stop_opener = opener.clone();
    let fake = spiral_exec::github::FakeGitHub::new();
    let wiring = RunnerWiring {
        queue: spiral_exec::runner::JobQueue::new(),
        chain: vec!["test/model".to_string()],
        marker: "<!-- probe-runner -->".to_string(),
        provenance: spiral_store::provenance::ProvenanceIndex::new(),
        github: Some(&fake),
        selection: spiral_core::runner_resolve::RunnerSelection::default(),
        workspace_runners: Default::default(),
        runner_default: String::new(),
        selector: std::cell::RefCell::new(spiral_core::runner_resolve::RunnerSelector::new(
            Box::new(|_: &str| None),
        )),
        runner: None,
    };
    let clock = Rc::new(RefCell::new(1.0f64));
    let mut now_fn = {
        let clock = Rc::clone(&clock);
        move || {
            let mut now = clock.borrow_mut();
            let current = *now;
            *now += 11.0;
            current
        }
    };
    let mut sleep_fn = |_: u64| {};
    let mut stop_fn = move || stop_opener.is_exhausted();
    let mut hooks = LoopHooks {
        now: &mut now_fn,
        sleep: &mut sleep_fn,
        stop: &mut stop_fn,
        factory_changed: None,
    };
    let store = store_of(&home);
    let claims = claims_of(&home);
    let factory = factory_of(&root);
    let owners = spiral_core::owners::TargetOwners::default();
    let admissions = admissions_of(&home);
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: "ledger-version",
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    let state1 = stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, Some(&wiring));
    assert_eq!(state1.queue.len(), 1, "the first delivery queues");
    assert_eq!(
        admissions.records().unwrap().len(),
        3,
        "lead, run, acknowledged"
    );
    // The run id the first delivery's job took - read off the ledger's
    // own fold, the run counter itself being the process's.
    let run_a = admissions
        .entries()
        .unwrap()
        .iter()
        .find(|entry| entry.item.as_deref() == Some("masoudghanbarii/spiral#51"))
        .unwrap()
        .run
        .unwrap();

    // COMPLETE, then DELETE the job lifecycle: the queue is in-memory
    // and dies with the loop the way a drain-and-reload does; the
    // fresh loop below carries none of it. The ledger file is all
    // that outlives the job history - the issue's whole point.
    drop(state1);
    drop(wiring);

    // LOOP 2: fresh everything in the same home. The SAME occurrence
    // redelivered on a fresh GUID is refused without consulting the
    // job lifecycle at all; a genuinely new occurrence still admits.
    let source2 = FakeEventSource::new_broken(
        [
            envelope_of("del-ledger-2", D51, &body),
            String::new(),
            envelope_of(
                "del-ledger-3",
                D50,
                &marked_body(50, 452, "<!-- probe-runner -->"),
            ),
            String::new(),
        ],
        "curl_exit_7",
    );
    let opener2 = FakeEventSourceFactory::new([Some(source2)]);
    let stop_opener2 = opener2.clone();
    let fake2 = spiral_exec::github::FakeGitHub::new();
    let wiring2 = RunnerWiring {
        queue: spiral_exec::runner::JobQueue::new(),
        chain: vec!["test/model".to_string()],
        marker: "<!-- probe-runner -->".to_string(),
        provenance: spiral_store::provenance::ProvenanceIndex::new(),
        github: Some(&fake2),
        selection: spiral_core::runner_resolve::RunnerSelection::default(),
        workspace_runners: Default::default(),
        runner_default: String::new(),
        selector: std::cell::RefCell::new(spiral_core::runner_resolve::RunnerSelector::new(
            Box::new(|_: &str| None),
        )),
        runner: None,
    };
    let mut now_fn2 = {
        let clock = Rc::clone(&clock);
        move || {
            let mut now = clock.borrow_mut();
            let current = *now;
            *now += 11.0;
            current
        }
    };
    let mut sleep_fn2 = |_: u64| {};
    let mut stop_fn2 = move || stop_opener2.is_exhausted();
    let mut hooks2 = LoopHooks {
        now: &mut now_fn2,
        sleep: &mut sleep_fn2,
        stop: &mut stop_fn2,
        factory_changed: None,
    };
    let store2 = store_of(&home);
    let claims2 = claims_of(&home);
    let admissions2 = admissions_of(&home);
    let frame2 = LoopFrame {
        store: &store2,
        claims: &claims2,
        admissions: &admissions2,
        factory: &factory,
        version: "ledger-version",
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    let state2 = stream_loop(&opener2, HOOK_SECRET, &frame2, &mut hooks2, Some(&wiring2));

    // The same occurrence never re-queued; the new one did.
    assert_eq!(state2.queue.len(), 1, "only the new occurrence queues");
    assert_eq!(
        state2.queue.front().unwrap().item,
        item_of(50),
        "the survivor is the new occurrence"
    );

    // The refusal names its consumed truth: the run the first
    // delivery took and the disposition it ended under.
    let skip = skip_of(&store2, 51, "already_admitted");
    assert_eq!(
        skip.attrs.get("disposition"),
        Some(&serde_json::json!("acknowledged")),
        "the skip names the disposition"
    );
    assert_eq!(
        skip.attrs.get("admitted_run"),
        Some(&serde_json::json!(run_a)),
        "the skip names the run the first delivery took"
    );
    assert_eq!(
        kinds_of(&store2, 51),
        vec!["event_seen", "event_seen", "queued", "skipped"],
        "loop 1 queued the event, loop 2 saw and skipped the redelivery"
    );

    // The write-once ledger: loop 2 appended notes for the new
    // occurrence only, never for the refused one.
    assert_eq!(
        admissions2.records().unwrap().len(),
        6,
        "lead+run+ack per occurrence, no re-admission writes"
    );
    let entries = admissions2.entries().unwrap();
    let first = entries
        .iter()
        .find(|entry| entry.item.as_deref() == Some("masoudghanbarii/spiral#51"))
        .unwrap();
    assert_eq!(first.run, Some(run_a), "the run the first delivery took");
    assert_eq!(
        first.disposition,
        spiral_core::admission::Disposition::Acknowledged
    );
    assert_eq!(
        first.recency, first.admitted_at,
        "one frame's notes share the judgement epoch"
    );
    let second_entry = entries
        .iter()
        .find(|entry| entry.item.as_deref() == Some("masoudghanbarii/spiral#50"))
        .unwrap();
    assert!(
        second_entry.run.is_some(),
        "the fresh loop notes its own run"
    );
    assert_eq!(
        second_entry.disposition,
        spiral_core::admission::Disposition::Acknowledged
    );

    // The claim registry saw one claim per occurrence: the refused
    // redelivery never re-claimed and never touched the ledger.
    assert_eq!(claim_records(&claims2).len(), 2);

    clean(&home);
    clean(&root);
}

// ---------------------------------------------------------------------------
// The reconnect ladder (issue #4674)
// ---------------------------------------------------------------------------

/// One scripted run of [`stream_loop`] with no events. `clock` is the
/// epoch of each stream edge. The loop ends when `stop_after` waits have
/// run (0: when the script runs out). Returns the waits and the fleet
/// spans.
fn ladder_run(
    name: &str,
    script: Vec<Option<FakeEventSource>>,
    clock: &[f64],
    stop_after: usize,
) -> (Vec<u64>, Vec<spiral_core::span::Span>) {
    let home = temp_dir(name);
    let _ = std::fs::create_dir_all(&home);
    let root = temp_dir(&format!("{name}-root"));
    write_factory(&root, "on");
    let store = store_of(&home);
    let opener = FakeEventSourceFactory::new(script);
    let stop_opener = opener.clone();
    let mut epochs: VecDeque<f64> = clock.iter().copied().collect();
    let mut now_fn = move || epochs.pop_front().unwrap_or(1.0e6);
    let sleeps = Rc::new(RefCell::new(Vec::new()));
    let mut sleep_fn = {
        let sleeps = Rc::clone(&sleeps);
        move |seconds: u64| sleeps.borrow_mut().push(seconds)
    };
    let mut stop_fn = {
        let sleeps = Rc::clone(&sleeps);
        move || match stop_after {
            0 => stop_opener.is_exhausted(),
            n => sleeps.borrow().len() >= n,
        }
    };
    let mut hooks = LoopHooks {
        now: &mut now_fn,
        sleep: &mut sleep_fn,
        stop: &mut stop_fn,
        factory_changed: None,
    };
    let factory = factory_of(&root);
    let claims = claims_of(&home);
    let admissions = admissions_of(&home);
    let owners = spiral_core::owners::TargetOwners::default();
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: "ladder-version",
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, None);
    let spans = store.fleet_spans();
    let waits = sleeps.borrow().clone();
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&root);
    (waits, spans)
}

fn dropped() -> Option<FakeEventSource> {
    Some(FakeEventSource::new_broken(
        Vec::<String>::new(),
        "curl_exit_18",
    ))
}

#[test]
fn an_accept_then_drop_relay_climbs_the_ladder() {
    // Every open succeeds and every session drops within its second.
    let script = (0..4).map(|_| dropped()).collect();
    let (waits, spans) = ladder_run("ladder-drop", script, &[100.0; 8], 4);
    assert_eq!(waits, [0, 1, 2, 4]);
    // Four losses in one second stay four records, wait and step aboard.
    let mut losses: Vec<[Option<u64>; 3]> = spans
        .iter()
        .filter(|s| s.kind == "stream_error")
        .map(|s| {
            ["streak", "retry_in", "ladder_step"]
                .map(|key| s.attrs.get(key).and_then(|v| v.as_u64()))
        })
        .collect();
    losses.sort();
    assert_eq!(
        losses,
        [[1, 0, 0], [2, 1, 1], [3, 2, 2], [4, 4, 3]].map(|loss| loss.map(Some))
    );
}

#[test]
fn a_long_session_resets_the_ladder_in_the_loop() {
    let mut script: Vec<_> = (0..5).map(|_| dropped()).collect();
    script[3] = Some(FakeEventSource::new_broken([": ping"], "curl_exit_18"));
    // Open/lost pairs; only the fourth session lasts (500 seconds).
    let clock = [0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 10.0, 510.0, 511.0, 512.0];
    let (waits, _) = ladder_run("ladder-reset", script, &clock, 5);
    assert_eq!(waits, [0, 1, 2, 0, 1]);
}

#[test]
fn a_long_connect_that_heard_nothing_is_not_a_session() {
    // A blackholed relay: each `curl` hangs for minutes, then gives up.
    let script = (0..3).map(|_| dropped()).collect();
    let clock = [0.0, 100.0, 101.0, 200.0, 201.0, 300.0];
    let (waits, _) = ladder_run("ladder-silent", script, &clock, 3);
    assert_eq!(waits, [0, 1, 2]);
}

#[test]
fn failed_opens_climb_and_every_one_is_recorded() {
    let script = vec![dropped(), None, None];
    let (waits, spans) = ladder_run("ladder-open", script, &[0.0, 1.0, 2.0, 4.0], 3);
    assert_eq!(waits, [0, 1, 2]);
    let errors: Vec<&str> = spans
        .iter()
        .filter(|s| s.kind == "stream_error")
        .filter_map(|s| s.attrs.get("error")?.as_str())
        .collect();
    assert_eq!(errors, ["curl_exit_18", "open_failed", "open_failed"]);
}

#[test]
fn a_stop_during_the_wait_opens_nothing_more() {
    let script = vec![dropped(), dropped(), dropped()];
    let (waits, spans) = ladder_run("ladder-stop", script, &[0.0, 1.0, 2.0, 3.0], 2);
    assert_eq!(waits, [0, 1]);
    let kinds: Vec<&str> = spans.iter().map(|s| s.kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "stream_open",
            "stream_error",
            "stream_recovered",
            "stream_error"
        ]
    );
}
