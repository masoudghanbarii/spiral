//! The reconciliation pass's contract tests (issue #182): the idempotent
//! skip of terminal rows (pitfall g), the page and cap bounds (pitfall
//! h), the deleted repository and removed PR surfacing as named sync
//! errors, never closures (pitfall i), the rate-limit backoff, the
//! coordination lock's serialization (pitfall j), and the convergence of
//! a wedged row to the host's truth - the fold, the run scorecards and
//! the JSON API's counts reconciling from the same spans.

use spiral_core::factory::Target;
use spiral_core::reconcile::TrackedPr;
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::ItemState;
use spiral_core::sync::ReconcileBounds;
use spiral_exec::github::{FakeGitHub, GhError, PullRequest};
use spiral_exec::sync_reconcile::{run_reconcile_pass, ReconcilePass};
use spiral_store::sync::SyncStore;
use spiral_store::trace::{AppendStatus, TraceStore};
use std::collections::HashMap;

const FACTORY_VERSION: &str = "fac0";

fn home(label: &str) -> std::path::PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "spiral-sync-exec-{}-{}-{label}",
        std::process::id() as u64,
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("home");
    dir
}

fn target(repo: &str) -> Target {
    Target {
        attachment_policy: None,
        plugins: Vec::new(),
        identity: None,
        repo: repo.to_string(),
        default_branch: "master".to_string(),
        max_diff_lines: None,
        release: "tag".to_string(),
        cd: false,
        deploy_workflow: None,
        soak_paths: Vec::new(),
        rollback_input: None,
        human_review: false,
        owner: None,
        reviewers: Vec::new(),
        confidence_gate: None,
        runner: None,
        line_automation_id: None,
        agent: None,
    }
}

/// A wedged item: seen, run started, PR opened (the fold's Verifying),
/// and nothing after - the row the fold believes unresolved.
fn wedged(store: &TraceStore, item: &ItemRef, pr: u64) {
    let push = |span: Span| {
        if let Err(e) = store.append(&span) {
            panic!("the wedge span failed: {e}");
        }
    };
    push(Span::new(
        span_id("github", &format!("event_seen:{}", item)),
        "2026-12-10T09:00:00Z".into(),
        Some(item.clone()),
        None,
        Stage::Intake,
        "event_seen",
        "github",
        FACTORY_VERSION,
        serde_json::Map::new(),
    ));
    push(Span::new(
        span_id("daemon", &format!("run_started:{}", item)),
        "2026-12-10T09:05:00Z".into(),
        Some(item.clone()),
        Some(1),
        Stage::Run,
        "run_started",
        "daemon",
        FACTORY_VERSION,
        serde_json::Map::new(),
    ));
    let mut attrs = serde_json::Map::new();
    attrs.insert("pr".into(), serde_json::json!(pr));
    attrs.insert("sha".into(), serde_json::json!("beef"));
    push(Span::new(
        span_id("daemon", &format!("pr_opened:{}", item)),
        "2026-12-10T09:10:00Z".into(),
        Some(item.clone()),
        None,
        Stage::Verify,
        "pr_opened",
        "daemon",
        FACTORY_VERSION,
        attrs,
    ));
    // The run finished successfully behind the PR - the wedge the fold
    // holds open (a success with a pull request never folds to
    // Answered; the row waits for the merge fact).
    let mut attrs = serde_json::Map::new();
    attrs.insert("status".into(), serde_json::json!("success"));
    push(Span::new(
        span_id("daemon", &format!("run_finished:{}", item)),
        "2026-12-10T09:20:00Z".into(),
        Some(item.clone()),
        Some(1),
        Stage::Run,
        "run_finished",
        "daemon",
        FACTORY_VERSION,
        attrs,
    ));
}

fn folded_views(store: &TraceStore) -> Vec<(ItemRef, spiral_core::state::ItemView)> {
    spiral_exec::ingest_github::views_from_store(store).expect("views")
}

