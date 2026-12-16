//! Acceptance tests for the observability artifacts' store (issue
//! #209, ADR-0001 D12): file placement under the store home, atomic
//! owner-only writes, tolerant reads (absent or unknown-schema files
//! never fail readers), credentials-free snapshots and the down
//! migration. The TempHome harness is the trace store's shape.

use spiral_core::observability::{Catalog, DestinationHealth, DestinationKind, CATALOG_SCHEMA};
use spiral_store::observability_store::{HealthFile, ObservabilityStore};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// A temporary store home, unique per construction (process id +
/// counter), removed on drop — even when the test body panics.
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(label: &str) -> TempHome {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spiral-observability-test-{}-{}-{label}-{id}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0),
        ));
        TempHome { path }
    }

    fn store(&self) -> ObservabilityStore {
        ObservabilityStore::open(&self.path).expect("the observability store opens")
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        if self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// A two-destination catalog, built from the file text (the parse is
/// the same path a serve boot takes — no hand-rolled struct).
fn sample_catalog() -> Catalog {
    Catalog::parse(
        "schema = 1\n\
         [settings]\n\
         interval_secs = 5\n\
         [[destination]]\n\
         name = \"oncall\"\n\
         kind = \"webhook\"\n\
         endpoint = \"https://hooks.example/spiral\"\n\
         credential_env = \"SPIRAL_OBS_ONCALL_TOKEN\"\n\
         events = [\"failed\", \"parked\"]\n\
         rate_per_min = 120\n\
         timeout_secs = 10\n\
         [[destination]]\n\
         name = \"metrics-mirror\"\n\
         kind = \"metrics\"\n",
    )
    .expect("the sample catalog parses")
}

// -------------------------------------------------------------
// The directory: placement and owner-only mode (ADR-0001 D12).
// -------------------------------------------------------------

#[test]
fn open_creates_an_owner_only_directory_under_the_store_home() {
    let temp = TempHome::new("dir");
    let store = temp.store();
    let dir = store.home().join("observability");
    assert!(dir.is_dir(), "the artifacts directory exists");
    let mode = fs::metadata(&dir)
        .expect("the dir exists")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700, "the directory is owner-only: {mode:o}");
}

#[test]
fn open_tightens_a_lax_existing_directory_back() {
    let temp = TempHome::new("tighten");
    let dir = temp.path.join("observability");
    fs::create_dir_all(&dir).expect("pre-create");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("loosen");
    let store = ObservabilityStore::open(&temp.path).expect("opens over a lax dir");
    let mode = fs::metadata(&dir)
        .expect("the dir exists")
        .permissions()
        .mode();
    assert_eq!(
        mode & 0o777,
        0o700,
        "the lax directory was tightened: {mode:o}"
    );
    let _ = store;
}

// -------------------------------------------------------------
// The catalog snapshot: round-trip, credentials-free, tolerant reads.
// -------------------------------------------------------------

#[test]
fn catalog_snapshot_round_trips_by_way_of_the_parsed_file() {
    let temp = TempHome::new("catalog-roundtrip");
    let store = temp.store();
    let catalog = sample_catalog();
    store.save_catalog(&catalog).expect("the snapshot saves");
    let loaded = store.load_catalog().expect("the snapshot reads");
    assert_eq!(loaded, catalog);
    assert_eq!(loaded.schema, CATALOG_SCHEMA);
    assert_eq!(loaded.destinations.len(), 2);
    assert_eq!(loaded.destinations[0].kind, DestinationKind::Webhook);
    assert_eq!(
        loaded.destinations[0].credential_env.as_deref(),
        Some("SPIRAL_OBS_ONCALL_TOKEN")
    );
    assert_eq!(loaded.interval_secs, Some(5));
}

#[test]
fn the_catalog_snapshot_never_carries_a_credential_value() {
    // The store file holds credential *names* only: a value dropped
    // into the file by any future change is what this test pins away.
    let temp = TempHome::new("cred-free");
    let store = temp.store();
    let catalog = sample_catalog();
    // The parse maps the raw entry; walk the snapshot's destinations
    // and assert the file's words carry the variable name and never a
    // value-shaped bearer token.
    store.save_catalog(&catalog).expect("the snapshot saves");
    let body =
        fs::read_to_string(store.home().join("observability/catalog.json")).expect("the file");
    assert!(
        body.contains("SPIRAL_OBS_ONCALL_TOKEN"),
        "the name is stored"
    );
    assert!(!body.contains("Bearer"), "no auth header material: {body}");
    assert!(
        !body.contains("sk-") && !body.contains("ghp_"),
        "no token-shaped material: {body}"
    );
    // And the struct-level invariant: the only credential field is the
    // environment variable's name.
    assert!(catalog
        .destinations
        .iter()
        .all(|d| d.credential_env.as_deref().is_none_or(|n| !n.is_empty())));
    // A destination's serialized shape names the variable, never
    // carries a `value`-like field.
    assert!(!body.contains("\"value\""), "no value field: {body}");
}

