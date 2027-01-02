//! HTTP dashboard API, dashboard page and CLI contract for per-profile
//! secret scopes (issue #470) — regressions for UI select-all illusion
//! and buried/invisible restricted-state pitfalls.

trait TestMust {
    type Out;
    fn tmust(self) -> Self::Out;
}

impl<T, E: std::fmt::Debug> TestMust for Result<T, E> {
    type Out = T;
    fn tmust(self) -> Self::Out {
        match self {
            Ok(value) => value,
            Err(err) => panic!("expected Ok, got Err: {err:?}"),
        }
    }
}

impl<T> TestMust for Option<T> {
    type Out = T;
    fn tmust(self) -> Self::Out {
        match self {
            Some(value) => value,
            None => panic!("expected Some, got None"),
        }
    }
}

use serde_json::{json, Value};
use spiral_cli::serve::{AgentDashboard, Options};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-secret-scope-api-{label}-{}-{id}",
        std::process::id() as u64 + (id as u64) * 1_000_000,
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).tmust();
    dir
}

fn write_checkout(root: &Path, extra_toml: &str) {
    let factory = root.join("factory");
    fs::create_dir_all(&factory).tmust();
    fs::write(
        factory.join("factory.toml"),
        format!(
            "{}\n{extra_toml}\n",
            include_str!("../../../../factory/factory.toml")
        ),
    )
    .tmust();
    fs::write(
        factory.join("invariants.toml"),
        include_str!("../../../../factory/invariants.toml"),
    )
    .tmust();
}

fn write_known_secrets(home: &Path, names: &[&str]) {
    let dir = home.join("secrets");
    fs::create_dir_all(&dir).tmust();
    for name in names {
        fs::write(dir.join(name), format!("secret-value-{name}").as_bytes()).tmust();
    }
}

fn options(home: &Path, root: &Path) -> Options {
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
        factory_root: root.to_string_lossy().to_string(),
        requested_port: 0,
    }
}

fn spawn(home: &Path, root: &Path) -> u16 {
    let httpd = match AgentDashboard::new("127.0.0.1", 0, options(home, root)) {
        Ok(httpd) => httpd,
        Err(_) => panic!("the dashboard binds"),
    };
    let port = httpd.listener.local_addr().tmust().port();
    std::thread::spawn(move || httpd.serve_forever());
    port
}

fn get_text(port: u16, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).tmust();
    write!(stream, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").tmust();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).tmust();
    let header_end = buf.windows(4).position(|w| w == b"\r\n\r\n").tmust();
    let status = String::from_utf8_lossy(&buf[..header_end])
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .tmust();
    (
        status,
        String::from_utf8_lossy(&buf[header_end + 4..]).into_owned(),
    )
}

fn get_json(port: u16, path: &str) -> (u16, Value) {
    let (status, text) = get_text(port, path);
    let value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("json body ({e}): {text}"));
    (status, value)
}

#[test]
fn dashboard_api_shows_exactly_two_scoped_in_and_three_excluded_not_select_all() {
    let home = temp_dir("two-of-five-home");
    let root = temp_dir("two-of-five-root");
    write_known_secrets(&home, &["alpha", "bravo", "charlie", "delta", "echo"]);
    write_checkout(
        &root,
        "[agent]\nsecrets = [\"charlie\", \"delta\", \"echo\"]\n\
         [[target]]\nrepo = \"octo/docs\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n\
         agent = { secrets = [\"alpha\", \"bravo\"] }\n",
    );
    let port = spawn(&home, &root);

    let (status, body) = get_json(port, "/api/factory/secrets");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["default_policy"], json!("none"));

    let target = &body["by_profile"]["octo/docs"];
    assert_eq!(target["scoped_in"], json!(["alpha", "bravo"]));
    assert_eq!(target["secrets"], json!(["alpha", "bravo"]));
    assert_eq!(target["excluded"], json!(["charlie", "delta", "echo"]));
    assert_eq!(target["scoped_in"].as_array().map(Vec::len), Some(2));
    assert_eq!(target["excluded"].as_array().map(Vec::len), Some(3));
    assert_eq!(target["scoped_down"], json!(true));
    assert_eq!(target["restricted"], json!(true));
    assert_eq!(target["indicator"], json!("scoped_down"));
    assert_eq!(target["badge"], json!("SCOPED DOWN"));

    // Alias endpoint returns the same contract.
    let (alias_status, alias) = get_json(port, "/api/factory/secret-scopes");
    assert_eq!(alias_status, 200);
    assert_eq!(alias["by_profile"]["octo/docs"], *target);

    // Values never appear anywhere in the response payload.
    let raw = body.to_string();
    for name in ["alpha", "bravo", "charlie", "delta", "echo"] {
        assert!(!raw.contains(&format!("secret-value-{name}")));
    }

    // Dashboard page mounts the factory secret scope view and renderer
    // with prominent restricted badges (no select-all checkbox UI).
    let (page_status, page) = get_text(port, "/");
    assert_eq!(page_status, 200);
    assert!(page.contains("id=\"factorySecretScopes\""), "panel mounted");
    assert!(
        page.contains("/api/factory/secrets"),
        "panel fetches scope API"
    );
    assert!(
        page.contains("SCOPED DOWN"),
        "prominent restricted badge text"
    );
    assert!(
        page.contains("renderFactorySecretScopes"),
        "renderer present"
    );
}

#[test]
fn heavily_restricted_profile_exposes_locked_indicator_and_omitted_default_policy() {
    let home = temp_dir("restricted-home");
    let root = temp_dir("restricted-root");
    write_known_secrets(&home, &["alpha", "bravo", "charlie", "delta", "echo"]);
    write_checkout(
        &root,
        "[[target]]\nrepo = \"octo/sandbox\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n\
         agent = { secrets = [\"alpha\"] }",
    );
    let port = spawn(&home, &root);

    let (status, body) = get_json(port, "/api/factory/secrets");
    assert_eq!(status, 200, "{body}");

    let restricted = &body["by_profile"]["octo/sandbox"];
    assert_eq!(restricted["scoped_down"], json!(true));
    assert_eq!(restricted["restricted"], json!(true));
    assert_eq!(restricted["indicator"], json!("scoped_down"));
    assert!(restricted["badge"]
        .as_str()
        .is_some_and(|b| b.contains("SCOPED DOWN")));
    assert_eq!(restricted["scoped_in"], json!(["alpha"]));
    assert_eq!(restricted["excluded"].as_array().map(Vec::len), Some(4));

    // Default profile omits `secrets`: explicit default policy reported
    // and flagged, not a silent all-secrets grant.
    let default = &body["by_profile"]["default"];
    assert_eq!(default["default_policy"], json!("none"));
    assert_eq!(default["explicit"], json!(false));
    assert_eq!(default["scoped_down"], json!(true));
    assert_eq!(default["scoped_in"], json!([]));
    assert_eq!(default["excluded"].as_array().map(Vec::len), Some(5));

    // CLI outputs the same effective scopes for auditing.
    let out = Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["factory", "secrets", "--root"])
        .arg(&root)
        .arg("--data-root")
        .arg(&home)
        .output()
        .tmust();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let cli: Value = serde_json::from_slice(&out.stdout).tmust();
    assert_eq!(cli["by_profile"]["octo/sandbox"], *restricted);
    assert_eq!(cli["by_profile"]["default"], *default);
}
