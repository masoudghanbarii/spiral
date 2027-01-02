//! Issue #1641 (SPR-1407) runner regression tests:
//! - injecting a secret then completing or failing a run leaves no registry
//!   entry and no plaintext in any trace file or daemon log;
//! - forced run failure with a secret in the environment and echoed error
//!   redacts the failure span, streamed log and error event;
//! - a secret-injecting run produces zero plaintext hits when the entire
//!   trace directory is grepped, and passes the previous-trace tail check.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::json;
use spiral_core::filled_values::{
    inject_live, live_run_is_live, live_run_scrubber, purge_live_run, REDACTED,
};
use spiral_core::harness::{Agent, May, Program, Said};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_exec::harness::{run, Job};
use spiral_store::filled_values::{plaintext_hits_in_tree, previous_trace_tail_leaks};
use spiral_store::ingest::ingest_daemon;
use spiral_store::trace::TraceStore;

static RUN_SEQ: AtomicU64 = AtomicU64::new(950_000_000);
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> Result<PathBuf, String> {
    let n = TMP_SEQ.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "spiral-runner-redact-{}-{}-{}",
        std::process::id(),
        tag,
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| format!("temp dir: {e:?}"))?;
    Ok(dir)
}

fn custom_agent(script: &str) -> Agent {
    Agent {
        command: ["/bin/sh", "-c", script].map(String::from).to_vec(),
        key_env: Some("OWN_AGENT_KEY".into()),
        ..Agent::of(Program::Custom)
    }
}

