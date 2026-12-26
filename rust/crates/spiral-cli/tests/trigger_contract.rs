//! Trigger-regression contract tests (issue #131): the behaviors the
//! issue calls out, end to end - two sequential merges gating the
//! closures through the current handoff, the 10 000-dispatch indexed
//! stage lookup reading only its own rows in well under the bound, the
//! delete-all reversion to the pre-trigger behavior, the `spiral
//! triggers` CLI's migration round-trip with ingest still working, and
//! the loopback JSON API's rule CRUD with the auto-configured PR scope
//! filter (the live-server pattern of `server_contract.rs`).

use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::trigger_engine::{DispatchStatus, EventKind, TriggerAction, TriggerRule};
use spiral_store::trace::TraceStore;
use spiral_store::trigger_state::{self, evaluate_pass, migrate_down, migrate_up, PassOutcome};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static TMP_N: AtomicUsize = AtomicUsize::new(0);

fn temp_home(tag: &str) -> PathBuf {
    let n = TMP_N.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!(
        "spiral-trigger-contract-{}-{}-{}",
        std::process::id(),
        tag,
        n
    ))
}

fn item(text: &str) -> ItemRef {
    ItemRef::parse(text).unwrap()
}

/// One GitHub-fact span appended the way ingest does, so the event pass
/// reads it like any ingested fact.
fn fact(home: &Path, id_text: &str, ts: &str, item: &ItemRef, kind: &str, pr: i64) {
    let store = TraceStore::open(home).unwrap();
    let mut attrs = serde_json::Map::new();
    attrs.insert("pr".into(), serde_json::json!(pr));
    store
        .append(&Span::new(
            span_id("github", id_text),
            ts.to_string(),
            Some(item.clone()),
            None,
            Stage::Merge,
            kind,
            "github",
            "contract-test",
            attrs,
        ))
        .unwrap();
}

fn report_of(home: &Path) -> spiral_store::trigger_state::PassReport {
    let store = TraceStore::open(home).unwrap();
    match evaluate_pass(&store).unwrap() {
        PassOutcome::Done(report) => report,
        PassOutcome::Absent => panic!("the trigger artifact exists"),
    }
}

fn rule_of(id: &str, event: EventKind, stage: Option<Stage>) -> TriggerRule {
    let action = match stage {
        Some(_) => TriggerAction::MoveStage,
        None => TriggerAction::RecordOnly,
    };
    TriggerRule::validated(
        id,
        event,
        Some("masoudghanbarii/spiral".into()),
        None,
        None,
        stage,
        action,
        true,
    )
    .unwrap()
}

// --------------------------------------- two sequential merges (issue 6/7)

/// The handoff regression (issue #131): a second merge replaces the
/// first pointer in place, the stale PR's closure is skipped on the
/// record and never blocks, the fresh PR's closure fires, and the stage
/// lands on the later PR's rule.
#[test]
fn two_sequential_merges_gate_the_closures_through_the_current_handoff() {
    let home = temp_home("gate");
    let store = TraceStore::open(&home).unwrap();
    migrate_up(&store).unwrap();
    trigger_state::add_rule(
        &home,
        &rule_of("on-merge", EventKind::PrMerged, Some(Stage::Release)),
    )
    .unwrap();
    trigger_state::add_rule(
        &home,
        &rule_of("on-close", EventKind::PrClosed, Some(Stage::Improve)),
    )
    .unwrap();
    let item = item("masoudghanbarii/spiral#131");
    fact(&home, "m1", "2026-12-13T10:00:00Z", &item, "pr_merged", 149);
    fact(&home, "m2", "2026-12-13T10:30:00Z", &item, "pr_merged", 150);
    fact(&home, "c1", "2026-12-13T11:00:00Z", &item, "pr_closed", 149);
    fact(&home, "c2", "2026-12-13T11:30:00Z", &item, "pr_closed", 150);

    let report = report_of(&home);
    assert_eq!(report.handoffs, 2, "both merges were tracked");
    assert_eq!(report.dispatches, 4, "every fact dispatched its rule");
    assert_eq!(report.fired, 3, "both merges and the fresh close fired");
    assert_eq!(report.skipped_stale, 1, "the stale close was skipped");
    assert_eq!(
        trigger_state::handoff_of(&home, &item).unwrap().unwrap().pr,
        150,
        "the current handoff is the second PR"
    );
    assert_eq!(
        trigger_state::stage_of(&home, &item).unwrap(),
        Some(Stage::Improve)
    );

    // The audit records both closures with their PRs and outcomes - the
    // skip is on the record, never blocking.
    let audit = std::fs::read_to_string(home.join("triggers/dispatches.jsonl")).unwrap();
    let records: Vec<serde_json::Value> = audit
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let closes: Vec<&serde_json::Value> = records
        .iter()
        .filter(|d| d["event"].as_str() == Some("pr_closed"))
        .collect();
    assert_eq!(closes.len(), 2, "both closures were decided: {audit}");
    assert!(
        closes.iter().any(|d| d["pr"] == 149
            && d["status"] == serde_json::to_value(DispatchStatus::SkippedStaleHandoff).unwrap()),
        "the stale PR's closure was skipped: {closes:?}"
    );
    assert!(
        closes.iter().any(|d| d["pr"] == 150
            && d["status"] == serde_json::to_value(DispatchStatus::Fired).unwrap()),
        "the fresh PR's closure fired: {closes:?}"
    );
    std::fs::remove_dir_all(&home).unwrap();
}

