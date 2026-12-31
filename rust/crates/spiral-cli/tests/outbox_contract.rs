//! `spiral outbox` end-to-end (issue #1594): the durable shared outbox
//! from the operator's side - pairing records, deterministic per-post
//! ids, dispatch over a real store home, shadow-mode recording without
//! sending, duplicate suppression across restarts, the delivery history
//! the dashboard reads, and the crash/restart exactly-once contract the
//! stub transport holds. No test touches the network: every transport
//! here is the stub.

use serde_json::{json, Value};
use spiral_core::outbox::{
    build_message, content_hash, post_id, should_send, Connector, FeishuConnector, OutboxStatus,
    Resolution, StubTransport, Transport,
};
use spiral_core::span::{span_id, Span};
use spiral_store::outbox::{mark_failed, mark_sent, AppendStatus, OutboxStore};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp home per test.
fn temp_home(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-outbox-cli-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// A transport handle the test keeps a second reference to, so the
/// "restart" below reuses the exact same transport instance - the stub
/// carries the durable transport state (its seen-set) across the seam.
struct SharedTransport(Arc<StubTransport>);

impl Transport for SharedTransport {
    fn send(&self, destination: &str, payload: &serde_json::Value) -> Result<(), String> {
        self.0.send(destination, payload)
    }
}

/// Run `spiral outbox <args>` with `SPIRAL_HOME`/`HOME` at `home`.
fn outbox(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["outbox"].iter().chain(args.iter()))
        .env("SPIRAL_HOME", home)
        .env("HOME", home)
        .env_remove("ISSUE_AGENT_DIR")
        .output()
        .expect("spiral binary runs")
}

/// Run `spiral owner <args>` against the same home.
fn owner(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["owner"].iter().chain(args.iter()))
        .env("SPIRAL_HOME", home)
        .env("HOME", home)
        .env_remove("ISSUE_AGENT_DIR")
        .output()
        .expect("spiral binary runs")
}

