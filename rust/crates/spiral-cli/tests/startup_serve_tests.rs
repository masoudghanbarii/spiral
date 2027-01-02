//! Startup readiness on the loopback dashboard (`spiral serve`, issue #5165):
//! `serve` binds its socket and serves its dashboard without touching a
//! secret service, emits its own startup phase spans into the trace store,
//! and answers `GET /api/startup` with phase spans and probe-pending state.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;
use spiral_cli::serve::{route_permission, startup_payload, AgentDashboard, Options};
use spiral_core::startup::{
    format_epoch_ms_utc, startup_phase_span, PhaseOutcome, PhaseRecord, StartupPhase,
};
use spiral_store::trace::TraceStore;

static N: AtomicUsize = AtomicUsize::new(0);

fn tmp_home(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "spiral-serve-5165-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn startup_route_has_read_lifecycle_permission() {
    let p = route_permission("GET", "/api/startup", "").expect("route permission");
    assert_eq!(
        (p.action, p.resource, p.item.as_deref()),
        ("read", "lifecycle", None)
    );
}

#[test]
fn serve_binds_and_emits_phase_spans_and_reports_them() {
    let home = tmp_home("serve-spans");
    let mut opts = Options::empty();
    opts.home = home.display().to_string();

    // Port 0 binds an ephemeral loopback listener without any secret access.
    let dashboard = AgentDashboard::new("127.0.0.1", 0, opts).expect("loopback bind");
    assert!(dashboard.local_port() > 0);

    let store = TraceStore::open(&home).unwrap();
    let spans: Vec<_> = store
        .fleet_spans()
        .into_iter()
        .filter(|s| s.kind == "startup_phase")
        .collect();
    assert!(spans.iter().any(|s| {
        s.attrs.get("phase").and_then(|v| v.as_str()) == Some("process_start")
            && s.attrs.get("surface").and_then(|v| v.as_str()) == Some("serve_dashboard")
    }));
    assert!(spans
        .iter()
        .any(|s| { s.attrs.get("phase").and_then(|v| v.as_str()) == Some("first_paint") }));
    for s in &spans {
        assert!(s.validate().is_ok());
        assert!(!s.factory.is_empty());
    }

    let payload = startup_payload(&home.display().to_string());
    assert_eq!(payload["ok"], json!(true));
    assert_eq!(payload["pending"], json!(false));
    let phases = payload["phases_seen"].as_array().unwrap();
    assert!(phases.contains(&json!("process_start")));
    assert!(phases.contains(&json!("first_paint")));

    // A desktop client's stalled probe reported into the store shows up
    // as pending; its resolution clears the pending flag.
    let base_ms = 2_000_000_000_000u64;
    let factory = "abcdef012345";
    let pending_rec = PhaseRecord {
        phase: StartupPhase::SecretStoreProbe,
        outcome: PhaseOutcome::Pending,
        duration_ms: 0,
        attempt: 1,
    };
    store
        .append(&startup_phase_span(
            "client-pending",
            format_epoch_ms_utc(base_ms + 1_000),
            factory,
            &pending_rec,
        ))
        .unwrap();
    let payload = startup_payload(&home.display().to_string());
    assert_eq!(payload["pending"], json!(true));

    let done_rec = PhaseRecord {
        phase: StartupPhase::SecretStoreProbe,
        outcome: PhaseOutcome::TimedOut,
        duration_ms: 300,
        attempt: 1,
    };
    store
        .append(&startup_phase_span(
            "client-timeout",
            format_epoch_ms_utc(base_ms + 1_300),
            factory,
            &done_rec,
        ))
        .unwrap();
    let resolved_rec = PhaseRecord {
        phase: StartupPhase::SecretStoreResolved,
        outcome: PhaseOutcome::TimedOut,
        duration_ms: 300,
        attempt: 1,
    };
    store
        .append(&startup_phase_span(
            "client-resolved",
            format_epoch_ms_utc(base_ms + 1_301),
            factory,
            &resolved_rec,
        ))
        .unwrap();
    let payload = startup_payload(&home.display().to_string());
    assert_eq!(payload["pending"], json!(false));
    assert!(payload["phases_seen"]
        .as_array()
        .unwrap()
        .contains(&json!("secret_store_resolved")));

    drop(dashboard);
    let _ = fs::remove_dir_all(&home);
}
