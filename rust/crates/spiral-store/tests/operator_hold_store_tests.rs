//! Durable operator-hold store tests (issue #5965) - one regression per
//! store-side known pitfall:
//!   - restart with a held item: still held and still listed;
//!   - abrupt SIGKILL right after choice time: record is on disk;
//!   - snooze expiring on an unlisted item: transition emitted and item
//!     re-listed (and never lapses silently before expiry);
//!   - re-opening a held item: attaches to the existing run, never a
//!     second run, and is idempotent on repeat;
//!   - settled-session reaper count budget: exempts held sessions.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::json;
use spiral_core::app::timeline;
use spiral_core::operator_hold::{
    apply_hold_to_view, merge_holds_over_views, HoldKind, OperatorHold, SNOOZE_EXPIRED_KIND,
};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, fold_traced, ItemState, ItemView};
use spiral_store::operator_hold_store::{
    clear_hold, fold_with_hold, reopen_held, set_hold, sweep_snooze_expiry, OperatorHoldStore,
};
use spiral_store::session_cache::SessionCache;
use spiral_store::trace::TraceStore;

fn mk_span(
    item: &ItemRef,
    ts: &str,
    run: Option<u64>,
    kind: &str,
    attrs: serde_json::Value,
) -> Span {
    Span::new(
        span_id("test", &format!("{item}:{ts}:{kind}")),
        ts.to_string(),
        Some(item.clone()),
        run,
        if kind == "run_started" {
            Stage::Run
        } else {
            Stage::Intake
        },
        kind,
        "test",
        "fac0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

fn seed_queued_run(
    home: &Path,
    text: &str,
    run: u64,
) -> Result<(TraceStore, ItemRef), Box<dyn std::error::Error>> {
    let store = TraceStore::open(home)?;
    let item = ItemRef::parse(text)?;
    store.append(&mk_span(
        &item,
        "2026-12-21T00:00:00Z",
        None,
        "queued",
        json!({}),
    ))?;
    store.append(&mk_span(
        &item,
        "2026-12-21T00:00:01Z",
        Some(run),
        "run_started",
        json!({}),
    ))?;
    Ok((store, item))
}

#[test]
fn restart_with_a_held_item_still_lists_it() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let (store, item) = seed_queued_run(home, "o/r#10", 4)?;
    let set_ms = 1_800_000_000_000u64;
    set_hold(
        &store,
        OperatorHold::new(&item.to_string(), HoldKind::Parked, set_ms, None)?,
        Some("waiting on upstream"),
    )?;

    // Simulate a full daemon + app restart: drop every handle and open
    // fresh handles from disk. No shutdown write ran.
    drop(store);
    let fresh_trace = TraceStore::open(home)?;
    let persisted = OperatorHoldStore::load(home)?;
    assert_eq!(persisted.len(), 1);

    // Folded trace alone already carries the mirror span...
    let folded = fold(&fresh_trace.read_item(&item).spans);
    assert_eq!(folded.state, Some(ItemState::Parked));
    // ...and the operator-hold store merge over folded views lists it
    // even for a view cache that missed the span.
    let mut stale_views = vec![ItemView {
        item: Some(item.clone()),
        state: Some(ItemState::Queued),
        ..ItemView::default()
    }];
    let now_ms = set_ms + 1000;
    merge_holds_over_views(&mut stale_views, &persisted, now_ms);
    assert_eq!(stale_views.len(), 1);
    assert_eq!(stale_views[0].state, Some(ItemState::Parked));
    assert_eq!(stale_views[0].hold_kind, Some(HoldKind::Parked));
    assert_eq!(
        stale_views[0].park_note.as_deref(),
        Some("waiting on upstream")
    );

    // A held item with NO trace file at all still merges into the list.
    let orphan = OperatorHold::new("o/r#11", HoldKind::Snoozed, set_ms, Some(set_ms + 60_000))?;
    OperatorHoldStore::open(home)?.set(orphan)?;
    let mut two = Vec::new();
    merge_holds_over_views(&mut two, &OperatorHoldStore::load(home)?, now_ms);
    assert_eq!(two.len(), 2, "both held items listed after restart");
    Ok(())
}

#[test]
fn record_survives_abrupt_sigkill_immediately_after_choice(
) -> Result<(), Box<dyn std::error::Error>> {
    // Child mode: write the record synchronously at choice time and then
    // hang forever until the parent SIGKILLs us - never Drop, never a
    // clean exit, never a shutdown hook.
    if let Ok(home) = std::env::var("SPIRAL_HOLD_KILL_CHILD_HOME") {
        let home_path = Path::new(&home);
        let hold = OperatorHold::new(
            "o/r#77",
            HoldKind::Snoozed,
            1_800_000_100_000,
            Some(1_800_000_700_000),
        )?;
        let store = OperatorHoldStore::open(home_path)?;
        store.set(hold)?;
        println!("HOLD_DURABLE_ON_DISK");
        let _ = std::io::stdout().flush();
        loop {
            std::thread::park();
        }
    }

    let dir = tempfile::tempdir()?;
    let home = dir.path().to_path_buf();
    let exe = std::env::current_exe()?;
    let mut child = Command::new(exe)
        .args([
            "--exact",
            "record_survives_abrupt_sigkill_immediately_after_choice",
            "--nocapture",
        ])
        .env("SPIRAL_HOLD_KILL_CHILD_HOME", &home)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;

    let stdout = child.stdout.take().ok_or("child stdout piped")?;
    let mut reader = BufReader::new(stdout);
    let mut saw_marker = false;
    for _ in 0..10 {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        if line.contains("HOLD_DURABLE_ON_DISK") {
            saw_marker = true;
            break;
        }
    }
    assert!(saw_marker, "child reported durable write before hang");

    // Kill -9 right now, with the child still alive and never shut down.
    child.kill()?;
    let status = child.wait()?;
    assert_eq!(status.signal(), Some(9), "child died by SIGKILL, not exit");

    // Parent re-opens from cold disk: the record is present, exact.
    let loaded = OperatorHoldStore::load(&home)?;
    let rec = loaded.get("o/r#77").ok_or("hold record present")?;
    assert_eq!(rec.kind, HoldKind::Snoozed);
    assert_eq!(rec.set_at_ms, 1_800_000_100_000);
    assert_eq!(rec.expires_at_ms, Some(1_800_000_700_000));

    // Permissions follow ADR-0001 D12 (0700 dir, 0600 file).
    let store_dir = home.join(spiral_store::operator_hold_store::DIR);
    assert_eq!(
        std::fs::metadata(&store_dir)?.permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(store_dir.join("holds.json"))?
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    Ok(())
}

#[test]
fn snooze_expiry_on_unlisted_item_emits_transition_and_relists(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let (store, item) = seed_queued_run(home, "o/r#50", 9)?;
    let set_ms = 1_800_001_000_000u64;
    let exp_ms = set_ms + 60_000;
    set_hold(
        &store,
        OperatorHold::new(&item.to_string(), HoldKind::Snoozed, set_ms, Some(exp_ms))?,
        None,
    )?;

    // The item is UNLISTED in the visible fleet view (e.g. a repo filter
    // or board page excludes it): the visible list holds only another
    // item. The sweep must not read that list to decide what expires.
    let visible_unlisted: Vec<ItemView> = Vec::new();
    assert!(visible_unlisted.is_empty());

    // Before expiry: nothing fires, hold stays active.
    assert!(sweep_snooze_expiry(&store, exp_ms - 1)?.is_empty());
    assert!(OperatorHoldStore::load(home)?
        .get("o/r#50")
        .ok_or("hold present before expiry")?
        .is_active(exp_ms - 1));

    // At expiry while still unlisted: transition span emitted, hold
    // cleared, item re-listed as Queued and visible in merge.
    let outcomes = sweep_snooze_expiry(&store, exp_ms)?;
    assert_eq!(outcomes.len(), 1);
    let outcome = &outcomes[0];
    assert_eq!(outcome.state, Some(ItemState::Queued));
    assert_eq!(outcome.runs, vec![9], "expiry reuses existing run 9");
    let tr = outcome.transition.as_ref().ok_or("transition present")?;
    assert_eq!(tr.from, Some(ItemState::Parked));
    assert_eq!(tr.to, Some(ItemState::Queued));

    let spans = TraceStore::open(home)?.read_item(&item).spans;
    let mut traced = Vec::new();
    fold_traced(&spans, Some(&mut traced));
    assert!(
        traced
            .iter()
            .any(|t| tr.span_id == t.span_id && t.to == Some(ItemState::Queued)),
        "fold_traced transition matches emitted transition"
    );
    assert!(
        timeline(&spans)
            .iter()
            .flat_map(|g| g.rows.iter())
            .any(|row| row.kind == SNOOZE_EXPIRED_KIND
                && row.summary == "snooze expired · back in queue"),
        "expiry transition visible in item timeline"
    );
    assert!(
        !OperatorHoldStore::load(home)?.contains_key("o/r#50"),
        "expired hold record removed"
    );

    // Re-listed in the merged fleet view with no hold badge.
    let mut merged = vec![fold(&spans)];
    merge_holds_over_views(&mut merged, &OperatorHoldStore::load(home)?, exp_ms + 1);
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].state, Some(ItemState::Queued));
    assert_eq!(merged[0].hold_kind, None);

    // Idempotent second sweep: nothing new appended or emitted.
    let count_after = spans.len();
    assert!(sweep_snooze_expiry(&store, exp_ms + 10_000)?.is_empty());
    assert_eq!(
        TraceStore::open(home)?.read_item(&item).spans.len(),
        count_after
    );
    Ok(())
}