#[test]
fn an_absent_or_unknown_schema_snapshot_reads_as_the_empty_catalog() {
    let temp = TempHome::new("catalog-tolerant");
    let store = temp.store();
    // Absent: the first boot's shape — readers get the empty catalog,
    // never an error.
    assert_eq!(
        store.load_catalog().expect("absent reads ok"),
        Catalog::empty()
    );
    // Unknown schema stamp: the snapshot is disposable, never trusted.
    let path = store.home().join("observability/catalog.json");
    fs::write(&path, "{\"schema\":99,\"destinations\":[]}").expect("write");
    assert_eq!(
        store.load_catalog().expect("unknown stamp reads ok"),
        Catalog::empty()
    );
    // Corrupt JSON is an InvalidData error (an operator edited the
    // cache by hand — loud, not silent).
    fs::write(&path, "not json at all").expect("write");
    let error = store.load_catalog().expect_err("corrupt json is an error");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
}

// -------------------------------------------------------------
// The delivery-health file: round-trip, tolerant reads, atomicity.
// -------------------------------------------------------------

fn sample_health(generation: &str) -> HealthFile {
    HealthFile {
        schema: 1,
        generation: generation.to_string(),
        updated_ts: "2026-12-16T00:00:00Z".into(),
        destinations: vec![DestinationHealth {
            name: "oncall".into(),
            generation: generation.to_string(),
            enabled: true,
            sent: 7,
            failed: 1,
            dropped: 2,
            rate_limited: 3,
            last_attempt_ts: Some("2026-12-16T00:00:00Z".into()),
            last_success_ts: Some("2026-12-16T00:00:01Z".into()),
            last_error: Some("http 503".into()),
            consecutive_failures: 1,
        }],
        transitions: [("failed".to_string(), 4)].into_iter().collect(),
    }
}

#[test]
fn delivery_health_round_trips_and_reads_as_none_when_absent() {
    let temp = TempHome::new("health-roundtrip");
    let store = temp.store();
    assert_eq!(store.load_health().expect("absent health is ok"), None);
    let health = sample_health("abc123def456");
    store.save_health(&health).expect("the health saves");
    assert_eq!(store.load_health().expect("the health reads"), Some(health));
}

#[test]
fn an_unknown_schema_health_file_reads_as_none() {
    let temp = TempHome::new("health-stamp");
    let store = temp.store();
    let path = store.home().join("observability/health.json");
    fs::create_dir_all(path.parent().unwrap()).expect("dir");
    fs::write(&path, "{\"schema\":42,\"generation\":\"x\"}").expect("write");
    assert_eq!(store.load_health().expect("unknown stamp is ok"), None);
}

#[test]
fn a_health_file_without_transition_counters_reads_same_shape_as_empty() {
    // A file the previous build wrote (no transitions key) reads back
    // with the counts empty — the newer reader never fails on it.
    let temp = TempHome::new("health-legacy");
    let store = temp.store();
    let mut health = sample_health("gen");
    health.transitions.clear();
    store.save_health(&health).expect("the save");
    let path = store.home().join("observability/health.json");
    let text = fs::read_to_string(&path).expect("the file");
    assert!(!text.contains("transitions"), "absent counts stay absent");
    let loaded = store.load_health().expect("the read").expect("some");
    assert!(loaded.transitions.is_empty());
    assert_eq!(loaded.destinations.len(), 1);
}

#[test]
fn writes_are_atomic_owner_only_and_leave_no_temporary_files() {
    let temp = TempHome::new("atomic");
    let store = temp.store();
    store.save_catalog(&sample_catalog()).expect("save 1");
    store.save_health(&sample_health("gen")).expect("save 2");
    for file in ["catalog.json", "health.json"] {
        let path = store.home().join("observability").join(file);
        let mode = fs::metadata(&path).expect("exists").permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{file} is owner-only: {mode:o}");
        // The rename leaves no `.tmp` behind (a crash mid-write also
        // cannot leave one as the *target*: the rename is atomic).
        let temp_path = path.with_extension("tmp");
        assert!(!temp_path.exists(), "no {temp_path:?} left behind");
    }
    // A second write of each still leaves exactly one file: the
    // replace did not accumulate.
    store.save_catalog(&Catalog::empty()).expect("save 3");
    let dir = store.home().join("observability");
    let entries = fs::read_dir(&dir)
        .expect("read")
        .map(|e| e.expect("entry").file_name())
        .collect::<Vec<_>>();
    assert!(
        entries.contains(&std::ffi::OsString::from("catalog.json")),
        "the replaced file is present: {entries:?}"
    );
    assert_eq!(
        entries.len(),
        2,
        "no stray temporaries in the directory: {entries:?}"
    );
}