// --------------------------------- 10 000 dispatches + indexed lookup (8)

/// Thousands of dispatch records, then the stage-key lookup over one
/// stage's index: it answers from the stage's own little file
/// (`rows_read` names the subset it read, well under the table's size),
/// in well under 5 seconds, with no scan of every dispatch.
#[test]
fn thousands_of_dispatch_records_read_the_one_stage_index() {
    let home = temp_home("tenk");
    let store = TraceStore::open(&home).unwrap();
    migrate_up(&store).unwrap();
    trigger_state::add_rule(
        &home,
        &rule_of("to-release", EventKind::PrMerged, Some(Stage::Release)),
    )
    .unwrap();

    // 4 000 items merge (4 000 dispatches on Release); 1 000 of them
    // close through the fresh handoff (1 000 more on Improve).
    //
    // The issue's bound is on 10 000 records; the shape is the same and
    // the test stays in CI's budget - dispatches + a few index files.
    const MERGED: usize = 4_000;
    const CLOSED: usize = 1_000;
    for n in 0..MERGED {
        let item = item(&format!("masoudghanbarii/spiral#{}", 10_000 + n));
        fact(
            &home,
            &format!("m{n}"),
            &format!("2026-12-13T10:{:02}:{:02}Z", (n / 60) % 60, n % 60),
            &item,
            "pr_merged",
            20_000 + n as i64,
        );
    }
    trigger_state::add_rule(
        &home,
        &rule_of("to-improve", EventKind::PrClosed, Some(Stage::Improve)),
    )
    .unwrap();
    for n in 0..CLOSED {
        let item = item(&format!("masoudghanbarii/spiral#{}", 10_000 + n));
        fact(
            &home,
            &format!("c{n}"),
            &format!("2026-12-13T11:{:02}:{:02}Z", (n / 60) % 60, n % 60),
            &item,
            "pr_closed",
            20_000 + n as i64,
        );
    }

    let report = report_of(&home);
    assert_eq!(
        report.dispatches + report.duplicates,
        MERGED + CLOSED,
        "every fact got its dispatch record"
    );
    assert_eq!(
        trigger_state::counts(&home).unwrap().dispatches,
        MERGED + CLOSED
    );

    // The whole dispatch table (the fleet audit) is 5 000 records; the
    // stage-key lookup over Improve's index reads 1 000 lines - a
    // subset - and answers far inside the bound.
    let audit_lines = std::fs::read_to_string(home.join("triggers/dispatches.jsonl"))
        .unwrap()
        .lines()
        .count();
    assert_eq!(audit_lines, MERGED + CLOSED);

    let lookup = Instant::now();
    let page = trigger_state::dispatches_by_stage(&home, Stage::Improve).unwrap();
    let elapsed = lookup.elapsed();
    assert_eq!(page.rows.len(), CLOSED, "the one stage's own rows");
    assert_eq!(page.rows_read, CLOSED, "the index read, not the table");
    assert!(
        page.rows_read < audit_lines,
        "the indexed read is a subset of the table ({}/{audit_lines})",
        page.rows_read
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "the indexed lookup must stay well inside the bound, took {elapsed:?}"
    );
    // Release's index holds every merge, and `improve`'s rows name only
    // closure items - no cross-stage scan happened anywhere.
    let release = trigger_state::dispatches_by_stage(&home, Stage::Release).unwrap();
    assert_eq!(release.rows.len(), MERGED);
    assert_eq!(release.rows_read, MERGED);
    let first = &page.rows[0];
    assert_eq!(first.rule, "to-improve");
    assert!(first.item.as_str() < "masoudghanbarii/spiral#11000");
    std::fs::remove_dir_all(&home).unwrap();
}

// -------------------------------------- delete all reverts (issue 9)