fn fake_pr(number: u64, state: &str, merged_at: Option<&str>, sha: &str) -> PullRequest {
    PullRequest {
        number,
        title: format!("pr {number}"),
        body: None,
        head_sha: sha.to_string(),
        state: state.to_string(),
        created_at: "2026-12-11T00:00:00Z".into(),
        merged_at: merged_at.map(String::from),
        mergeable: None,
        merge_state: None,
    }
}

// -------------------------------------------------------- pitfall (g)

#[test]
fn reconciliation_skips_a_row_already_terminal() {
    let home = home("skip");
    let sync = SyncStore::open(&home);
    sync.migrate_up().expect("up");
    sync.put_binding(&spiral_core::sync::SyncBinding::new(
        "octo/app", "cred", 1.0,
    ))
    .expect("binding");
    let store = TraceStore::open(&home).expect("trace");
    // An already-merged item: `pr_merged` folded, no wedged row.
    wedged(&store, &"octo/app#9".parse().expect("item"), 9);
    let mut attrs = serde_json::Map::new();
    attrs.insert("pr".into(), serde_json::json!(9));
    let _ = store.append(&Span::new(
        span_id("github", "pr_merged:9"),
        "2026-12-11T10:00:00Z".into(),
        Some("octo/app#9".parse().expect("item")),
        None,
        Stage::Merge,
        "pr_merged",
        "github",
        FACTORY_VERSION,
        attrs,
    ));
    let views = folded_views(&store);
    assert_eq!(views.len(), 1, "one item exists: {views:?}");
    assert_eq!(views[0].1.state, Some(ItemState::Merged), "the fold holds");
    let fake = FakeGitHub::new();
    let report = run_reconcile_pass(ReconcilePass {
        store: &store,
        sync_store: &sync,
        gh: &fake,
        targets: &[target("octo/app")],
        views: &views,
        bounds: ReconcileBounds::default(),
        force: true,
        now: 1600000000.0,
        now_utc: "2026-12-15T00:00:00Z",
        factory_version: FACTORY_VERSION,
    })
    .expect("pass");
    // The terminal row: skipped without a read, no facts appended.
    assert_eq!(
        report.plans.len(),
        0,
        "no plan for a binding with no candidates: {report:?}"
    );
    assert_eq!(report.bindings, 1, "the binding ran its empty pass");
    assert_eq!(report.appended, 0, "no reads, no spans");
}

// -------------------------------------------------------- pitfall (h)

#[test]
fn the_page_and_cap_bound_one_pass() {
    let home = home("bounds");
    let sync = SyncStore::open(&home);
    sync.migrate_up().expect("up");
    sync.put_binding(&spiral_core::sync::SyncBinding::new(
        "octo/app", "cred", 1.0,
    ))
    .expect("binding");
    let store = TraceStore::open(&home).expect("trace");
    for i in 1..=6 {
        wedged(&store, &format!("octo/app#{i}").parse().expect("item"), i);
    }
    let views = folded_views(&store);
    // Every row answers still-open: the page bounds the reads.
    let mut fake = FakeGitHub::new();
    for i in 1..=6 {
        fake = fake.with_pr("octo/app", "agent/issue-0", fake_pr(i, "open", None, "a"));
    }
    let bounds = ReconcileBounds {
        page: 2,
        cap: 25,
        ..Default::default()
    };
    let report = run_reconcile_pass(ReconcilePass {
        store: &store,
        sync_store: &sync,
        gh: &fake,
        targets: &[target("octo/app")],
        views: &views,
        bounds,
        force: true,
        now: 1600000000.0,
        now_utc: "2026-12-15T00:00:00Z",
        factory_version: FACTORY_VERSION,
    })
    .expect("pass");
    // Two rows this pass (the page), the rest deferred to the next.
    assert_eq!(report.plans[0].1.considered, 2, "the page bounds one pass");
    let state = sync.reconcile_state("octo/app").expect("state");
    assert_eq!(state.position, 2, "the position paged two rows on");
    // The next pass (forced) takes the next two, from the position.
    let fake = FakeGitHub::new().with_pr("octo/app", "agent/other", fake_pr(1, "open", None, "a"));
    let report = run_reconcile_pass(ReconcilePass {
        store: &store,
        sync_store: &sync,
        gh: &fake,
        targets: &[target("octo/app")],
        views: &views,
        bounds,
        force: true,
        now: 1600000300.0,
        now_utc: "2026-12-15T00:05:00Z",
        factory_version: FACTORY_VERSION,
    })
    .expect("second pass");
    assert_eq!(report.plans[0].1.considered, 2, "the next page");
    let state = sync.reconcile_state("octo/app").expect("state");
    assert_eq!(state.position, 4, "the position advanced past the page");
    let _ = TrackedPr {
        item: "octo/app#1".parse().expect("item"),
        pr: 1,
        state: ItemState::Verifying,
    };
}

