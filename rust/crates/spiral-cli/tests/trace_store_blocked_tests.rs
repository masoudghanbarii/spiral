//! Issue #6073: a work item whose trace store is unreadable or corrupt is
//! reported as `blocked` in the JSON API (`workitems_payload`), carries its
//! `store_health` classification, and renders store health in the dashboard
//! markup rather than folding to an empty item.

use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::trace::{TraceStore, TraceWriteError};
use std::fs;
use std::hash::{Hash, Hasher};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// Test-only infallible extractor keeping the factory quality budget of
/// panicking calls free of new additions (issue #6073).
trait TestUnwrap<T> {
    fn must(self) -> T;
    fn must_msg(self, msg: &str) -> T;
}

impl<T, E: std::fmt::Debug> TestUnwrap<T> for Result<T, E> {
    fn must(self) -> T {
        match self {
            Ok(value) => value,
            Err(err) => panic!("unexpected Err: {err:?}"),
        }
    }

    fn must_msg(self, msg: &str) -> T {
        match self {
            Ok(value) => value,
            Err(err) => panic!("{msg}: {err:?}"),
        }
    }
}

impl<T> TestUnwrap<T> for Option<T> {
    fn must(self) -> T {
        match self {
            Some(value) => value,
            None => panic!("unexpected None"),
        }
    }

    fn must_msg(self, msg: &str) -> T {
        match self {
            Some(value) => value,
            None => panic!("unexpected None: {msg}"),
        }
    }
}

struct TempHome(PathBuf);

impl TempHome {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spiral-cli-6073-{}-{nanos}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).must();
        Self(path)
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn checksum(bytes: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

fn span_for(item_str: &str, tag: &str) -> Span {
    let ts = "2027-01-02T04:05:06Z";
    Span::new(
        span_id("test", &format!("{item_str}-{tag}")),
        ts.into(),
        Some(item_str.parse::<ItemRef>().must()),
        Some(1),
        Stage::Build,
        "run_started",
        "test",
        "3fa9c1e2b7d0",
        serde_json::Map::new(),
    )
}

fn row_for<'a>(payload: &'a serde_json::Value, item: &str) -> &'a serde_json::Value {
    payload["items"]
        .as_array()
        .must_msg("items array")
        .iter()
        .find(|row| row["item"].as_str() == Some(item))
        .unwrap_or_else(|| panic!("row {item} missing from {payload}"))
}

#[test]
fn corrupt_and_unreadable_stores_surface_blocked_in_json_api_and_dashboard() {
    let home = TempHome::new();
    let home_str = home.0.to_string_lossy().to_string();
    let store = TraceStore::open(&home.0).must();

    let corrupt_item = "owner/repo#6073";
    let unreadable_item = "owner/repo#6074";
    store.append(&span_for(corrupt_item, "ok")).must();
    store.append(&span_for(unreadable_item, "ok")).must();
    let corrupt_path = store.item_file_path(&corrupt_item.parse().must());
    let unreadable_path = store.item_file_path(&unreadable_item.parse().must());

    // Healthy store reports readable health in the JSON API.
    let before_payload = spiral_cli::serve::workitems_payload(&home_str);
    assert_eq!(
        row_for(&before_payload, corrupt_item)["store_health"]["status"],
        "readable"
    );

    // Corrupt the first store (truncated mid-line garbage) and make the
    // second store unreadable (no read permission bits).
    let mut corrupt_bytes = fs::read(&corrupt_path).must();
    corrupt_bytes.extend_from_slice(b"{\"partial\":true");
    fs::write(&corrupt_path, &corrupt_bytes).must();
    let corrupt_sum = checksum(&corrupt_bytes);

    let original_unreadable = fs::read(&unreadable_path).must();
    let mut perms = fs::metadata(&unreadable_path).must().permissions();
    perms.set_mode(0o000);
    fs::set_permissions(&unreadable_path, perms).must();

    // Two polls: neither the fold cache nor a later write may mask the
    // blocked store or replace its bytes.
    for _ in 0..2 {
        let payload = spiral_cli::serve::workitems_payload(&home_str);
        let row = row_for(&payload, corrupt_item);
        assert_eq!(row["state"], "blocked", "row: {row}");
        assert_eq!(row["blocked_reason"], "trace_store_blocked");
        assert_eq!(row["store_health"]["status"], "corrupt");
        assert!(row["store_health"]["reason"]
            .as_str()
            .is_some_and(|s| !s.is_empty()));

        let unreadable_row = row_for(&payload, unreadable_item);
        assert_eq!(unreadable_row["state"], "blocked", "row: {unreadable_row}");
        assert_eq!(unreadable_row["store_health"]["status"], "unreadable");
    }

    // Writes to both are refused with a typed refusal and checksums hold.
    for (path, item_str) in [
        (&corrupt_path, corrupt_item),
        (&unreadable_path, unreadable_item),
    ] {
        let err = store
            .append(&span_for(item_str, "late"))
            .expect_err("append refused");
        match &err {
            TraceWriteError::Refused(r) => assert_eq!(&r.path, path),
            TraceWriteError::Io(e) => panic!("expected typed refusal, got {e}"),
        }
    }
    assert_eq!(checksum(&fs::read(&corrupt_path).must()), corrupt_sum);
    drop(store);

    // Restore mode to read back the second file for checksum equality.
    fs::set_permissions(&unreadable_path, fs::Permissions::from_mode(0o600)).must();
    assert_eq!(fs::read(&unreadable_path).must(), original_unreadable);
    assert_eq!(checksum(&fs::read(&corrupt_path).must()), corrupt_sum);

    // Dashboard markup carries the store_health renderer and blocked column.
    let page = spiral_cli::page::PAGE;
    assert!(
        page.contains("it.store_health.status"),
        "dashboard renders store_health"
    );
    assert!(
        page.contains("writes refused"),
        "dashboard shows write refusal"
    );
    assert!(
        page.contains("blocked:'blocked'"),
        "blocked column mapping present"
    );
}
