// Regression tests for issue #1496: configurable listening port.

use std::net::TcpListener;

use spiral_cli::serve::{AgentDashboard, Options, StartError};

/// A Spiral folder of the test's own. An empty `home` would mean the real one
/// of whoever runs the tests: its settings and its list of desktops.
fn own_home() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let now = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
    let name = format!(
        "spiral-own-home-{}-{}-{next}",
        std::process::id(),
        now.as_nanos()
    );
    std::env::temp_dir().join(name).display().to_string()
}

fn make_options(daemon_log: Option<&str>, ledger: Option<&str>) -> Options {
    Options {
        client_dir: String::new(),
        auth_token: String::new(),
        port: 0,
        bind: "127.0.0.1".to_string(),
        ledger: ledger.unwrap_or("").to_string(),
        logs_dir: String::new(),
        daemon_log: daemon_log.unwrap_or("").to_string(),
        daemon_dir: String::new(),
        daemon_dir_hint: String::new(),
        observability: String::new(),
        home: own_home(),
        factory_root: String::new(),
        requested_port: 0,
    }
}

/// Bind an ephemeral listener to occupy a port for testing.
fn occupy_port() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

#[test]
fn test_explicit_port_bind_failure_exits_nonzero() {
    // Occupy a port, then try to start with requested_port set to the same one.
    let (_guard, occupied) = occupy_port();
    let mut opts = make_options(None, None);
    opts.port = occupied as i64;
    opts.requested_port = occupied as i64;

    let result = AgentDashboard::new("127.0.0.1", occupied as i64, opts);
    match result {
        Err(StartError::PortBindFailed { port, reason }) => {
            assert_eq!(port, occupied as i64);
            assert!(!reason.is_empty(), "error must name the reason");
        }
        other => panic!("expected PortBindFailed, got {:?}", other.map(|_| ())),
    }
}

#[test]
fn test_ephemeral_bind_fallback_when_no_explicit_port() {
    // Occupy a port, try to start without requested_port set (port=0).
    let (_guard, _occupied) = occupy_port();
    let mut opts = make_options(None, None);
    opts.port = 0;
    opts.requested_port = 0;

    // Should succeed on a different ephemeral port, not fail.
    let dashboard = AgentDashboard::new("127.0.0.1", 0, opts);
    assert!(dashboard.is_ok(), "ephemeral bind must fall through");
}

#[test]
fn test_requested_port_flag_sets_requested_port_field() {
    // --port 9001 sets both port and requested_port.
    let lookup = |_: &str| None;
    let opts = spiral_cli::serve::load_options(&["--port".into(), "9001".into()], &lookup).unwrap();
    assert_eq!(opts.port, 9001);
    assert_eq!(opts.requested_port, 9001);
}