#[test]
fn snooze_with_no_trace_at_all_still_transitions_and_lists(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let store = TraceStore::open(home)?;
    let set_ms = 1_800_002_000_000u64;
    let exp_ms = set_ms + 5_000;
    let hold = OperatorHold::new("o/r#51", HoldKind::Snoozed, set_ms, Some(exp_ms))?;
    OperatorHoldStore::open(home)?.set(hold)?;
    assert!(store.list_items()?.is_empty(), "item had no trace");

    let outcomes = sweep_snooze_expiry(&store, exp_ms + 1)?;
    assert_eq!(outcomes.len(), 1);
    let item = ItemRef::parse("o/r#51")?;
    let spans = TraceStore::open(home)?.read_item(&item).spans;
    assert_eq!(spans.len(), 1);
    assert_eq!(fold(&spans).state, Some(ItemState::Queued));
    assert!(OperatorHoldStore::load(home)?.is_empty());
    Ok(())
}

#[test]
fn reopen_held_item_reuses_existing_run_and_starts_no_second_run(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let (store, item) = seed_queued_run(home, "o/r#60", 5)?;
    let set_ms = 1_800_003_000_000u64;
    set_hold(
        &store,
        OperatorHold::new(&item.to_string(), HoldKind::Parked, set_ms, None)?,
        None,
    )?;

    let first = reopen_held(&store, &item, set_ms + 1_000)?;
    assert_eq!(first.run, Some(5), "attaches to existing run 5");
    assert_eq!(first.runs, vec![5], "only one run exists after re-open");
    assert_eq!(first.state, Some(ItemState::Queued));
    assert!(first.changed);

    let after_first = store.read_item(&item).spans;
    assert_eq!(
        after_first
            .iter()
            .filter(|s| s.kind == "run_started")
            .count(),
        1,
        "no second run_started span was written"
    );
    assert_eq!(fold(&after_first).runs, vec![5]);

    // A second re-open is idempotent: no span appended, still one run.
    let second = reopen_held(&store, &item, set_ms + 2_000)?;
    assert!(!second.changed);
    assert!(second.span_id.is_none());
    assert_eq!(second.runs, vec![5]);
    assert_eq!(store.read_item(&item).spans.len(), after_first.len());

    // clear_hold on a non-held item is also a clean no-op.
    let third = clear_hold(&store, &item, set_ms + 3_000)?;
    assert!(!third.changed);
    assert_eq!(store.read_item(&item).spans.len(), after_first.len());
    Ok(())
}

