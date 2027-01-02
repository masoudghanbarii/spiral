//! `GET /api/integrations` and `GET /metrics` end-to-end (issue #209):
//! the real server on an ephemeral port against a seeded temp store -
//! the house contract-test shape of `dora_contract.rs`. Pins the
//! unconfigured posture, the configured catalog's zeroed rows, the
//! broken catalog's surfaced parse error, the persisted health's ride
//! into both routes, and the parity acceptance item: the payload
//! module returns the same numbers the routes serve.

use spiral_cli::observe::{integrations_payload, metrics_exposition};
use spiral_cli::serve::{AgentDashboard, Options};
use spiral_core::observability::DestinationHealth;
use spiral_store::observability_store::{HealthFile, ObservabilityStore};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path; cleaned up by each test's own remove_dir_all.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-integrations-api-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// The real server on an ephemeral loopback port: the home plus an
/// explicit catalog file (the resolution chain's first link, so the
/// tests never depend on the process cwd).
fn serve(home: &Path, catalog: Option<&Path>) -> u16 {
    let mut options = Options::empty();
    options.home = home.to_str().unwrap().to_string();
    if let Some(catalog) = catalog {
        options.observability = catalog.to_string_lossy().to_string();
    }
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

fn get(port: u16, path: &str) -> (u16, serde_json::Value) {
    let (status, _, body) = get_raw(port, path);
    let value = serde_json::from_str(&body).expect("the route answers one JSON object");
    (status, value)
}

/// The raw answer: status, content type, body.
fn get_raw(port: u16, path: &str) -> (u16, String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(stream, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("no header terminator");
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let status: u16 = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or_default();
    let content_type = headers
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("content-type:"))
        .and_then(|line| line.split_once(':'))
        .map(|(_, value)| value.trim().to_string())
        .unwrap_or_default();
    let body = String::from_utf8_lossy(&buf[header_end + 4..]).to_string();
    (status, content_type, body)
}

/// One enabled metrics destination (the metrics kind needs no
/// endpoint); the webhook one carries a credential env-var NAME.
const CATALOG: &str = "schema = 1\n\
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
     name = \"prom\"\n\
     kind = \"metrics\"\n\
     rate_per_min = 60\n";

/// The delivery-health file the fan-out's first pass would write.
fn write_health(home: &Path) {
    let store = ObservabilityStore::open(home).unwrap();
    store
        .save_health(&HealthFile {
            schema: 1,
            generation: "abc123def456".into(),
            updated_ts: "2026-12-16T00:00:00Z".into(),
            destinations: vec![DestinationHealth {
                name: "oncall".into(),
                generation: "abc123def456".into(),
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
        })
        .unwrap();
}

#[test]
fn an_unconfigured_home_answers_the_empty_integrations_payload() {
    let home = temp_dir("unconfigured");
    fs::create_dir_all(&home).unwrap();
    let port = serve(&home, None);
    let (status, value) = get(port, "/api/integrations");
    assert_eq!(status, 200);
    assert_eq!(value["configured"], false);
    assert!(value["catalog"].is_null());
    assert!(value["generation"].is_null());
    assert!(value["error"].is_null());
    assert_eq!(value["destinations"].as_array().unwrap().len(), 0);
    assert_eq!(value["transitions"].as_object().unwrap().len(), 0);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn a_configured_catalog_answers_its_destinations_with_zeroed_health() {
    let home = temp_dir("configured");
    fs::create_dir_all(&home).unwrap();
    let catalog = home.join("catalog.toml");
    fs::write(&catalog, CATALOG).unwrap();
    let port = serve(&home, Some(&catalog));
    let (status, value) = get(port, "/api/integrations");
    assert_eq!(status, 200);
    assert_eq!(value["configured"], true);
    assert!(value["error"].is_null());
    assert!(value["generation"].is_string(), "the catalog's version");
    let destinations = value["destinations"].as_array().unwrap();
    assert_eq!(destinations.len(), 2, "file order, both destinations");
    assert_eq!(destinations[0]["name"], "oncall");
    assert_eq!(destinations[0]["kind"], "webhook");
    assert_eq!(destinations[0]["endpoint"], "https://hooks.example/spiral");
    assert_eq!(
        destinations[0]["credential_env"], "SPIRAL_OBS_ONCALL_TOKEN",
        "the env-var NAME rides through, never a value"
    );
    assert_eq!(destinations[0]["kind"], "webhook");
    assert_eq!(destinations[1]["name"], "prom");
    assert_eq!(destinations[1]["kind"], "metrics");
    assert!(destinations[1]["endpoint"].is_null());
    assert!(!destinations[1]["stale"].as_bool().unwrap());
    for row in destinations {
        assert_eq!(row["sent"], 0, "no pass has run yet");
        assert_eq!(row["failed"], 0);
        assert_eq!(row["dropped"], 0);
        assert_eq!(row["rate_limited"], 0);
    }
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn a_broken_catalog_surfaces_its_parse_error_without_running() {
    let home = temp_dir("broken");
    fs::create_dir_all(&home).unwrap();
    let catalog = home.join("catalog.toml");
    fs::write(&catalog, "schema = 9\n").unwrap();
    let port = serve(&home, Some(&catalog));
    let (status, value) = get(port, "/api/integrations");
    assert_eq!(status, 200);
    assert_eq!(value["configured"], true, "the file exists, it just fails");
    assert!(value["error"].is_string(), "the parse error's words");
    assert!(value["catalog"].is_null());
    assert_eq!(value["destinations"].as_array().unwrap().len(), 0);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn the_persisted_health_renders_into_both_the_payload_and_the_metrics_text() {
    let home = temp_dir("health");
    fs::create_dir_all(&home).unwrap();
    write_health(&home);
    let port = serve(&home, None);
    // The stale view: the health rides even without a live catalog,
    // its rows marked stale.
    let (status, value) = get(port, "/api/integrations");
    assert_eq!(status, 200);
    let destinations = value["destinations"].as_array().unwrap();
    assert_eq!(destinations.len(), 1);
    assert_eq!(destinations[0]["name"], "oncall");
    assert_eq!(destinations[0]["sent"], 7);
    assert_eq!(destinations[0]["failed"], 1);
    assert_eq!(destinations[0]["dropped"], 2);
    assert_eq!(destinations[0]["rate_limited"], 3);
    assert_eq!(destinations[0]["last_error"], "http 503");
    assert!(destinations[0]["stale"].as_bool().unwrap());
    assert_eq!(value["transitions"]["failed"], 4);
    assert_eq!(value["updated_ts"], "2026-12-16T00:00:00Z");

    // The same numbers in the Prometheus text exposition.
    let (status, content_type, body) = get_raw(port, "/metrics");
    assert_eq!(status, 200);
    assert!(content_type.starts_with("text/plain"), "{content_type}");
    assert!(
        body.contains("spiral_observability_delivered_total"),
        "{body}"
    );
    assert!(body.contains("spiral_observability_failed_total"));
    assert!(body.contains(r#"destination="oncall""#));
    assert!(body.contains("spiral_work_item_transitions_total"));
    assert!(body.contains(r#"to="failed""#));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn a_store_that_never_ran_answers_a_comment_only_metrics_body() {
    let home = temp_dir("no-pass");
    fs::create_dir_all(&home).unwrap();
    let port = serve(&home, None);
    let (status, content_type, body) = get_raw(port, "/metrics");
    assert_eq!(status, 200);
    assert!(content_type.starts_with("text/plain"), "{content_type}");
    assert!(body.starts_with('#'), "a scraper always gets clean text");
    assert!(!body.contains("spiral_observability_delivered_total"));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn the_payload_module_matches_what_the_routes_serve() {
    let home = temp_dir("parity");
    fs::create_dir_all(&home).unwrap();
    write_health(&home);
    let port = serve(&home, None);
    let (_, from_route) = get(port, "/api/integrations");
    let from_module = integrations_payload(&home, None).unwrap();
    // The route's body carries the sealed response envelope (issue
    // #292) on top of the shared payload - the parity is of the
    // payload, so the transport's stamp comes off.
    let mut exposed = from_route;
    if let serde_json::Value::Object(fields) = &mut exposed {
        fields.remove("schema_version");
    }
    assert_eq!(exposed, from_module);
    let (_, _, text_from_route) = get_raw(port, "/metrics");
    let text_from_module = metrics_exposition(&home).unwrap();
    assert_eq!(text_from_route, text_from_module);
    let _ = fs::remove_dir_all(&home);
}