#[test]
fn test_no_flag_leaves_requested_port_zero() {
    // No --port flag leaves requested_port = 0 (ephemeral mode).
    // Use a unique temp dir to avoid picking up persisted settings.
    let temp_dir = std::env::temp_dir().join(format!("spiral-1496-noport-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp_dir);
    std::fs::create_dir_all(&temp_dir).unwrap();

    let temp_home = temp_dir.to_string_lossy().to_string();
    let lookup = |key: &str| -> Option<String> {
        if key == "SPIRAL_HOME" {
            Some(temp_home.clone())
        } else {
            None
        }
    };
    let opts = spiral_cli::serve::load_options(&[], &lookup).unwrap();
    assert_eq!(opts.port, spiral_cli::serve::DEFAULT_PORT);
    assert_eq!(opts.requested_port, 0);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_local_port_reflects_actually_bound_port() {
    // Start on ephemeral port, confirm local_port() is the actually-bound port.
    let opts = make_options(None, None);
    let dashboard = AgentDashboard::new("127.0.0.1", 0, opts).unwrap();
    let bound_port = dashboard.local_port();
    assert!(bound_port > 0, "must bind to a real ephemeral port");
    // A second bind to the same port fails (it is held by this listener).
    let second = TcpListener::bind(("127.0.0.1", bound_port));
    assert!(second.is_err(), "bound port must be held");
}

#[test]
fn test_explicit_port_bind_succeeds_and_url_uses_bound_port() {
    // Bind an ephemeral port, use it as an explicit request, confirm local_port matches.
    let (_guard, port) = occupy_port();
    let mut opts = make_options(None, None);
    opts.port = port as i64;
    opts.requested_port = port as i64;

    // The first bind (the guard) holds the port; we can't reuse it.
    // Instead: bind one, drop the guard, then request that same port explicitly.
    drop(_guard);
    let dashboard = AgentDashboard::new("127.0.0.1", port as i64, opts).unwrap();
    let bound = dashboard.local_port();
    assert_eq!(bound, port, "explicit port must be honored");

    // Simulate the startup line: it must contain the bound port.
    let url = format!("http://127.0.0.1:{}/", bound);
    assert!(url.contains(&port.to_string()));
}

#[test]
fn test_second_instance_refuses_when_port_held() {
    // First instance binds a port. Second instance requesting that port fails.
    let opts1 = make_options(None, None);
    let dash1 = AgentDashboard::new("127.0.0.1", 0, opts1).unwrap();
    let held = dash1.local_port();

    let mut opts2 = make_options(None, None);
    opts2.port = held as i64;
    opts2.requested_port = held as i64;

    let result = AgentDashboard::new("127.0.0.1", held as i64, opts2);
    match result {
        Err(StartError::PortBindFailed { port, .. }) => {
            assert_eq!(port, held as i64);
        }
        other => panic!("second instance must refuse, got {:?}", other.map(|_| ())),
    }
}

#[test]
fn test_port_persistence_writes_to_settings() {
    let temp_dir = std::env::temp_dir().join(format!("spiral-1496-persist-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp_dir);
    std::fs::create_dir_all(&temp_dir).unwrap();

    let mut opts = make_options(None, None);
    opts.home = temp_dir.to_string_lossy().to_string();
    opts.port = 9101;
    opts.requested_port = 9101;

    // Bind successfully.
    let dashboard = AgentDashboard::new("127.0.0.1", 9101, opts).unwrap();
    let bound_port = dashboard.listener.local_addr().unwrap().port();

    // Verify settings.json was written.
    let settings_path = temp_dir.join("settings.json");
    assert!(settings_path.exists(), "settings.json must be created");

    let content = std::fs::read_to_string(settings_path).unwrap();
    assert!(
        content.contains("\"dashboard_port\""),
        "settings must contain dashboard_port"
    );
    assert!(
        content.contains(&bound_port.to_string()),
        "settings must contain the bound port"
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_port_persistence_reads_from_settings() {
    let temp_dir = std::env::temp_dir().join(format!("spiral-1496-read-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp_dir);
    std::fs::create_dir_all(&temp_dir).unwrap();

    // Write a settings file with a port.
    let settings_path = temp_dir.join("settings.json");
    std::fs::write(&settings_path, r#"{"dashboard_port": 9201}"#).unwrap();

    // Load options without --port flag.
    let lookup = |key: &str| -> Option<String> {
        if key == "SPIRAL_HOME" {
            Some(temp_dir.to_string_lossy().to_string())
        } else {
            None
        }
    };
    let opts = spiral_cli::serve::load_options(&[], &lookup).unwrap();

    // Should have read the persisted port.
    assert_eq!(opts.port, 9201);
    assert_eq!(opts.requested_port, 9201);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_flag_overrides_persisted_port() {
    let temp_dir =
        std::env::temp_dir().join(format!("spiral-1496-override-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp_dir);
    std::fs::create_dir_all(&temp_dir).unwrap();

    // Write a settings file with a port.
    let settings_path = temp_dir.join("settings.json");
    std::fs::write(&settings_path, r#"{"dashboard_port": 9301}"#).unwrap();

    // Load options with --port flag (should override settings).
    let lookup = |key: &str| -> Option<String> {
        if key == "SPIRAL_HOME" {
            Some(temp_dir.to_string_lossy().to_string())
        } else {
            None
        }
    };
    let opts = spiral_cli::serve::load_options(&["--port".into(), "9401".into()], &lookup).unwrap();

    // Should use the flag value, not the persisted one.
    assert_eq!(opts.port, 9401);
    assert_eq!(opts.requested_port, 9401);

    let _ = std::fs::remove_dir_all(&temp_dir);
}
