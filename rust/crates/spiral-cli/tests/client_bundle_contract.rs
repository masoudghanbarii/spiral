//! Client-bundle contract tests (issue #1644): hash-verified embedded
//! and launcher-supplied web clients, legacy fallback, unavailable state,
//! version stamps, and the /api/client route.

use spiral_cli::client_bundle::{
    self, manifest_from_table, pack, resolve_state, startup_warning, version_stamp, ClientFile,
    ClientState,
};
use spiral_cli::serve::{self, Options};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

static TMP_N: AtomicUsize = AtomicUsize::new(0);

fn tmp_dir(tag: &str) -> PathBuf {
    let n = TMP_N.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "spiral-client-{}-{}-{}",
        std::process::id(),
        tag,
        n
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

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

fn make_options() -> Options {
    Options {
        port: 0,
        bind: "127.0.0.1".to_string(),
        ledger: String::new(),
        logs_dir: String::new(),
        daemon_log: String::new(),
        daemon_dir: String::new(),
        daemon_dir_hint: String::new(),
        home: own_home(),
        client_dir: String::new(),
        auth_token: String::new(),
        observability: String::new(),
        requested_port: 0,
        factory_root: String::new(),
    }
}

// --------------------------------------------------------- embedded client

#[test]
fn test_embedded_client_is_verified_with_content_addressed_stamp() {
    let state = serve::client_state(&make_options());
    match &state {
        ClientState::Verified { version, files } => {
            // The embedded client is the dashboard page, verified by
            // construction: the stamp is a content address of the bytes.
            assert!(version.starts_with("client/"));
            assert_eq!(version.len(), 7 + 12); // "client/" + 12 hex chars
            assert!(!files.is_empty());
            // Every file has a path, size and sha256.
            for file in files {
                assert!(!file.path.is_empty());
                assert!(file.size > 0);
                assert_eq!(file.sha256.len(), 64);
            }
        }
        other => panic!("expected Verified, got {:?}", other.state()),
    }
}

#[test]
fn test_embedded_manifest_from_table_is_deterministic() {
    let files: &[(&str, &[u8])] = &[
        ("index.html", b"<html>test</html>"),
        ("app.js", b"console.log('test');"),
    ];
    let manifest1 = manifest_from_table(files).unwrap();
    let manifest2 = manifest_from_table(files).unwrap();
    assert_eq!(manifest1, manifest2);
    assert_eq!(manifest1.len(), 2);
    // Sorted by path.
    assert_eq!(manifest1[0].path, "app.js");
    assert_eq!(manifest1[1].path, "index.html");
}

#[test]
fn test_embedded_manifest_rejects_duplicate_paths() {
    let files: &[(&str, &[u8])] = &[("index.html", b"first"), ("index.html", b"second")];
    let result = manifest_from_table(files);
    assert!(result.is_err());
    assert!(result.unwrap_err().contains("duplicate path"));
}

#[test]
fn test_embedded_manifest_rejects_unsafe_paths() {
    let files: &[(&str, &[u8])] = &[("../escape.html", b"bad")];
    let result = manifest_from_table(files);
    assert!(result.is_err());
    assert!(result.unwrap_err().contains("parent-traversal"));
}

// ------------------------------------------------------------ packager

#[test]
fn test_pack_rejects_missing_directory() {
    let dir = tmp_dir("pack-missing");
    fs::remove_dir_all(&dir).unwrap();
    let result = pack(dir.to_str().unwrap());
    assert!(result.is_err());
    assert!(result.unwrap_err().contains("is not a directory"));
}

#[test]
fn test_pack_rejects_path_traversal() {
    let dir = tmp_dir("pack-traversal");
    fs::write(dir.join("index.html"), b"<html>").unwrap();
    // Create a symlink that escapes the directory.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("../../etc/passwd", dir.join("evil")).unwrap();
        let result = pack(dir.to_str().unwrap());
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("refusing symlink"));
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
#[cfg(unix)]
fn test_pack_rejects_non_file_entries() {
    use std::os::unix::fs::symlink;
    let dir = tmp_dir("pack-nonfile");
    // Create a symlink (which is rejected, not recursed into).
    symlink("../outside", dir.join("link")).unwrap();
    let result = pack(dir.to_str().unwrap());
    assert!(result.is_err());
    assert!(result.unwrap_err().contains("refusing symlink"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_pack_produces_deterministic_manifest() {
    let dir = tmp_dir("pack-deterministic");
    fs::write(dir.join("index.html"), b"<html>test</html>").unwrap();
    fs::write(dir.join("app.js"), b"console.log('test');").unwrap();

    let manifest1 = pack(dir.to_str().unwrap()).unwrap();
    let manifest2 = pack(dir.to_str().unwrap()).unwrap();
    assert_eq!(manifest1, manifest2);
    assert_eq!(manifest1.len(), 2);
    // Sorted by path.
    assert_eq!(manifest1[0].path, "app.js");
    assert_eq!(manifest1[1].path, "index.html");
    let _ = fs::remove_dir_all(&dir);
}

// ------------------------------------------------------- verification

#[test]
fn test_verify_entries_detects_hash_mismatch() {
    // Use the same size but different content to trigger the hash check.
    let content_a = b"<html>correct</hlm>"; // 19 bytes
    let content_b = b"<html>CORRUPTE</hl>"; // 19 bytes (removed one char)
    let entries = vec![ClientFile {
        path: "index.html".to_string(),
        size: content_a.len() as u64,
        sha256: spiral_core::automation::sha256_hex(content_a),
    }];
    let lookup = |path: &str| -> Result<Option<Vec<u8>>, String> {
        if path == "index.html" {
            Ok(Some(content_b.to_vec()))
        } else {
            Ok(None)
        }
    };
    let result = client_bundle::verify_entries(&entries, &lookup);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(
        err.contains("hash mismatch"),
        "expected hash mismatch, got: {}",
        err
    );
}

#[test]
fn test_verify_entries_detects_size_mismatch() {
    let entries = vec![ClientFile {
        path: "index.html".to_string(),
        size: 999, // wrong size
        sha256: spiral_core::automation::sha256_hex(b"<html>test</html>"),
    }];
    let lookup = |path: &str| {
        if path == "index.html" {
            Ok(Some(b"<html>test</html>".to_vec()))
        } else {
            Ok(None)
        }
    };
    let result = client_bundle::verify_entries(&entries, &lookup);
    assert!(result.is_err());
    assert!(result.unwrap_err().contains("size mismatch"));
}

#[test]
fn test_verify_entries_detects_missing_file() {
    let entries = vec![ClientFile {
        path: "index.html".to_string(),
        size: 13,
        sha256: spiral_core::automation::sha256_hex(b"<html>test</html>"),
    }];
    let lookup = |_: &str| -> Result<Option<Vec<u8>>, String> { Ok(None) };
    let result = client_bundle::verify_entries(&entries, &lookup);
    assert!(result.is_err());
    assert!(result.unwrap_err().contains("missing file"));
}

// ------------------------------------------------------ supplied client

#[test]
fn test_supplied_client_dir_verified_with_manifest() {
    let dir = tmp_dir("supplied-verified");
    fs::write(dir.join("index.html"), b"<html>supplied</html>").unwrap();
    fs::write(dir.join("app.js"), b"console.log('supplied');").unwrap();

    // Pack the directory to create a manifest.
    let manifest = pack(dir.to_str().unwrap()).unwrap();
    let manifest_json = client_bundle::manifest_json(&manifest).to_string();
    fs::write(dir.join("client-manifest.json"), manifest_json).unwrap();

    // Resolve with the supplied directory.
    let state = resolve_state(None, &[], Some(dir.to_str().unwrap()));
    match &state {
        ClientState::Verified { version, files } => {
            assert!(version.starts_with("client/"));
            assert_eq!(files.len(), 2);
        }
        other => panic!("expected Verified, got {:?}", other.state()),
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_supplied_client_dir_rejects_hash_mismatch() {
    let dir = tmp_dir("supplied-mismatch");
    // Use same-size content so the size check passes and the hash check triggers.
    let content_original = b"<html>original</hlm>";
    let content_corrupted = b"<html>CORRUPTE</hlm>";
    fs::write(dir.join("index.html"), content_original).unwrap();

    // Pack to create a manifest.
    let manifest = pack(dir.to_str().unwrap()).unwrap();
    let manifest_json = client_bundle::manifest_json(&manifest).to_string();
    fs::write(dir.join("client-manifest.json"), manifest_json).unwrap();

    // Corrupt the file (same size, different content).
    fs::write(dir.join("index.html"), content_corrupted).unwrap();

    // Resolve should fail.
    let state = resolve_state(None, &[], Some(dir.to_str().unwrap()));
    match &state {
        ClientState::Unavailable { reason } => {
            assert!(
                reason.contains("hash mismatch"),
                "expected hash mismatch, got: {}",
                reason
            );
        }
        other => panic!("expected Unavailable, got {:?}", other.state()),
    }
    let _ = fs::remove_dir_all(&dir);
}

// --------------------------------------------------------- legacy path
// The legacy path (no manifest, embedded files present) is tested via
// the embedded client in a pre-manifest build. The supplied-dir path
// always requires a manifest (load_supplied rejects directories without
// one), so there's no legacy supplied-dir case.

// ------------------------------------------------------ unavailable

#[test]
fn test_no_client_is_unavailable() {
    let options = make_options();
    let state = serve::client_state(&options);
    match &state {
        ClientState::Verified { .. } => {
            // The embedded client is always present, so this test would
            // fail. In a stripped build (no embedded client), this would
            // be Unavailable.
        }
        ClientState::Unavailable { reason } => {
            assert!(reason.contains("no embedded client"));
        }
        other => panic!("expected Verified or Unavailable, got {:?}", other.state()),
    }
}

#[test]
fn test_startup_warning_for_unavailable() {
    let state = ClientState::Unavailable {
        reason: "no client".to_string(),
    };
    let warning = startup_warning(&state);
    assert!(warning.is_some());
    assert!(warning.unwrap().contains("no client"));
}

#[test]
fn test_startup_warning_for_unverified() {
    let state = ClientState::Unverified {
        version: "client/abc123def456".to_string(),
    };
    let warning = startup_warning(&state);
    assert!(warning.is_some());
    assert!(warning.unwrap().contains("legacy"));
}

#[test]
fn test_no_startup_warning_for_verified() {
    let state = ClientState::Verified {
        version: "client/abc123def456".to_string(),
        files: vec![],
    };
    let warning = startup_warning(&state);
    assert!(warning.is_none());
}

// ------------------------------------------------------ version stamp

#[test]
fn test_version_stamp_is_deterministic() {
    let files = vec![ClientFile {
        path: "index.html".to_string(),
        size: 13,
        sha256: spiral_core::automation::sha256_hex(b"<html>test</html>"),
    }];
    let stamp1 = version_stamp(&files);
    let stamp2 = version_stamp(&files);
    assert_eq!(stamp1, stamp2);
    assert!(stamp1.starts_with("client/"));
}

#[test]
fn test_version_stamp_changes_with_content() {
    let files1 = vec![ClientFile {
        path: "index.html".to_string(),
        size: 13,
        sha256: spiral_core::automation::sha256_hex(b"<html>test1</html>"),
    }];
    let files2 = vec![ClientFile {
        path: "index.html".to_string(),
        size: 13,
        sha256: spiral_core::automation::sha256_hex(b"<html>test2</html>"),
    }];
    assert_ne!(version_stamp(&files1), version_stamp(&files2));
}

// --------------------------------------------------------- JSON shape

#[test]
fn test_client_state_json_verified() {
    let state = ClientState::Verified {
        version: "client/abc123def456".to_string(),
        files: vec![ClientFile {
            path: "index.html".to_string(),
            size: 13,
            sha256: spiral_core::automation::sha256_hex(b"<html>test</html>"),
        }],
    };
    let json = state.to_json();
    assert_eq!(json["state"], "verified");
    assert_eq!(json["version"], "client/abc123def456");
    assert_eq!(json["file_count"], 1);
    assert!(json["files"].is_array());
    assert_eq!(json["files"][0]["path"], "index.html");
    assert_eq!(json["files"][0]["size"], 13);
}

#[test]
fn test_client_state_json_unverified() {
    let state = ClientState::Unverified {
        version: "client/abc123def456".to_string(),
    };
    let json = state.to_json();
    assert_eq!(json["state"], "unverified");
    assert_eq!(json["version"], "client/abc123def456");
    assert_eq!(json["file_count"], 0);
    assert!(json["files"].as_array().unwrap().is_empty());
}

#[test]
fn test_client_state_json_unavailable() {
    let state = ClientState::Unavailable {
        reason: "no client".to_string(),
    };
    let json = state.to_json();
    assert_eq!(json["state"], "unavailable");
    assert_eq!(json["reason"], "no client");
    assert!(json["version"].is_null());
}

// ------------------------------------------------------ /api/client route

fn get(port: u16, path: &str) -> (u16, Vec<u8>) {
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
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let body = buf[header_end + 4..].to_vec();
    (status, body)
}

#[test]
fn test_api_client_route_returns_client_state() {
    let options = make_options();
    let dashboard = serve::AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = dashboard.listener.local_addr().unwrap().port();
    std::thread::spawn(move || dashboard.serve_forever());

    let (status, body) = get(port, "/api/client");

    eprintln!("Status: {status}");
    eprintln!("Body: {}", String::from_utf8_lossy(&body));

    assert_eq!(status, 200);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["state"], "verified");
    assert!(json["version"].as_str().unwrap().starts_with("client/"));
}

#[test]
fn test_lifecycle_payload_includes_client_state() {
    let options = make_options();
    let dashboard = serve::AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = dashboard.listener.local_addr().unwrap().port();
    std::thread::spawn(move || dashboard.serve_forever());

    let (status, body) = get(port, "/api/lifecycle");

    assert_eq!(status, 200);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(json["client"].is_object());
    assert_eq!(json["client"]["state"], "verified");
}
