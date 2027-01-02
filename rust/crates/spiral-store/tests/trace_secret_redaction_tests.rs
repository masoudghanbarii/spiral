//! Issue #1641 (SPR-1407) store-boundary regression tests:
//! - spans scrubbed of vault-filled values before JSONL append;
//! - title, URL, base64 and truncated fragments redacted in trace files;
//! - capture refusal while filled values are live records a neutral span
//!   and stores no frame;
//! - previous-trace tail self-check and whole-directory grep find zero hits.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::json;
use spiral_core::filled_values::{
    base64_encode, inject_live, purge_live_run, FilledValuesRegistry, CAPTURE_REFUSAL_KIND,
    DEFAULT_MIN_SECRET_LEN, REDACTED,
};
use spiral_core::span::{parse_line, span_id, ItemRef, Span, Stage};
use spiral_store::filled_values::{
    append_refusal_to_daemon_log, inject_env_audited, plaintext_hits_in_tree,
    previous_trace_tail_leaks,
};
use spiral_store::trace::TraceStore;

static RUN_SEQ: AtomicU64 = AtomicU64::new(910_000_000);
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct LiveRunGuard(u64);
impl Drop for LiveRunGuard {
    fn drop(&mut self) {
        purge_live_run(self.0);
    }
}

fn next_run() -> u64 {
    RUN_SEQ.fetch_add(1, Ordering::SeqCst)
}

fn temp_home(tag: &str) -> Result<PathBuf, String> {
    let n = TMP_SEQ.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "spiral-store-redact-{}-{}-{}",
        std::process::id(),
        tag,
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| format!("temp home: {e:?}"))?;
    Ok(dir)
}

fn make_span(
    tag: &str,
    run: u64,
    item: Option<ItemRef>,
    attrs: serde_json::Map<String, serde_json::Value>,
) -> Span {
    Span::new(
        span_id("test", &format!("{tag}-{run}-{attrs:?}")),
        "2027-01-01T00:00:00Z".to_string(),
        item,
        Some(run),
        Stage::Build,
        "run_event",
        "spiral",
        "0123456789ab",
        attrs,
    )
}

fn read_all_spans(store: &TraceStore) -> Vec<Span> {
    let mut out = Vec::new();
    for entry in walk_files(store.home()) {
        if entry.extension().is_some_and(|e| e == "jsonl") {
            if let Ok(text) = fs::read_to_string(entry) {
                for line in text.lines() {
                    if let Ok(span) = parse_line(line) {
                        out.push(span);
                    }
                }
            }
        }
    }
    out
}

fn walk_files(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                files.extend(walk_files(&p));
            } else {
                files.push(p);
            }
        }
    }
    files
}

