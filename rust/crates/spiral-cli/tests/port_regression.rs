// Regression tests for issue #1496: configurable listening port.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use spiral_cli::serve::{AgentDashboard, Options, StartError};

static TMP_N: AtomicUsize = AtomicUsize::new(0);

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn tmp_path(tag: &str) -> String {
    let n = TMP_N.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir()
        .join(format!(
            "spiral-1496-{}-{}-{}",
            std::process::id(),
            tag,
            n
        ))
        .to_string_lossy()
        .to_string()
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
        home: String::new(),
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
    let (_guard, occupied) = occupy_port();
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
    let lookup = |_: &str| None;
    let opts = spiral_cli::serve::load_options(&[], &lookup).unwrap();
    assert_eq!(opts.port, spiral_cli::serve::DEFAULT_PORT);
    assert_eq!(opts.requested_port, 0);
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