/// The stdout JSON (one line) of a call.
fn stdout_json(out: &Output) -> Value {
    assert!(
        out.status.success(),
        "the call failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let trimmed = stdout.trim();
    let value: Value = serde_json::from_str(trimmed)
        .unwrap_or_else(|e| panic!("the output is not one JSON line ({e}): {trimmed:?}"));
    assert_eq!(
        stdout.lines().count(),
        1,
        "exactly one JSON line on stdout: {stdout:?}"
    );
    value
}

/// A minimal valid factory root for dispatch (schema 1, the five
/// mandatory modes, invariants covered by the frozen paths). The
/// `[outbox]` table is what the dispatcher reads.
fn factory_root(home: &Path, outbox_mode: &str) {
    let root = home.join("root");
    std::fs::create_dir_all(root.join("factory")).unwrap();
    std::fs::write(
        root.join("factory/factory.toml"),
        format!(
            r#"schema = 1
trusted_authors = ["owner"]

[modes]
verify = "on"
release = "on"
rollback = "on"
improve = "on"
intake = "on"
outbox = "{outbox_mode}"

[promotion]
after = 5

[budgets]
retries_per_item = 3
run_minutes = 30
runs_per_hour = 6

[models]
chain = ["claude"]

[release]
quiet_minutes = 60

[watch]
minutes = 10

[improve]
max_open = 3
trial_items = 10

[frozen]
paths = ["factory/invariants.toml"]
"#
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("factory/invariants.toml"),
        r#"schema = 1

[ceilings]
retries_per_item = 5
run_minutes = 60
runs_per_hour = 10
improve_max_open = 5

[frozen]
paths = ["factory/invariants.toml"]
"#,
    )
    .unwrap();
}

/// Seed a real directory owner through `spiral owner add` (Human /
/// Active / Connected defaults).
fn seed_owner(home: &Path, email: &str, id: &str) {
    let out = owner(home, &["add", email, "--id", id, "--name", "Alice"]);
    assert!(
        out.status.success(),
        "the owner seed failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_outbox_verbs_are_documented_and_validated() {
    let home = temp_home("verbs");
    std::fs::create_dir_all(&home).unwrap();

    // No sub-verb: usage, exit 2.
    let no_verb = outbox(&home, &[]);
    assert_eq!(no_verb.status.code(), Some(2));

    // Unknown sub-verb: usage, exit 2.
    let bad = outbox(&home, &["frobnicate"]);
    assert_eq!(bad.status.code(), Some(2));

    // Missing required flags on pair: exit 2.
    let missing = outbox(&home, &["pair", "--owner", "alice@example.com"]);
    assert_eq!(missing.status.code(), Some(2));

    // Unknown channel on pair: exit 2.
    let unknown = outbox(
        &home,
        &[
            "pair",
            "--owner",
            "alice@example.com",
            "--channel",
            "carrier-pigeon",
            "--destination",
            "@alice",
        ],
    );
    assert_eq!(unknown.status.code(), Some(2));
}

#[test]
fn pairing_records_round_trip_and_replace() {
    let home = temp_home("pairing");
    std::fs::create_dir_all(&home).unwrap();

    let paired = stdout_json(&outbox(
        &home,
        &[
            "pair",
            "--owner",
            "alice@example.com",
            "--channel",
            "feishu",
            "--destination",
            "ou_alice",
        ],
    ));
    assert_eq!(paired["ok"], json!(true));
    assert_eq!(paired["owner_id"], json!("alice@example.com"));
    assert_eq!(paired["channel"], json!("feishu"));
    assert_eq!(paired["destination"], json!("ou_alice"));
    let channel_id = paired["channel_id"].as_str().unwrap().to_string();
    assert_eq!(channel_id.len(), 16, "the channel id is a 16-hex post id");

    // The record lists back.
    let listed = stdout_json(&outbox(&home, &["pairings"]));
    let records = listed["pairings"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["channel_id"], json!(channel_id));
    assert_eq!(records[0]["destination"], json!("ou_alice"));

    // Re-pairing the same owner+channel replaces, not appends.
    stdout_json(&outbox(
        &home,
        &[
            "pair",
            "--owner",
            "alice@example.com",
            "--channel",
            "feishu",
            "--destination",
            "ou_alice_v2",
        ],
    ));
    let listed = stdout_json(&outbox(&home, &["pairings"]));
    let records = listed["pairings"].as_array().unwrap();
    assert_eq!(records.len(), 1, "re-pairing replaces the record");
    assert_eq!(records[0]["destination"], json!("ou_alice_v2"));

    // A second channel for the same owner is a separate record.
    stdout_json(&outbox(
        &home,
        &[
            "pair",
            "--owner",
            "alice@example.com",
            "--channel",
            "telegram",
            "--destination",
            "424242",
        ],
    ));
    let listed = stdout_json(&outbox(&home, &["pairings"]));
    assert_eq!(listed["pairings"].as_array().unwrap().len(), 2);

    // The channel id is deterministic: a fresh home, the same inputs,
    // the same id.
    let other = temp_home("pairing-deterministic");
    std::fs::create_dir_all(&other).unwrap();
    let paired = stdout_json(&outbox(
        &other,
        &[
            "pair",
            "--owner",
            "alice@example.com",
            "--channel",
            "feishu",
            "--destination",
            "ou_alice",
        ],
    ));
    assert_eq!(paired["channel_id"], json!(channel_id));
}

#[test]
fn notify_enqueues_and_dedups_on_the_post_id() {
    let home = temp_home("notify");
    std::fs::create_dir_all(&home).unwrap();
    seed_owner(&home, "alice@example.com", "11");

    stdout_json(&outbox(
        &home,
        &[
            "pair",
            "--owner",
            "alice@example.com",
            "--channel",
            "feishu",
            "--destination",
            "ou_alice",
        ],
    ));

    // Without a pairing record: a loud refusal, exit 1.
    let unpaired = outbox(
        &home,
        &[
            "notify",
            "--item",
            "owner:bob@example.com",
            "--event",
            "parked",
        ],
    );
    assert_eq!(unpaired.status.code(), Some(1));
    let body: Value = serde_json::from_slice(&unpaired.stdout).unwrap();
    assert_eq!(body["ok"], json!(false));

    // With a pairing: enqueued, one JSON line.
    let first = stdout_json(&outbox(
        &home,
        &[
            "notify",
            "--item",
            "owner:alice@example.com",
            "--event",
            "parked",
        ],
    ));
    assert_eq!(first["ok"], json!(true));
    let reported_post_id = first["post_id"].as_str().unwrap().to_string();
    assert_eq!(reported_post_id.len(), 16);
    assert_eq!(first["duplicate"], json!(false));

    // The identical call again: same post id, marked duplicate, nothing
    // written twice.
    let second = stdout_json(&outbox(
        &home,
        &[
            "notify",
            "--item",
            "owner:alice@example.com",
            "--event",
            "parked",
        ],
    ));
    assert_eq!(second["duplicate"], json!(true));
    assert_eq!(second["post_id"], json!(reported_post_id));

    // The id is derived from the stable inputs only: recomputed by the
    // same formula the store dedups on.
    let channel_id = post_id(
        Some("spiral-outbox-pair"),
        "pair",
        "feishu",
        "alice@example.com|ou_alice",
    );
    let expected = post_id(
        Some("owner:alice@example.com"),
        "parked",
        "feishu",
        &content_hash(
            Some("owner:alice@example.com"),
            "parked",
            "alice@example.com",
            &channel_id,
            "work item owner:alice@example.com reached state parked",
        ),
    );
    assert_eq!(
        reported_post_id, expected,
        "the post id is deterministic over (item, event, channel, body)"
    );

    // A different event is a different post: the state transition is
    // part of the id, so it notifies once per event.
    let moved = stdout_json(&outbox(
        &home,
        &[
            "notify",
            "--item",
            "owner:alice@example.com",
            "--event",
            "failed",
        ],
    ));
    assert_eq!(moved["duplicate"], json!(false));
    assert_ne!(moved["post_id"], json!(reported_post_id));
}

#[test]
fn status_reports_counts_and_history() {
    let home = temp_home("status");
    std::fs::create_dir_all(&home).unwrap();

    // A fresh home: all counts zero, empty history.
    let fresh = stdout_json(&outbox(&home, &["status"]));
    assert_eq!(fresh["ok"], json!(true));
    assert_eq!(fresh["counts"]["pending"], json!(0));
    assert_eq!(fresh["counts"]["sent"], json!(0));
    assert_eq!(fresh["counts"]["dead_letter"], json!(0));
    assert_eq!(fresh["history"], json!({}));
    assert_eq!(fresh["parse_errors"], json!(0));

    // Seed a message through the store, then read the status back.
    seed_owner(&home, "alice@example.com", "11");
    stdout_json(&outbox(
        &home,
        &[
            "pair",
            "--owner",
            "alice@example.com",
            "--channel",
            "telegram",
            "--destination",
            "424242",
        ],
    ));
    stdout_json(&outbox(
        &home,
        &[
            "notify",
            "--item",
            "owner:alice@example.com",
            "--event",
            "parked",
            "--body",
            "the parked notice",
        ],
    ));
    // Mark it sent through the store layer, then the status reflects it.
    let store = OutboxStore::open(&home).unwrap();
    let log = store.read_all().unwrap();
    let message = log.messages.first().unwrap().clone();
    store
        .update(
            &message.id,
            &mark_sent(&message, "2026-12-23T00:00:00+00:00"),
        )
        .unwrap();

    let shown = stdout_json(&outbox(&home, &["status"]));
    assert_eq!(shown["counts"]["pending"], json!(0));
    assert_eq!(shown["counts"]["sent"], json!(1));
    let history = shown["history"].as_object().unwrap();
    assert_eq!(history.len(), 1, "one delivery entry");
    let entries = history.values().next().unwrap().as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["event"], json!("parked"));
    assert_eq!(entries[0]["status"], json!("sent"));
    assert_eq!(entries[0]["item"], json!("owner:alice@example.com"));
}

#[test]
fn dispatch_requires_a_factory_root() {
    let home = temp_home("dispatch");
    std::fs::create_dir_all(&home).unwrap();

    // No factory at all: exit 2 (the factory load is the dispatcher's
    // precondition).
    let missing = outbox(
        &home,
        &["dispatch", "--root", home.join("nope").to_str().unwrap()],
    );
    assert_eq!(missing.status.code(), Some(2));
}

#[test]
fn dispatch_parks_items_and_shadow_mode_records_without_sending() {
    let home = temp_home("dispatch-shadow");
    std::fs::create_dir_all(&home).unwrap();
    factory_root(&home, "shadow");

    // Seed the directory owner and park an item for them.
    seed_owner(&home, "alice@example.com", "11");
    let item = "masoudghanbarii/spiral#1594";
    let store = spiral_store::trace::TraceStore::open(&home).unwrap();
    store
        .append(&Span::new(
            span_id(
                "spiral",
                &format!("1594:{item}:parked:2026-12-23T00:00:00Z"),
            ),
            "2026-12-23T00:00:00Z".into(),
            Some(item.parse().unwrap()),
            Some(6),
            spiral_core::span::Stage::Run,
            "parked",
            "spiral",
            "3fa9c1e2b7d0",
            serde_json::json!({ "owner": "alice@example.com" })
                .as_object()
                .unwrap()
                .clone(),
        ))
        .unwrap();

    stdout_json(&outbox(
        &home,
        &[
            "pair",
            "--owner",
            "alice@example.com",
            "--channel",
            "feishu",
            "--destination",
            "ou_alice",
        ],
    ));

    // Shadow mode: the item enqueues (resolved + recorded), nothing
    // sends, the counts show pending.
    let first = stdout_json(&outbox(
        &home,
        &["dispatch", "--root", home.join("root").to_str().unwrap()],
    ));
    assert_eq!(first["ok"], json!(true));
    assert_eq!(first["mode"], json!("shadow"));
    assert_eq!(first["enqueued"], json!(1));
    assert_eq!(first["duplicates"], json!(0));
    assert_eq!(first["sent"], json!(0), "shadow mode never sends");
    assert_eq!(first["failed"], json!(0));
    assert_eq!(first["skipped"], json!(0));

    let shown = stdout_json(&outbox(&home, &["status"]));
    assert_eq!(shown["counts"]["pending"], json!(1));
    let history = shown["history"].as_object().unwrap();
    let entries = history.values().next().unwrap().as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["event"], json!("parked"));
    assert_eq!(entries[0]["item"], json!(item));

    // Re-dispatch: the same item derives the same post id, so it is a
    // duplicate - never a second post.
    let second = stdout_json(&outbox(
        &home,
        &["dispatch", "--root", home.join("root").to_str().unwrap()],
    ));
    assert_eq!(second["enqueued"], json!(0));
    assert_eq!(second["duplicates"], json!(1));
    assert_eq!(second["sent"], json!(0));

    // Still exactly one pending message.
    let shown = stdout_json(&outbox(&home, &["status"]));
    assert_eq!(shown["counts"]["pending"], json!(1));
}

/// A refused run has no timed wait, so its owner hears of it (issue #5188).
#[test]
fn dispatch_tells_the_owner_of_an_untimed_block() -> Result<(), Box<dyn std::error::Error>> {
    let home = temp_home("dispatch-blocked");
    std::fs::create_dir_all(&home)?;
    factory_root(&home, "shadow");
    seed_owner(&home, "alice@example.com", "11");
    let item = "masoudghanbarii/spiral#5188";
    let store = spiral_store::trace::TraceStore::open(&home)?;
    for (ts, kind, attrs) in [
        (
            "2026-12-23T00:00:00Z",
            "run_started",
            json!({"owner": "alice@example.com"}),
        ),
        (
            "2026-12-23T00:01:00Z",
            "run_finished",
            json!({"status": "failed", "blocked": "provider_refusal"}),
        ),
    ] {
        store.append(&Span::new(
            span_id("spiral", &format!("{item}:{kind}")),
            ts.into(),
            Some(item.parse()?),
            Some(1),
            spiral_core::span::Stage::Run,
            kind,
            "spiral",
            "3fa9c1e2b7d0",
            attrs.as_object().cloned().unwrap_or_default(),
        ))?;
    }
    stdout_json(&outbox(
        &home,
        &[
            "pair",
            "--owner",
            "alice@example.com",
            "--channel",
            "feishu",
            "--destination",
            "ou_alice",
        ],
    ));
    let root = home.join("root");
    let sent = stdout_json(&outbox(
        &home,
        &["dispatch", "--root", &root.to_string_lossy()],
    ));
    assert_eq!(sent["enqueued"], json!(1));
    Ok(())
}

#[test]
fn dispatch_skips_items_whose_owner_is_not_in_the_directory() {
    let home = temp_home("dispatch-gating");
    std::fs::create_dir_all(&home).unwrap();
    factory_root(&home, "shadow");

    // No directory owner seeded: the item's pairing resolves, but the
    // owner fails directory resolution, so dispatch skips quietly.
    let item = "masoudghanbarii/spiral#1594";
    let store = spiral_store::trace::TraceStore::open(&home).unwrap();
    store
        .append(&Span::new(
            span_id("spiral", "1594-gate"),
            "2026-12-23T00:00:00Z".into(),
            Some(item.parse().unwrap()),
            Some(6),
            spiral_core::span::Stage::Run,
            "parked",
            "spiral",
            "3fa9c1e2b7d0",
            serde_json::json!({ "owner": "alice@example.com" })
                .as_object()
                .unwrap()
                .clone(),
        ))
        .unwrap();
    stdout_json(&outbox(
        &home,
        &[
            "pair",
            "--owner",
            "alice@example.com",
            "--channel",
            "feishu",
            "--destination",
            "ou_alice",
        ],
    ));

    let report = stdout_json(&outbox(
        &home,
        &["dispatch", "--root", home.join("root").to_str().unwrap()],
    ));
    assert_eq!(report["enqueued"], json!(0));
    assert_eq!(report["skipped"], json!(1));
}

// ---------------------------------------------------------------------------
// The crash/restart exactly-once contract (issue #1594, pitfall 1): a
// crash between the transport send and the mark_sent leaves the message
// pending; the next pass must not post twice. The stub transport's
// per-post-id dedup is the idempotence the contract rests on, and the
// restart re-runs the delivery loop through the public APIs only.

#[test]
fn a_crash_mid_delivery_reposts_exactly_once() {
    // Build + append a message through the public store API.
    let resolution = Resolution {
        owner_id: "alice@example.com".into(),
        channel_id: post_id(
            Some("spiral-outbox-pair"),
            "pair",
            "feishu",
            "alice@example.com|ou_alice",
        ),
        last_error: None,
    };
    let message = build_message(
        Some("masoudghanbarii/spiral#1594"),
        "parked",
        &resolution,
        "feishu",
        "work item masoudghanbarii/spiral#1594 reached state parked",
        "2026-12-23T00:00:00+00:00",
    );
    let store = OutboxStore::open(temp_home("crash")).unwrap();
    store.append(&message).unwrap();

    // The first pass sends... and crashes before mark_sent. The log
    // still says pending; the transport has accepted the post. The
    // connector is wrapped in a shared handle so the "restart" below
    // reuses the exact same transport instance (a real restart reuses
    // the durable transport state - the stub's seen-set - across the
    // seam).
    let transport = Arc::new(StubTransport::ok());
    let connector = FeishuConnector::new(SharedTransport(Arc::clone(&transport)));
    let log = store.read_all().unwrap();
    let stored = log.messages.first().unwrap().clone();
    assert!(should_send(&stored, false), "pending + unsent = send");
    let payload = spiral_core::outbox::OutboxPayload {
        post_id: stored.id.clone(),
        item: stored.item.clone(),
        event: stored.event.clone(),
        body: stored.body.clone(),
    };
    connector.send("ou_alice", &payload).unwrap();
    assert_eq!(transport.accepted_count(), 1);

    // ...restart: a fresh store handle over the same home, the same
    // stub transport (the process that crashed held no state), the
    // delivery loop re-run through the public APIs.
    let restarted = OutboxStore::open(store.home()).unwrap();
    let log = restarted.read_all().unwrap();
    let stored = log.messages.first().unwrap().clone();
    assert!(
        should_send(&stored, false),
        "the crash left the message pending, so the retry offers it"
    );
    // The transport-level dedup: the same post id is suppressed.
    let payload = spiral_core::outbox::OutboxPayload {
        post_id: stored.id.clone(),
        item: stored.item.clone(),
        event: stored.event.clone(),
        body: stored.body.clone(),
    };
    connector.send("ou_alice", &payload).unwrap();
    assert_eq!(
        transport.accepted_count(),
        1,
        "exactly one post reaches the transport"
    );
    assert_eq!(transport.send_count(), 2, "the retry did reach the seam");

    // The retry now marks it sent - and the dedup on the log holds even
    // a full second restart.
    restarted
        .update(&stored.id, &mark_sent(&stored, "2026-12-23T00:01:00+00:00"))
        .unwrap();
    let log = restarted.read_all().unwrap();
    assert!(!should_send(&log.messages[0], false));
    assert!(
        !should_send(&log.messages[0], true),
        "sent messages are never re-sent"
    );

    // The re-appended identical message is a duplicate, never a second
    // log line: the store's append dedup.
    let again = restarted.append(&build_message(
        Some("masoudghanbarii/spiral#1594"),
        "parked",
        &resolution,
        "feishu",
        "work item masoudghanbarii/spiral#1594 reached state parked",
        "2026-12-23T00:02:00+00:00",
    ));
    assert!(matches!(again, Ok(AppendStatus::Duplicate)));
}

#[test]
fn failed_sends_dead_letter_at_the_max_attempts() {
    let transport = StubTransport::failing("feishu: the webhook is down");
    let connector = FeishuConnector::new(transport);

    let resolution = Resolution {
        owner_id: "alice@example.com".into(),
        channel_id: post_id(
            Some("spiral-outbox-pair"),
            "pair",
            "feishu",
            "alice@example.com|ou_alice",
        ),
        last_error: None,
    };
    let message = build_message(
        Some("masoudghanbarii/spiral#1594"),
        "failed",
        &resolution,
        "feishu",
        "work item masoudghanbarii/spiral#1594 reached state failed",
        "2026-12-23T00:00:00+00:00",
    );
    let store = OutboxStore::open(temp_home("dead-letter")).unwrap();
    store.append(&message).unwrap();

    // Five attempts: four retried failures, the fifth dead-letters.
    for i in 0..5u64 {
        let log = store.read_all().unwrap();
        let stored = log.messages.first().unwrap().clone();
        let payload = spiral_core::outbox::OutboxPayload {
            post_id: stored.id.clone(),
            item: stored.item.clone(),
            event: stored.event.clone(),
            body: stored.body.clone(),
        };
        let result = connector.send("ou_alice", &payload);
        assert!(result.is_err(), "attempt {} fails", i + 1);
        let updated = mark_failed(
            &stored,
            "2026-12-23T00:00:00+00:00",
            "feishu: the webhook is down",
            5,
        );
        store.update(&updated.id, &updated).unwrap();
    }

    let log = store.read_all().unwrap();
    let stored = &log.messages[0];
    assert_eq!(stored.attempts, 5);
    assert_eq!(stored.status, OutboxStatus::DeadLetter);
    // The store's own marking: the fifth failure dead-lettered it.
    assert!(
        stored.last_error.as_deref().unwrap().contains("webhook"),
        "the last error is recorded"
    );
}

/// Issue #4997: a dead-lettered message goes back in line only for the
/// destination recorded on it, and a sent one never does.
#[test]
fn redeliver_keeps_the_recorded_destination() -> Result<(), Box<dyn std::error::Error>> {
    let home = temp_home("redeliver");
    seed_owner(&home, "alice@example.com", "1");
    let pair = |destination: &str| {
        stdout_json(&outbox(
            &home,
            &[
                "pair",
                "--owner",
                "alice@example.com",
                "--channel",
                "feishu",
                "--destination",
                destination,
            ],
        ))
    };
    pair("ou_alice");
    let id = stdout_json(&outbox(
        &home,
        &["notify", "--item", "o/r#1", "--event", "failed"],
    ))["post_id"]
        .as_str()
        .ok_or("no post id")?
        .to_string();
    let store = OutboxStore::open(&home)?;
    let queued = store.read_all()?.messages.remove(0);
    // Still pending: the dispatcher already retries it.
    assert!(!outbox(&home, &["redeliver", &id]).status.success());

    let dead = mark_failed(&queued, "2026-12-23T00:00:00Z", "timed out", 1);
    store.update(&id, &dead)?;
    stdout_json(&outbox(&home, &["redeliver", &id]));
    let again = store.read_all()?.messages.remove(0);
    assert_eq!(again.status, OutboxStatus::Pending);
    assert_eq!((again.attempts, again.last_error.clone()), (0, None));
    assert_eq!(again.channel_id, queued.channel_id);

    store.update(&id, &mark_sent(&again, "2026-12-23T00:00:00Z"))?;
    assert!(!outbox(&home, &["redeliver", &id]).status.success());

    // A moved destination is a different recipient: refused.
    store.update(&id, &dead)?;
    pair("ou_someone_else");
    assert!(!outbox(&home, &["redeliver", &id]).status.success());
    assert_eq!(
        store.read_all()?.messages.remove(0).status,
        OutboxStatus::DeadLetter
    );
    Ok(())
}