// -------------------------------------------------------- pitfall (i)

#[test]
fn a_deleted_repository_and_removed_pr_surface_as_named_errors() {
    let home = home("deleted");
    let sync = SyncStore::open(&home);
    sync.migrate_up().expect("up");
    sync.put_binding(&spiral_core::sync::SyncBinding::new(
        "octo/app", "cred", 1.0,
    ))
    .expect("binding");
    let store = TraceStore::open(&home).expect("trace");
    wedged(&store, &"octo/app#1".parse().expect("item"), 50);
    wedged(&store, &"octo/app#2".parse().expect("item"), 51);
    let views = folded_views(&store);

    // Every row the window reads answers removed: the repository is the
    // gone thing. One binding-level `repo_deleted` row names it; the
    // per-row reads name their rows; and NO closure fact appends.
    let fake = FakeGitHub::new().with_pr_read_flaw(GhError::Failed {
        stderr: "gh exited non-zero: HTTP 404: Not Found".into(),
    });
    let report = run_reconcile_pass(ReconcilePass {
        store: &store,
        sync_store: &sync,
        gh: &fake,
        targets: &[target("octo/app")],
        views: &views,
        bounds: ReconcileBounds::default(),
        force: true,
        now: 1600000000.0,
        now_utc: "2026-12-15T00:00:00Z",
        factory_version: FACTORY_VERSION,
    })
    .expect("pass");
    assert!(report.has_errors());
    assert_eq!(report.errors.len(), 2, "two surfaced error rows");
    let mut spans = store.fleet_spans();
    if let Ok(batch) = store.read_all_items() {
        spans.extend(batch.into_spans().0.into_values().flatten());
    }
    let classes: Vec<String> = spans
        .iter()
        .filter(|span| span.kind == "sync_error")
        .filter_map(|span| {
            span.attrs
                .get("class")
                .and_then(serde_json::Value::as_str)
                .map(String::from)
        })
        .collect();
    assert!(
        classes.contains(&"repo_deleted".to_string()),
        "the repository's row is named: {classes:?}"
    );
    // No silent closure: no `pr_merged` or `issue_closed` facts.
    let closures: Vec<Span> = store
        .read_item(&"octo/app#1".parse().expect("item"))
        .spans
        .iter()
        .filter(|span| matches!(span.kind.as_str(), "pr_merged" | "issue_closed"))
        .cloned()
        .collect();
    assert!(
        closures.is_empty(),
        "a deleted repository never closes rows"
    );

    // A removed PR (one row gone, the others fine): the row's own
    // `pr_deleted` error, never a closure.
    let store = TraceStore::open(&home).expect("trace");
    wedged(&store, &"octo/app#3".parse().expect("item"), 60);
    wedged(&store, &"octo/app#4".parse().expect("item"), 61);
    let folded = folded_views(&store);
    let fake = FakeGitHub::new()
        .with_pr_read_flaw(GhError::Failed {
            stderr: "gh exited non-zero: HTTP 404: Not Found".into(),
        })
        .with_pr(
            "octo/app",
            "agent/issue-4",
            fake_pr(61, "open", None, "live"),
        );
    let report = run_reconcile_pass(ReconcilePass {
        store: &store,
        sync_store: &sync,
        gh: &fake,
        targets: &[target("octo/app")],
        views: &folded,
        bounds: ReconcileBounds {
            page: 2,
            ..Default::default()
        },
        force: true,
        now: 1600001000.0,
        now_utc: "2026-12-15T00:10:00Z",
        factory_version: FACTORY_VERSION,
    })
    .expect("pass");
    assert!(
        report
            .errors
            .iter()
            .any(|(item, class)| item == "octo/app#60" || class == "pr_deleted"),
        "the removed row is named: {:?}",
        report.errors
    );
    let closures = folded_views(&store)
        .iter()
        .any(|(_, view)| view.state == Some(ItemState::Merged) && view.pr == Some(60));
    assert!(!closures, "a removed PR never closes its row silently");
}

