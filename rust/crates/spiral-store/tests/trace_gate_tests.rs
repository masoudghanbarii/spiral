//! Regression tests for issue #3370 in `spiral-store`: span-append
//! credential scrubbing (per-run scrubbers in `TraceStore`) and the
//! durable run slot registry (`claim`, `recover_stale`, `confirm_stop`,
//! `request_stop` / `acknowledge_stop`).

use spiral_core::serde_json::{json, Value};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::run_registry::{RunRegistry, RunState};
use spiral_store::trace::TraceStore;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

static SERIAL: AtomicUsize = AtomicUsize::new(1);

struct TempHome(PathBuf);

impl TempHome {
    fn new(tag: &str) -> Self {
        let n = SERIAL.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "spiral-3370-store-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        if let Err(e) = fs::create_dir_all(&dir) {
            panic!("temp dir create failed: {e}");
        }
        Self(dir)
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn span_with_output(item: &ItemRef, n: u64, text: &str) -> Span {
    let mut attrs = serde_json::Map::new();
    attrs.insert("output".into(), json!(text));
    Span::new(
        span_id("test-scrub", &format!("span-{n}-{text}")),
        format!("2027-01-02T01:00:{n:02}Z"),
        Some(item.clone()),
        Some(7),
        Stage::Build,
        "agent_output",
        "daemon",
        "factory",
        attrs,
    )
}

#[test]
fn trace_store_appends_scrubbed_spans_with_no_raw_secrets() -> Result<(), Box<dyn std::error::Error>>
{
    let home = TempHome::new("span-scrub");
    let store = TraceStore::open(&home.0)?;
    let item = ItemRef::parse("acme/app#11")?;
    let secret = "sk-ABCDEFGHIJKLMNOPQRSTUVWXYZ123456";
    store.append(&span_with_output(
        &item,
        1,
        &format!("connecting postgres://bob:topsecret99@db.example.com:5432/db with {secret}"),
    ))?;

    let raw = fs::read_to_string(store.item_file_path(&item))?;
    assert!(!raw.contains(secret), "raw secret leaked to JSONL: {raw}");
    assert!(
        !raw.contains("topsecret99"),
        "db password leaked to JSONL: {raw}"
    );
    assert!(
        raw.contains("[REDACTED]"),
        "redaction marker missing: {raw}"
    );

    let read_back = store.read_item(&item);
    assert_eq!(read_back.spans.len(), 1);
    let out = read_back.spans[0].attrs["output"]
        .as_str()
        .ok_or("expected string")?;
    assert!(out.contains("[REDACTED]"));

    Ok(())
}

#[test]
fn secret_split_across_two_span_appends_never_lands_in_jsonl(
) -> Result<(), Box<dyn std::error::Error>> {
    let home = TempHome::new("span-split");
    let store = TraceStore::open(&home.0)?;
    let item = ItemRef::parse("acme/app#12")?;
    // 31-char key split into two output chunks in two separate spans.
    let part1 = "sk-aaaaaaaaaa";
    let part2 = "bbbbbbbbbbbbbbbbbb";
    store.append(&span_with_output(&item, 1, part1))?;
    store.append(&span_with_output(&item, 2, part2))?;

    let raw = fs::read_to_string(store.item_file_path(&item))?;
    let full = format!("{part1}{part2}");
    assert!(!raw.contains(&full));
    assert!(
        !raw.contains(part2),
        "second half of split secret must be redacted, got: {raw}"
    );
    assert!(raw.contains("[REDACTED]"));

    Ok(())
}

#[test]
fn run_slot_claim_is_atomic_across_concurrent_callers() -> Result<(), Box<dyn std::error::Error>> {
    let home = TempHome::new("cas");
    let registry = Arc::new(RunRegistry::open(&home.0)?);
    let barrier = Arc::new(Barrier::new(8));
    let mut threads = Vec::new();
    for i in 0..8 {
        let reg = Arc::clone(&registry);
        let bar = Arc::clone(&barrier);
        threads.push(std::thread::spawn(move || {
            bar.wait();
            reg.claim("acme/app#1", &format!("run-{i}"), Some(1000 + i), 10.0)
        }));
    }
    let mut wins = 0;
    for t in threads {
        match t.join().map_err(|_| "thread join failed")?? {
            Ok(_) => wins += 1,
            Err(existing) => assert_eq!(existing.work_item, "acme/app#1"),
        }
    }
    assert_eq!(wins, 1, "exactly one concurrent claim must win");

    Ok(())
}

#[test]
fn prior_session_entry_blocks_new_claim_until_confirm_stop(
) -> Result<(), Box<dyn std::error::Error>> {
    let home = TempHome::new("stale");
    // Simulate a daemon writing its slot to disk and dying (pid not alive).
    {
        let r1 = RunRegistry::open(&home.0)?;
        r1.claim("acme/app#2", "old-run", Some(999_999), 100.0)
            .map_err(|e| std::io::Error::other(format!("claim io error: {e:?}")))?
            .map_err(|e| format!("claim blocked by existing entry {e:?}"))?;
    }
    // New daemon session opens the persisted registry.
    let r2 = RunRegistry::open(&home.0)?;
    let stale = r2.recover_stale(|_| false, 200.0);
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].state, RunState::Stale);
    assert!(stale[0].stale);

    // New start is rejected and handed the existing entry's status.
    let blocked = r2.claim("acme/app#2", "new-run", Some(1234), 201.0)?;
    let existing = blocked.expect_err("stale run must block a new claim");
    assert_eq!(existing.run_id, "old-run");
    assert!(existing.stale);

    // Operator confirm-stop clears the stale entry and unblocks the item.
    assert!(r2.confirm_stop("acme/app#2")?);
    let after = r2.claim("acme/app#2", "new-run", Some(1234), 202.0)?;
    assert!(after.is_ok(), "claim must succeed after confirm-stop");

    Ok(())
}

#[test]
fn unacknowledged_stop_keeps_run_visible_with_stop_pending(
) -> Result<(), Box<dyn std::error::Error>> {
    let home = TempHome::new("stoppending");
    let r = RunRegistry::open(&home.0)?;
    r.claim("acme/app#3", "run-3", Some(4321), 1.0)
        .map_err(|e| std::io::Error::other(format!("claim io error: {e:?}")))?
        .map_err(|e| format!("claim blocked by existing entry {e:?}"))?;

    let pending = r
        .request_stop("acme/app#3", 2.0)
        .map_err(|e| format!("io error: {e}"))?
        .ok_or("expected run entry")?;
    assert!(pending.stop_pending);
    assert!(pending.stop_requested);
    assert_eq!(pending.state, RunState::StopPending);

    // Still visible in fleet list and still blocks a fresh start.
    let visible = r.list();
    assert_eq!(visible.len(), 1);
    assert!(visible[0].stop_pending);
    assert!(r.claim("acme/app#3", "run-4", None, 3.0)?.is_err());
    // Serialization carries `stop-pending` indicator and boolean flag.
    let j: Value = pending.to_json();
    assert_eq!(j["status"], "stop-pending");
    assert_eq!(j["stop_pending"], true);

    // Without acknowledgement it remains pending; acknowledgement moves it to stopped.
    assert_eq!(
        r.get("acme/app#3").ok_or("missing run entry")?.state,
        RunState::StopPending
    );
    let acked = r
        .acknowledge_stop("acme/app#3", 4.0)
        .map_err(|e| format!("io error: {e}"))?
        .ok_or("expected run entry")?;
    assert_eq!(acked.state, RunState::Stopped);
    assert!(!acked.stop_pending);

    Ok(())
}