#[test]
fn span_ingest_redacts_raw_title_url_truncated_and_base64_before_jsonl() -> Result<(), String> {
    let home = temp_home("append")?;
    let store = TraceStore::open(&home).map_err(|e| format!("store opens: {e:?}"))?;
    let run_id = next_run();
    let _guard = LiveRunGuard(run_id);
    let secret = "Sp4nSecret-Zx9y8w7v6u5t4s3r2q1p";
    let half = &secret[..secret.len() / 2];
    let b64 = base64_encode(secret.as_bytes());
    inject_live(run_id, secret).map_err(|e| format!("registered live: {e:?}"))?;

    let item = ItemRef::parse("acme/widget#1641").map_err(|e| format!("{e:?}"))?;
    let mut attrs = serde_json::Map::new();
    attrs.insert(
        "title".into(),
        json!(format!("Build window — token {secret}")),
    );
    attrs.insert(
        "url".into(),
        json!(format!("https://ci.example/run?t={secret}")),
    );
    attrs.insert(
        "body".into(),
        json!(format!("raw={secret} half={half} b64={b64}")),
    );
    attrs.insert("nested".into(), json!({ "log": ["clean", secret] }));

    let mut span = make_span("ingest-secret", run_id, Some(item.clone()), attrs);
    span.extensions
        .insert("note".into(), json!(format!("ext {secret}")));
    store
        .append(&span)
        .map_err(|e| format!("append succeeds: {e:?}"))?;

    let files = walk_files(store.home());
    assert!(!files.is_empty(), "span was written");
    for file in files {
        let content = fs::read_to_string(&file).map_err(|e| format!("{e:?}"))?;
        assert!(
            !content.contains(secret),
            "plaintext in {}: {content}",
            file.display()
        );
        assert!(
            !content.contains(half),
            "half fragment in {}",
            file.display()
        );
        assert!(!content.contains(&b64), "base64 in {}", file.display());
        assert!(
            content.contains(REDACTED),
            "marker missing in {}",
            file.display()
        );
    }

    // Startup self-check on previous trace tail finds nothing persisted.
    assert!(previous_trace_tail_leaks(store.home(), None, &[secret, half], 64 * 1024).is_empty());
    assert!(plaintext_hits_in_tree(store.home(), &[secret, half]).is_empty());

    // Scrubbed span round-trips and stays schema-valid.
    let read_back = store.read_item(&item);
    assert!(read_back
        .spans
        .iter()
        .any(|s| serde_json::to_string(&s.attrs)
            .unwrap_or_default()
            .contains(REDACTED)));
    Ok(())
}
#[test]
fn short_secret_refusal_audits_to_daemon_log_and_ingests_cleanly() -> Result<(), String> {
    let daemon_dir = temp_home("daemon-audit")?;
    let store_home = temp_home("daemon-audit-store")?;
    let store = TraceStore::open(&store_home).map_err(|e| format!("store: {e:?}"))?;
    let run_id = next_run();
    let mut registry = FilledValuesRegistry::new();
    let short = "xy7";
    let mut env = Vec::new();
    assert!(inject_env_audited(
        &mut registry,
        run_id,
        &mut env,
        "TOK",
        short,
        Some(&daemon_dir),
        "2027-01-01T00:00:00Z",
    )
    .is_err());
    assert!(env.is_empty(), "short secret was injected into env");

    // Standalone audit helper also works with default-length refusals.
    let err = registry
        .inject(run_id, "shorty")
        .expect_err("default min length refuses short value");
    assert_eq!(err.min_len, DEFAULT_MIN_SECRET_LEN);
    append_refusal_to_daemon_log(&daemon_dir, "2027-01-01T00:00:01Z", run_id, &err)
        .map_err(|e| format!("{e:?}"))?;

    let log_content =
        fs::read_to_string(daemon_dir.join("logs/daemon.jsonl")).map_err(|e| format!("{e:?}"))?;
    assert!(!log_content.contains(short));
    assert!(!log_content.contains("shorty"));
    for log_line in log_content.lines() {
        let span = spiral_core::ingest_daemon::daemon_line_to_span(log_line, "0123456789ab", None)
            .map_err(|e| format!("{e:?}"))?
            .ok_or_else(|| "daemon line yields a span".to_string())?;
        span.validate().map_err(|e| format!("{e:?}"))?;
        store.append(&span).map_err(|e| format!("{e:?}"))?;
    }

    assert!(plaintext_hits_in_tree(&store_home, &[short, "shorty"]).is_empty());
    assert!(plaintext_hits_in_tree(&daemon_dir, &[short, "shorty"]).is_empty());
    assert!(previous_trace_tail_leaks(
        &store_home,
        Some(&daemon_dir),
        &[short, "shorty"],
        64 * 1024,
    )
    .is_empty());
    let _ = fs::remove_dir_all(daemon_dir);
    let _ = fs::remove_dir_all(store_home);
    Ok(())
}