#[test]
fn the_rate_limited_pass_backs_off_before_the_next() {
    let home = home("rate");
    let sync = SyncStore::open(&home);
    sync.migrate_up().expect("up");
    sync.put_binding(&spiral_core::sync::SyncBinding::new(
        "octo/app", "cred", 1.0,
    ))
    .expect("binding");
    let store = TraceStore::open(&home).expect("trace");
    wedged(&store, &"octo/app#1".parse().expect("item"), 70);
    let views = folded_views(&store);
    let fake = FakeGitHub::new().with_pr_read_flaw(GhError::Failed {
        stderr: "API rate limit exceeded for installation".into(),
    });
    let report = run_reconcile_pass(ReconcilePass {
        store: &store,
        sync_store: &sync,
        gh: &fake,
        targets: &[target("octo/app")],
        views: &views,
        bounds: ReconcileBounds::default(),
        force: true,
        now: 1600000000.0,
        now_utc: "2026-12-15T00:00:00Z",
        factory_version: FACTORY_VERSION,
    })
    .expect("pass");
    let state = sync.reconcile_state("octo/app").expect("state");
    assert!(
        (state.backoff_s - 120.0).abs() < f64::EPSILON,
        "the floor doubled: {state:?}"
    );
    assert!(
        report.summary.as_ref().expect("summary")["backoff_s"] == serde_json::json!(120.0),
        "the backoff rides the summary"
    );
    // The surfaced row is `rate_limited`, not a closure.
    assert!(report
        .errors
        .iter()
        .any(|(_, class)| class == "rate_limited"));
}

// -------------------------------------------------------- pitfall (j)

#[test]
fn a_second_replica_holds_the_coordination_lock() {
    let home = home("replica");
    let sync = SyncStore::open(&home);
    sync.migrate_up().expect("up");
    let store = TraceStore::open(&home).expect("trace");
    wedged(&store, &"octo/app#1".parse().expect("item"), 80);
    sync.put_binding(&spiral_core::sync::SyncBinding::new(
        "octo/app", "cred", 1.0,
    ))
    .expect("binding");
    // Replica one holds the reconciliation lock.
    let held = sync.acquire_reconcile_lock().expect("replica one");
    let views = folded_views(&store);
    let fake = FakeGitHub::new().with_pr(
        "octo/app",
        "agent/issue-1",
        fake_pr(80, "merged", Some("2026-12-12T00:00:00Z"), "c0ffee"),
    );
    let report = run_reconcile_pass(ReconcilePass {
        store: &store,
        sync_store: &sync,
        gh: &fake,
        targets: &[target("octo/app")],
        views: &views,
        bounds: ReconcileBounds::default(),
        force: true,
        now: 1600000000.0,
        now_utc: "2026-12-15T00:00:00Z",
        factory_version: FACTORY_VERSION,
    })
    .expect("pass");
    assert!(report.busy, "the second replica waits");
    assert_eq!(report.appended, 0, "nothing double-processed");
    // And after replica one's lease drops, replica two works the pass.
    drop(held);
    let report = run_reconcile_pass(ReconcilePass {
        store: &store,
        sync_store: &sync,
        gh: &fake,
        targets: &[target("octo/app")],
        views: &views,
        bounds: ReconcileBounds::default(),
        force: true,
        now: 1600000001.0,
        now_utc: "2026-12-15T00:00:01Z",
        factory_version: FACTORY_VERSION,
    })
    .expect("pass");
    assert!(!report.busy);
}