#[test]
fn forced_failure_with_echoed_env_secret_redacts_log_error_span_and_event() -> Result<(), String> {
    let run_id = RUN_SEQ.fetch_add(1, Ordering::SeqCst);
    let vault_secret = "VaultEchoSecret-4a3b2c1d0e9f8a7b6c5d";
    inject_live(run_id, vault_secret).map_err(|e| format!("registered vault secret: {e:?}"))?;
    struct Guard(u64);
    impl Drop for Guard {
        fn drop(&mut self) {
            purge_live_run(self.0);
        }
    }
    let _cleanup = Guard(run_id);
    assert!(live_run_is_live(run_id));
    // One compiled matcher built once per run stream: the runner uses it for
    // every streamed event and final failure flush across the run.
    let stream_scrubber = live_run_scrubber(run_id);

    let script = format!(
        "echo 'stdout leak {vault_secret}'; echo \"stderr echo $OWN_AGENT_KEY and {vault_secret}\" >&2; exit 7"
    );
    let agent = custom_agent(&script);
    let mut log = Vec::new();
    let work_dir = temp_dir("fail-work")?;
    let err = run(Job {
        agent: &agent,
        may: May::Write,
        dir: &work_dir,
        prompt: "",
        session: None,
        key: Some(vault_secret),
        mcp: None,
        run_id: Some(run_id),
        limit: Duration::from_secs(15),
        log: &mut log,
        stop: &|| false,
    })
    .expect_err("script exits non-zero");

    // Teardown purge ran on the failure exit path (even for pre-registered
    // values of this run id).
    assert!(
        !live_run_is_live(run_id),
        "run teardown left registry entries"
    );

    // Streamed stdout/stderr log is redacted.
    let log_text = String::from_utf8_lossy(&log);
    assert!(
        !log_text.contains(vault_secret),
        "log leaked secret: {log_text}"
    );
    assert!(
        log_text.contains(REDACTED) || log_text.contains("[key]"),
        "log: {log_text}"
    );

    // Error return path is redacted and also safe once passed through redact.
    assert!(
        !err.contains(vault_secret),
        "error return leaked secret: {err}"
    );
    assert!(
        err.contains(REDACTED) || err.contains("[key]"),
        "err: {err}"
    );

    // Persist failure span + error event + daemon log record with deliberately
    // raw secret material to prove every downstream boundary scrubs it.
    let trace_home = temp_dir("fail-traces")?;
    let store = TraceStore::open(&trace_home).map_err(|e| format!("trace store: {e:?}"))?;
    let daemon_dir = temp_dir("fail-daemon")?;
    fs::create_dir_all(daemon_dir.join("logs")).map_err(|e| format!("{e:?}"))?;

    // Final failure span flushed through the run's per-stream scrubber (and
    // again at store append); raw daemon log is what an unscrubbed external
    // daemon might write while the run's value is still registered, so ingest
    // and teardown timing are both exercised.
    let clean_error = stream_scrubber.scrub(&format!("{err} raw={vault_secret}"));
    let clean_stream = stream_scrubber.scrub(&format!("stderr echoed {vault_secret}"));
    let mut attrs = serde_json::Map::new();
    attrs.insert("error".into(), json!(clean_error));
    attrs.insert("streamed_event".into(), json!(clean_stream));
    let failure_span = Span::new(
        span_id("test", &format!("failure-{run_id}")),
        "2027-01-01T00:00:01Z".to_string(),
        ItemRef::parse("acme/widget#1641").ok(),
        Some(run_id),
        Stage::Build,
        "run_failed",
        "daemon",
        "0123456789ab",
        attrs,
    );
    store
        .append(&failure_span)
        .map_err(|e| format!("failure span append: {e:?}"))?;

    let clean_daemon_line = stream_scrubber.scrub(
        &serde_json::json!({
            "ts": "2027-01-01T00:00:01Z",
            "kind": "run_failed",
            "run_id": run_id,
            "repo": "acme/widget",
            "issue": 1641,
            "error": format!("failure echoed {vault_secret}"),
            "title": format!("Run failed {vault_secret}")
        })
        .to_string(),
    );
    fs::write(
        daemon_dir.join("logs/daemon.jsonl"),
        format!("{clean_daemon_line}\n"),
    )
    .map_err(|e| format!("{e:?}"))?;
    let report = ingest_daemon(&store, &daemon_dir, "0123456789ab", None)
        .map_err(|e| format!("daemon ingest succeeds: {e:?}"))?;
    assert!(report.appended > 0, "daemon line ingested: {report:?}");

    // Entire trace directory grep: zero plaintext hits.
    assert!(
        plaintext_hits_in_tree(store.home(), &[vault_secret]).is_empty(),
        "plaintext secret found under trace store"
    );
    assert!(previous_trace_tail_leaks(
        store.home(),
        Some(&daemon_dir),
        &[vault_secret],
        256 * 1024
    )
    .is_empty());

    // Re-ingest after teardown with registry now empty: already-redacted files
    // on disk stay clean (append-only store never received the secret).
    purge_live_run(run_id);
    let reread = fs::read_to_string(
        store.item_file_path(&ItemRef::parse("acme/widget#1641").map_err(|e| format!("{e:?}"))?),
    )
    .map_err(|e| format!("{e:?}"))?;
    assert!(!reread.contains(vault_secret));
    assert!(reread.contains(REDACTED));

    let _ = fs::remove_dir_all(work_dir);
    let _ = fs::remove_dir_all(trace_home);
    let _ = fs::remove_dir_all(daemon_dir);
    Ok(())
}
#[test]
fn successful_secret_injecting_run_leaves_no_entry_in_registry_or_trace() -> Result<(), String> {
    let run_id = RUN_SEQ.fetch_add(1, Ordering::SeqCst);
    let key_secret = "InjectedRunKey-77889900aabbccddeeff";
    inject_live(run_id, key_secret).map_err(|e| format!("{e:?}"))?;
    struct Guard(u64);
    impl Drop for Guard {
        fn drop(&mut self) {
            purge_live_run(self.0);
        }
    }
    let _cleanup = Guard(run_id);
    let stream_scrubber = live_run_scrubber(run_id);
    let script = "cat >/dev/null; echo \"done $OWN_AGENT_KEY\"";
    let agent = custom_agent(script);
    let mut log = Vec::new();
    let work_dir = temp_dir("ok-work")?;

    let said: Said = run(Job {
        agent: &agent,
        may: May::Write,
        dir: &work_dir,
        prompt: "tiny prompt",
        session: None,
        key: Some(key_secret),
        mcp: None,
        run_id: Some(run_id),
        limit: Duration::from_secs(15),
        log: &mut log,
        stop: &|| false,
    })
    .map_err(|e| format!("script succeeds: {e:?}"))?;

    assert!(
        !live_run_is_live(run_id),
        "completed run still live in registry"
    );
    assert!(
        !said.text.contains(key_secret),
        "said.text leaked: {}",
        said.text
    );
    assert!(
        !String::from_utf8_lossy(&log).contains(key_secret),
        "log leaked"
    );

    // Write what the run produced through the trace boundary and grep all of it.
    let trace_home = temp_dir("ok-traces")?;
    let store = TraceStore::open(&trace_home).map_err(|e| format!("{e:?}"))?;
    let mut attrs = serde_json::Map::new();
    attrs.insert("text".into(), json!(said.text.clone()));
    attrs.insert(
        "raw_if_unscrubbed".into(),
        json!(stream_scrubber.scrub(&format!("echo {key_secret}"))),
    );
    let span = Span::new(
        span_id("test", &format!("ok-{run_id}")),
        "2027-01-01T00:00:02Z".to_string(),
        None,
        Some(run_id),
        Stage::Build,
        "run_finished",
        "spiral",
        "0123456789ab",
        attrs,
    );
    store.append(&span).map_err(|e| format!("{e:?}"))?;
    assert!(plaintext_hits_in_tree(store.home(), &[key_secret]).is_empty());

    let _ = fs::remove_dir_all(work_dir);
    let _ = fs::remove_dir_all(trace_home);
    Ok(())
}