#[test]
fn a_lax_existing_file_is_replaced_owner_only_by_the_next_write() {
    let temp = TempHome::new("lax-file");
    let store = temp.store();
    let path = store.home().join("observability/catalog.json");
    fs::create_dir_all(path.parent().unwrap()).expect("dir");
    fs::write(&path, "{}").expect("pre-seed");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("loosen");
    store.save_catalog(&sample_catalog()).expect("save");
    let mode = fs::metadata(&path).expect("exists").permissions().mode();
    assert_eq!(
        mode & 0o777,
        0o600,
        "the fresh file is owner-only: {mode:o}"
    );
}

// -------------------------------------------------------------
// The down migration.
// -------------------------------------------------------------

#[test]
fn down_removes_the_artifacts_and_is_fine_when_absent() {
    let temp = TempHome::new("down");
    let store = temp.store();
    store.save_catalog(&sample_catalog()).expect("save");
    store.save_health(&sample_health("gen")).expect("save");
    store.down().expect("the removal works");
    assert!(!store.home().join("observability/catalog.json").exists());
    assert!(!store.home().join("observability/health.json").exists());
    // The directory stays (a running service's handle stays valid).
    assert!(store.home().join("observability").is_dir());
    // And a second down is a fine no-op.
    store.down().expect("absent removal is a no-op");
    // The reads are the absent posture again.
    assert_eq!(store.load_catalog().expect("ok"), Catalog::empty());
    assert_eq!(store.load_health().expect("ok"), None);
}

// -------------------------------------------------------------
// The integrations view: the resolved catalog merged with the health.
// -------------------------------------------------------------

#[test]
fn the_integrations_view_merges_health_over_the_catalog_order() {
    let temp = TempHome::new("view-merge");
    let store = temp.store();
    let catalog = sample_catalog();
    store.save_catalog(&catalog).expect("the snapshot saves");
    let health = sample_health("abc123def456");
    store.save_health(&health).expect("the health saves");

    let view = store.integrations_view(&spiral_store::observability_store::CatalogLoad::Loaded(
        catalog.clone(),
    ));
    // The posture: configured, the live generation (the catalog's own
    // version, not the health file's), the pass timestamp.
    assert!(view.configured);
    assert_eq!(view.error, None);
    assert_eq!(view.generation.as_deref(), Some(catalog.version().as_str()));
    assert_eq!(view.updated_ts.as_deref(), Some("2026-12-16T00:00:00Z"));
    // Every catalog destination has a row, none stale.
    assert_eq!(view.destinations.len(), catalog.destinations.len());
    assert!(view.destinations.iter().all(|row| !row.stale));
    // The oncall row carries the health file's counters over its config.
    let oncall = view
        .destinations
        .iter()
        .find(|row| row.name == "oncall")
        .expect("the oncall row");
    assert_eq!(oncall.sent, 7);
    assert_eq!(oncall.failed, 1);
    assert_eq!(oncall.dropped, 2);
    assert_eq!(oncall.rate_limited, 3);
    assert_eq!(oncall.last_error.as_deref(), Some("http 503"));
    assert_eq!(oncall.rate_per_min, Some(120));
    assert_eq!(oncall.kind, "webhook");
    // A catalog destination that never had a pass shows zeroes.
    assert!(
        view.destinations
            .iter()
            .any(|row| row.name != "oncall" && row.sent == 0 && row.dropped == 0),
        "the untouched destination's zeroed row"
    );
    // The transitions family rides through.
    assert_eq!(view.transitions.get("failed"), Some(&4));
}

#[test]
fn the_integrations_view_keeps_stale_rows_and_surfaces_broken_catalogs() {
    let temp = TempHome::new("view-stale");
    let store = temp.store();
    let health = sample_health("abc123def456");
    store.save_health(&health).expect("the health saves");

    // A broken catalog: configured, the error surfacing, the health's
    // stale rows, no live generation.
    let view = store.integrations_view(&spiral_store::observability_store::CatalogLoad::Failed(
        "bad toml".into(),
    ));
    assert!(view.configured);
    assert_eq!(view.error.as_deref(), Some("bad toml"));
    assert_eq!(view.catalog, None);
    assert_eq!(view.destinations.len(), 1);
    assert!(view.destinations[0].stale);
    assert_eq!(view.destinations[0].sent, 7);

    // Nothing at all: unconfigured, the stale rows still visible.
    let view = store.integrations_view(&spiral_store::observability_store::CatalogLoad::Absent);
    assert!(!view.configured);
    assert_eq!(view.error, None);
    assert_eq!(view.destinations.len(), 1);
    assert_eq!(view.transitions.get("failed"), Some(&4));
}