#[test]
fn session_cache_reaper_budget_never_evicts_held_sessions() -> Result<(), Box<dyn std::error::Error>>
{
    let cache = SessionCache::new();
    let sessions = ["s-held-park", "s-free-1", "s-held-snooze", "s-free-2"];
    for (idx, s) in sessions.iter().enumerate() {
        cache.insert(s, "v1", &format!("item-{idx}"), 0, ItemView::default());
    }
    let mut exempt = BTreeSet::new();
    exempt.insert("s-held-park".to_string());
    exempt.insert("s-held-snooze".to_string());

    // Budget 2 of 4 settled sessions: the 2 non-exempt ones go, the held
    // ones survive and did not consume budget.
    let evicted = cache.reap_settled_exempt(&sessions.map(str::to_string), 2, &exempt);
    assert_eq!(evicted, 2);
    assert!(cache.get("s-held-park", "v1", "item-0").is_some());
    assert!(cache.get("s-held-snooze", "v1", "item-2").is_some());
    assert!(cache.get("s-free-1", "v1", "item-1").is_none());
    assert!(cache.get("s-free-2", "v1", "item-3").is_none());

    // Even with an unbounded budget, held sessions still survive.
    assert_eq!(
        cache.reap_settled_exempt(&sessions.map(str::to_string), 100, &exempt),
        0
    );
    assert!(cache.get("s-held-park", "v1", "item-0").is_some());

    // Once holds clear (empty exempt set), normal reaping resumes.
    assert_eq!(
        cache.reap_settled_exempt(&sessions.map(str::to_string), 100, &BTreeSet::new()),
        2
    );
    assert!(cache.get("s-held-park", "v1", "item-0").is_none());
    Ok(())
}

#[test]
fn fold_with_hold_helper_matches_overlay() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let (store, item) = seed_queued_run(dir.path(), "o/r#90", 2)?;
    let now_ms = 1_800_010_000_000u64;
    let hold = OperatorHold::new(
        &item.to_string(),
        HoldKind::Snoozed,
        now_ms,
        Some(now_ms + 50),
    )?;
    let spans = store.read_item(&item).spans;
    let mut manual = fold(&spans);
    apply_hold_to_view(&mut manual, &hold, now_ms);
    assert_eq!(fold_with_hold(&spans, Some(&hold), now_ms), manual);
    Ok(())
}