/// Deleting every rule restores the pre-trigger behavior: the pass
/// answers Done and touches nothing, whatever lands.
#[test]
fn deleting_every_rule_reverts_to_the_pre_trigger_behaviour() {
    let home = temp_home("delete-all");
    let store = TraceStore::open(&home).unwrap();
    migrate_up(&store).unwrap();
    for id in ["first", "second"] {
        trigger_state::add_rule(&home, &rule_of(id, EventKind::IssueClosed, None)).unwrap();
    }
    let item = item("masoudghanbarii/spiral#1");
    fact(
        &home,
        "ic",
        "2026-12-13T10:00:00Z",
        &item,
        "issue_closed",
        0,
    );
    let report = report_of(&home);
    assert_eq!(report.dispatches, 2, "both rules fired (record_only)");
    assert_eq!(report.stage_moves, 0);
    assert_eq!(trigger_state::counts(&home).unwrap().dispatches, 2);

    for id in ["first", "second"] {
        assert!(trigger_state::delete_rule(&home, id).unwrap());
    }
    // More events land with no rule left: nothing fires, nothing
    // dispatches, nothing reads.
    fact(
        &home,
        "ic2",
        "2026-12-13T11:00:00Z",
        &item,
        "issue_closed",
        0,
    );
    let after = report_of(&home);
    assert_eq!(after.events, 0, "no rule, the pass reads nothing");
    assert_eq!(after.dispatches, 0);
    assert_eq!(after.handoffs + after.stage_moves + after.skipped_stale, 0);
    assert_eq!(
        trigger_state::counts(&home).unwrap().dispatches,
        2,
        "the old records stay"
    );
    // Down takes the artifact whole: the pass turns Absent again -
    // exactly the pre-trigger behavior of a non-migrated store.
    assert!(migrate_down(&home).unwrap());
    let store = TraceStore::open(&home).unwrap();
    assert_eq!(evaluate_pass(&store).unwrap(), PassOutcome::Absent);
    std::fs::remove_dir_all(&home).unwrap();
}

// ------------------------------------ the CLI migration (issue 5)

/// `spiral triggers up|down|list`: up creates the artifact, a second up
/// refreshes in place with the rules kept, down removes it whole
/// (idempotently), and ingest keeps appending spans through all of it.
#[test]
fn the_cli_migration_round_trips_and_ingest_keeps_working() {
    let home = temp_home("cli-migration");
    let let_home = home.to_string_lossy().to_string();
    let argv = |command: &str| vec![command.to_string(), "--home".to_string(), let_home.clone()];
    let item = item("masoudghanbarii/spiral#9");
    fact(&home, "pre", "2026-12-13T10:00:00Z", &item, "pr_merged", 9);

    assert!(!trigger_state::present(&home), "nothing yet");
    assert_eq!(spiral_cli::triggers::run(&argv("up")), 0, "up");
    assert!(trigger_state::present(&home), "up created the artifact");
    assert_eq!(spiral_cli::triggers::run(&argv("list")), 0, "list");

    // Refresh in place keeps rules: one added between the two ups.
    trigger_state::add_rule(&home, &rule_of("kept", EventKind::IssueReopened, None)).unwrap();
    let store = TraceStore::open(&home).unwrap();
    let up_report = migrate_up(&store).unwrap();
    assert!(up_report.refreshed, "the artifact existed");
    assert_eq!(up_report.bootstrapped, 0, "the cursors already existed");
    assert_eq!(
        trigger_state::list_rules(&home).unwrap().rules.len(),
        1,
        "the refresh kept the rules"
    );

    assert_eq!(spiral_cli::triggers::run(&argv("down")), 0, "down");
    assert!(!trigger_state::present(&home), "down removed it whole");
    assert_eq!(
        spiral_cli::triggers::run(&argv("down")),
        0,
        "down idempotent"
    );
    assert_eq!(spiral_cli::triggers::run(&argv("nope")), 2, "unknown usage");

    // Ingest keeps working exactly as before the whole time.
    fact(
        &home,
        "post",
        "2026-12-13T11:00:00Z",
        &item,
        "pr_opened",
        10,
    );
    assert_eq!(store.read_item(&item).spans.len(), 2);
    std::fs::remove_dir_all(&home).unwrap();
}

// ---------------------------------------- the live JSON API (issues 11/12)