#[test]
fn previous_trace_tail_self_check_and_whole_tree_grep() -> Result<(), String> {
    let home = temp_home("tail-check")?;
    let traces = home.join("traces");
    fs::create_dir_all(&traces).map_err(|e| format!("{e:?}"))?;
    let clean_file = traces.join("clean.jsonl");
    fs::write(&clean_file, b"{\"kind\":\"ok\",\"msg\":\"clean\"}\n")
        .map_err(|e| format!("{e:?}"))?;

    let needles = ["NeverPersistThisSecret9f8e7d6c"];
    assert!(previous_trace_tail_leaks(&home, None, &needles, 64 * 1024).is_empty());
    assert!(plaintext_hits_in_tree(&home, &needles).is_empty());

    fs::write(
        traces.join("leak.jsonl"),
        b"{\"msg\":\"NeverPersistThisSecret9f8e7d6c\"}\n",
    )
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(
        previous_trace_tail_leaks(&home, None, &needles, 64 * 1024),
        vec![traces.join("leak.jsonl")]
    );
    assert_eq!(
        plaintext_hits_in_tree(&home, &needles),
        vec![traces.join("leak.jsonl")]
    );

    // Tail window only scans the last `tail_bytes`: a hit past the window is
    // not reported by the tail check, while the whole-tree grep still finds it.
    let mut big = vec![b'x'; 4096];
    big.extend_from_slice(b"\n");
    let mut line = b"{\"msg\":\"NeverPersistThisSecret9f8e7d6c\"}\n".to_vec();
    line.extend_from_slice(&big);
    fs::write(traces.join("head-only.jsonl"), &line).map_err(|e| format!("{e:?}"))?;
    let tail_hits = previous_trace_tail_leaks(&home, None, &needles, 64);
    assert!(!tail_hits.contains(&traces.join("head-only.jsonl")));
    assert!(plaintext_hits_in_tree(&home, &needles).contains(&traces.join("head-only.jsonl")));

    let _ = fs::remove_dir_all(&home);
    Ok(())
}
#[test]
fn capture_refused_while_values_live_stores_no_frame_and_records_span() -> Result<(), String> {
    let home = temp_home("capture")?;
    let store = TraceStore::open(&home).map_err(|e| format!("store: {e:?}"))?;
    let run_id = 919_001;
    let frame_path = home.join("captures").join("frame-1.png");

    let mut registry = FilledValuesRegistry::new();
    registry
        .inject(run_id, "CapLiveSecret9f8e7d6c5b4a")
        .map_err(|e| format!("{e:?}"))?;

    let stored = store
        .store_capture_frame(
            &registry,
            run_id,
            &frame_path,
            "2027-01-01T00:00:00Z",
            "0123456789ab",
            || Ok(b"PNG-FRAME-BYTES".to_vec()),
        )
        .map_err(|e| format!("capture gate runs: {e:?}"))?;
    assert!(!stored, "capture was stored while filled values live");
    assert!(!frame_path.exists(), "frame file exists on disk");

    let spans = read_all_spans(&store);
    assert_eq!(
        spans
            .iter()
            .filter(|s| s.kind == CAPTURE_REFUSAL_KIND)
            .count(),
        1,
        "expected exactly one refusal span, got {spans:?}"
    );
    assert!(plaintext_hits_in_tree(store.home(), &["CapLiveSecret"]).is_empty());

    // After teardown purge the same capture succeeds (positive control).
    registry.end_run(run_id);
    let stored_after = store
        .store_capture_frame(
            &registry,
            run_id,
            &frame_path,
            "2027-01-01T00:00:05Z",
            "0123456789ab",
            || Ok(b"PNG-FRAME-BYTES".to_vec()),
        )
        .map_err(|e| format!("{e:?}"))?;
    assert!(stored_after);
    assert_eq!(
        fs::read(&frame_path).map_err(|e| format!("{e:?}"))?,
        b"PNG-FRAME-BYTES"
    );
    Ok(())
}
#[test]
fn injecting_then_completing_a_run_leaves_no_entry_or_trace_residue() -> Result<(), String> {
    let home = temp_home("lifecycle")?;
    let store = TraceStore::open(&home).map_err(|e| format!("store: {e:?}"))?;
    let run_id = next_run();
    let secret = "RunLifecycleSecret-1122334455667788aabb";

    inject_live(run_id, secret).map_err(|e| format!("{e:?}"))?;
    assert!(spiral_core::filled_values::live_run_is_live(run_id));

    let item = ItemRef::parse("acme/widget#1642").map_err(|e| format!("{e:?}"))?;
    let span = make_span(
        "run-output",
        run_id,
        Some(item),
        json!({ "output": format!("agent printed {secret}") })
            .as_object()
            .ok_or_else(|| "attrs object".to_string())?
            .clone(),
    );
    store.append(&span).map_err(|e| format!("{e:?}"))?;

    // Run teardown purges the in-memory registry entry.
    assert_eq!(purge_live_run(run_id), 1);
    assert!(!spiral_core::filled_values::live_run_is_live(run_id));

    // Whole trace directory grep and tail self-check find zero plaintext hits.
    assert!(plaintext_hits_in_tree(store.home(), &[secret]).is_empty());
    assert!(previous_trace_tail_leaks(store.home(), None, &[secret], 128 * 1024).is_empty());
    Ok(())
}

#[test]
fn live_secrets_scrub_only_their_own_run_at_ingest() -> Result<(), String> {
    let home = temp_home("cross-run")?;
    let store = TraceStore::open(&home).map_err(|e| format!("store opens: {e:?}"))?;
    let run_a = next_run();
    let run_b = next_run();
    let secret_a = "ServeBodySecret-abcdef0123456789Z";
    inject_live(run_a, secret_a).map_err(|e| format!("registered live: {e:?}"))?;
    let _guard = LiveRunGuard(run_a);

    // Marker text sharing a 6-char fragment (`abcdef`) with `secret_a`:
    // neither another run's span nor a run-less span may be rewritten by it,
    // and the pure `redact` function itself stays independent of live state.
    let shared = "<!-- spiral:signature:abcd1234abcdef01 -->";
    let obj = |v: serde_json::Value| {
        v.as_object()
            .cloned()
            .ok_or_else(|| "attrs object".to_string())
    };
    let span_a = make_span(
        "run-a",
        run_a,
        None,
        obj(json!({ "body": format!("{shared} {secret_a}") }))?,
    );
    let span_b = make_span("run-b", run_b, None, obj(json!({ "body": shared }))?);
    let mut fleet = make_span("fleet", run_a, None, obj(json!({ "body": shared }))?);
    fleet.run = None;

    store
        .append(&span_a)
        .map_err(|e| format!("append A: {e:?}"))?;
    store
        .append(&span_b)
        .map_err(|e| format!("append B: {e:?}"))?;
    store
        .append(&fleet)
        .map_err(|e| format!("append fleet: {e:?}"))?;

    let spans = read_all_spans(&store);
    let body_of = |id: &str| -> String {
        spans
            .iter()
            .find(|s| s.id == id)
            .and_then(|s| s.attrs.get("body"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let body_a = body_of(&span_a.id);
    assert!(
        !body_a.contains(secret_a)
            && !body_a.contains("ServeBodySecret")
            && body_a.contains(REDACTED),
        "run A span not redacted: {body_a}"
    );
    assert_eq!(body_of(&span_b.id), shared, "other run's span rewritten");
    assert_eq!(body_of(&fleet.id), shared, "run-less span rewritten");
    assert_eq!(
        spiral_core::redact::redact(secret_a),
        secret_a,
        "pure redact() must not depend on live registry state"
    );
    Ok(())
}