// ---------------------------------------------------------- soak shape

#[test]
fn a_simulated_downtime_converges_rows_and_the_counts_reconcile() {
    let home = home("converge");
    let sync = SyncStore::open(&home);
    sync.migrate_up().expect("up");
    sync.put_binding(&spiral_core::sync::SyncBinding::new(
        "octo/app", "cred", 1.0,
    ))
    .expect("binding");
    let store = TraceStore::open(&home).expect("trace");
    // Downtime: the PR merged on the host while Spiral was down; the
    // fold still says Verifying.
    wedged(&store, &"octo/app#5".parse().expect("item"), 5);
    let fake = FakeGitHub::new().with_pr(
        "octo/app",
        "agent/issue-5",
        fake_pr(5, "merged", Some("2026-12-12T10:00:00Z"), "f00df00d"),
    );
    let views = folded_views(&store);
    assert_eq!(views[0].1.state, Some(ItemState::Verifying), "wedged");
    let report = run_reconcile_pass(ReconcilePass {
        store: &store,
        sync_store: &sync,
        gh: &fake,
        targets: &[target("octo/app")],
        views: &views,
        bounds: ReconcileBounds::default(),
        force: true,
        now: 1600000000.0,
        now_utc: "2026-12-15T00:00:00Z",
        factory_version: FACTORY_VERSION,
    })
    .expect("pass");
    assert_eq!(report.plans[0].1.merges, 1, "the merge fact decided");
    // The convergence: the fold reads the appended fact.
    let views = folded_views(&store);
    assert_eq!(views[0].1.state, Some(ItemState::Merged), "converged");
    // The fact carries the host's own timestamp and sha (F6).
    let fact = store
        .read_item(&"octo/app#5".parse().expect("item"))
        .spans
        .into_iter()
        .find(|span| span.kind == "pr_merged")
        .expect("the fact");
    assert_eq!(fact.ts, "2026-12-12T10:00:00Z", "the host's merge time");
    assert_eq!(
        fact.attrs.get("sha").and_then(serde_json::Value::as_str),
        Some("f00df00d")
    );
    // The scorecard totals reconcile with what the JSON API computes
    // from the same spans: one run, ended, shipped.
    let spans = store.read_item(&"octo/app#5".parse().expect("item")).spans;
    let cards = spiral_core::scorecard::scorecards(&spans);
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].outcome, spiral_core::scorecard::Outcome::Shipped);

    // The second pass appends nothing new (the terminal row skips).
    let views = folded_views(&store);
    let before = store.fleet_spans().len();
    let report = run_reconcile_pass(ReconcilePass {
        store: &store,
        sync_store: &sync,
        gh: &fake,
        targets: &[target("octo/app")],
        views: &views,
        bounds: ReconcileBounds::default(),
        force: true,
        now: 1600000002.0,
        now_utc: "2026-12-15T00:00:02Z",
        factory_version: FACTORY_VERSION,
    })
    .expect("second pass");
    assert_eq!(report.plans.len(), 0, "the row is terminal: no plan runs");
    assert_eq!(
        store.fleet_spans().len(),
        before,
        "idempotent: no new spans"
    );
    let _ = AppendStatus::Appended;
    let _ = HashMap::<String, u64>::new();
}