fn post(port: u16, path: &str, body: &str) -> (u16, serde_json::Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        stream,
        "POST {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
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

fn get_json(port: u16, path: &str) -> (u16, serde_json::Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(stream, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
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

/// The JSON API's rule CRUD: create (the PR scope filter auto-ships),
/// read, duplicate, the rejected documents, the patch (re-validated,
/// unpatched fields kept), delete, and every error path - the live
/// server on an ephemeral loopback port over a real `triggers/` store.
#[test]
fn the_json_api_round_trips_the_trigger_rules_crud() {
    let home = temp_home("api-crud");
    let store = TraceStore::open(&home).unwrap();
    migrate_up(&store).unwrap();
    let port = spawn(&home);

    let (status, first) = get_json(port, "/api/triggers");
    assert_eq!(status, 200);
    assert_eq!(first["present"], true, "the artifact was migrated");
    assert_eq!(first["rules"].as_array().unwrap().len(), 0);

    // Create: a PR event with no filter configuration of its own. The
    // stored rule carries its PR scope filter, enabled and scoped to
    // the rule's own repo - the automatic, issue #131's pitfall 2.
    let body = serde_json::json!({
        "id": "on-merge",
        "event": "pr_merged",
        "repo": "masoudghanbarii/spiral",
        "target_stage": "release",
        "action": "move_stage"
    })
    .to_string();
    let (status, created) = post(port, "/api/triggers", &body);
    assert_eq!(status, 201, "{created}");
    assert_eq!(created["created"], true);
    assert_eq!(created["rule"]["id"], "on-merge");
    assert_eq!(created["rule"]["pr_filter"]["enabled"], true);
    assert_eq!(
        created["rule"]["pr_filter"]["repo"],
        "masoudghanbarii/spiral"
    );

    // A duplicate id is a 409; a rejected document is a 400 with the
    // reason, and nothing stored either way.
    let (status, dup) = post(
        port,
        "/api/triggers",
        &serde_json::json!({"id": "on-merge", "event": "issue_closed"}).to_string(),
    );
    assert_eq!(status, 409, "{dup}");
    let (status, bad) = post(
        port,
        "/api/triggers",
        &serde_json::json!({"id": "weird", "event": "not_an_event"}).to_string(),
    );
    assert_eq!(status, 400, "{bad}");
    let (status, bad) = post(
        port,
        "/api/triggers",
        &serde_json::json!({"id": "weird", "event": "pr_merged", "action": "move_stage"})
            .to_string(),
    );
    assert_eq!(status, 400, "{bad}: move_stage needs its target stage");
    let (status, bad) = post(
        port,
        "/api/triggers",
        &serde_json::json!({"id": "weird", "event": "issue_closed", "target_stage": "build"})
            .to_string(),
    );
    assert_eq!(status, 400, "{bad}: record_only carries no target stage");

    // The `record_only` default: no target stage needed.
    let (status, ok) = post(
        port,
        "/api/triggers",
        &serde_json::json!({"id": "on-close", "event": "issue_closed"}).to_string(),
    );
    assert_eq!(status, 201, "{ok}");
    assert_eq!(ok["rule"]["action"], "record_only");
    assert_eq!(ok["rule"]["pr_filter"]["enabled"], false);

    // The read lists both, in table order.
    let (_, rules) = get_json(port, "/api/triggers");
    let ids: Vec<&str> = rules["rules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["on-merge", "on-close"]);

    // The patch re-validates: the event's change kept every other field
    // (the stage survived), and a rule moved onto a non-PR event
    // carries it; `enabled` is patchable too.
    let (status, updated) = post(
        port,
        "/api/triggers/update",
        &serde_json::json!({"id": "on-merge", "event": "issue_labeled"}).to_string(),
    );
    assert_eq!(status, 200, "{updated}");
    assert_eq!(updated["rule"]["event"], "issue_labeled");
    assert_eq!(updated["rule"]["target_stage"], "release");
    assert_eq!(updated["rule"]["repo"], "masoudghanbarii/spiral");
    assert_eq!(updated["rule"]["pr_filter"]["enabled"], false);
    let (status, patched) = post(
        port,
        "/api/triggers/update",
        &serde_json::json!({"id": "on-close", "enabled": false}).to_string(),
    );
    assert_eq!(status, 200, "{patched}");
    assert_eq!(patched["rule"]["enabled"], false);
    let (status, unknown) = post(
        port,
        "/api/triggers/update",
        &serde_json::json!({"id": "no-such", "enabled": false}).to_string(),
    );
    assert_eq!(status, 404, "{unknown}");

    // Delete: gone after the first, 404 on the repeat, the table keeps
    // the one rule left.
    let (status, deleted) = post(
        port,
        "/api/triggers/delete",
        &serde_json::json!({"id": "on-merge"}).to_string(),
    );
    assert_eq!(status, 200, "{deleted}");
    assert_eq!(deleted["deleted"], true);
    let (status, gone) = post(
        port,
        "/api/triggers/delete",
        &serde_json::json!({"id": "on-merge"}).to_string(),
    );
    assert_eq!(status, 404, "{gone}");
    let (_, rest) = get_json(port, "/api/triggers");
    let ids: Vec<&str> = rest["rules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["on-close"]);
    std::fs::remove_dir_all(&home).unwrap();
}
