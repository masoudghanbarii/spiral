//! Regression tests for issue #1641 (SPR-1407): in-memory filled-values
//! registry, fragment-aware linear scrubber, multi-encoding redaction,
//! minimum-length refusal auditing, capture refusal and trace self-checks.

use std::cell::Cell;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use serde_json::Value;
use spiral_core::filled_values::{
    append_refusal_to_daemon_log, base64_encode, capture_refusal_span, format_rfc3339_utc,
    html_escape, percent_encode, plaintext_hits_in_tree, CaptureOutcome, FilledValuesRegistry,
    Scrubber, DEFAULT_MIN_SECRET_LEN, REDACTED, SECRET_REFUSAL_KIND,
};
use spiral_core::ingest_daemon::daemon_line_to_span;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> Result<PathBuf, String> {
    let n = TMP_SEQ.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "spiral-filled-{}-{}-{}",
        std::process::id(),
        tag,
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| format!("temp dir: {e:?}"))?;
    Ok(dir)
}

// Issue re-exports REDACTED via redact; keep a local alias check below.
const _: &str = REDACTED;

#[test]
fn registry_is_memory_only_keyed_by_run_and_purged_at_teardown() -> Result<(), String> {
    let mut registry = FilledValuesRegistry::new();
    let run_a = 10_001;
    let run_b = 10_002;
    let secret_a = "vaultKeyA-9f8e7d6c5b4a3c2d";
    let secret_b = "vaultKeyB-1a2b3c4d5e6f7a8b";

    registry
        .inject(run_a, secret_a)
        .map_err(|e| format!("valid secret: {e:?}"))?;
    registry
        .inject(run_b, secret_b)
        .map_err(|e| format!("valid secret: {e:?}"))?;
    assert_eq!(registry.values_for_run(run_a), vec![secret_a.to_string()]);
    assert!(registry.is_run_live(run_a));
    assert_eq!(registry.live_count(), 2);

    // Debug formatting must never print secret plaintext.
    let debug = format!("{registry:?}");
    assert!(!debug.contains(secret_a), "Debug leaked: {debug}");
    assert!(!debug.contains(secret_b), "Debug leaked: {debug}");

    // Teardown of run A purges only run A's entries.
    registry.end_run(run_a);
    assert!(!registry.is_run_live(run_a));
    assert!(registry.values_for_run(run_a).is_empty());
    assert!(registry.is_run_live(run_b));
    assert_eq!(registry.live_count(), 1);

    registry.purge_run(run_b);
    assert_eq!(registry.live_count(), 0);
    assert!(registry.is_empty());
    Ok(())
}
#[test]
fn truncated_half_prefix_suffix_and_interior_are_redacted() -> Result<(), String> {
    let secret = "skVault9f8e7d6c5b4a3a2b1c0d9e8f7a6b";
    let registry_values = vec![secret.to_string()];
    let scrubber = Scrubber::new(registry_values, 6);

    let half = secret.len() / 2;
    let cases = [
        ("first half", &secret[..half]),
        ("second half (suffix)", &secret[half..]),
        ("short prefix", &secret[..12]),
        ("interior chunk", &secret[8..24]),
        ("full value", secret),
    ];
    for (label, piece) in cases {
        let payload = format!("run output line: token={piece} end-of-line");
        let out = scrubber.scrub(&payload);
        assert!(out.contains(REDACTED), "{label} not redacted: {out}");
        assert!(!out.contains(piece), "{label} leaked: {out}");
        // No contiguous 8-character fragment of the secret survives.
        for start in 0..=secret.len() - 8 {
            let frag = &secret[start..start + 8];
            assert!(!out.contains(frag), "{label} left fragment {frag}: {out}");
        }
    }

    // Two adjacent pieces merge into one clean marker, never partial tails.
    let adjacent = format!("{}{}", &secret[..15], &secret[15..]);
    assert_eq!(scrubber.scrub(&adjacent), REDACTED);
    Ok(())
}
#[test]
fn multi_encoding_layers_each_redact() -> Result<(), String> {
    // --- Percent-encoded URL query (full and partial encoding) ---
    let url_secret = "vaultp@ss:w0rd/plus+9f8e7d6c5b";
    let scrubber = Scrubber::new([url_secret], 6);
    let pct = percent_encode(url_secret);
    assert_ne!(pct, url_secret);
    let url = format!("https://example.test/callback?access_token={pct}&next=/home");
    let out = scrubber.scrub(&url);
    assert!(out.contains(REDACTED), "percent-encoded leaked: {out}");
    assert!(!out.contains(url_secret), "raw secret leaked: {out}");
    assert!(!out.contains(&pct), "percent string leaked: {out}");

    // Partial percent-encoding (some bytes escaped, some literal) also fails.
    let partial_pct = url_secret.replace(":", "%3A").replace("/", "%2f");
    let out_partial = scrubber.scrub(&format!("https://x.test/?t={partial_pct}"));
    assert!(
        !out_partial.contains("vaultp"),
        "partial pct leaked: {out_partial}"
    );
    assert!(
        !out_partial.contains("w0rd"),
        "partial pct leaked middle: {out_partial}"
    );
    assert!(out_partial.contains(REDACTED));

    // --- HTML-escaped attribute (named entities and numeric entities) ---
    let html_secret = "vault<tok>&\"attr\"9f8e7d6c5b";
    let html_scrubber = Scrubber::new([html_secret], 6);
    let escaped_attr = html_escape(html_secret);
    assert!(escaped_attr.contains("&lt;") && escaped_attr.contains("&quot;"));
    let html = format!("<div class=\"x\" data-cred=\"{escaped_attr}\">ok</div>");
    let html_out = html_scrubber.scrub(&html);
    assert!(
        html_out.contains(REDACTED),
        "html entity leaked: {html_out}"
    );
    assert!(
        !html_out.contains("vault"),
        "html entity left prefix: {html_out}"
    );
    assert!(
        !html_out.contains("&quot;"),
        "attribute escape tail leaked: {html_out}"
    );

    // Numeric character references (hex and decimal) decode and redact too.
    let numeric: String = html_secret
        .chars()
        .map(|c| format!("&#x{:x};", c as u32))
        .collect();
    let num_out = html_scrubber.scrub(&numeric);
    assert_eq!(num_out, REDACTED, "numeric entities leaked: {num_out}");

    // --- JSON-escaped string (raw serialised JSON stays valid JSON) ---
    let json_secret = "vault\"quoted\"\\backslash\u{1}tail9f8e7d6c";
    let json_scrubber = Scrubber::new([json_secret], 6);
    let payload = serde_json::json!({
        "title": format!("Window title {}", json_secret),
        "error": format!("failed token={}", json_secret),
        "ok": true,
        "count": 3
    });
    let raw_json = serde_json::to_string(&payload).map_err(|e| format!("{e:?}"))?;
    let redacted_raw = json_scrubber.scrub(&raw_json);
    let parsed: Value = serde_json::from_str(&redacted_raw)
        .map_err(|e| format!("scrubbed JSON text must remain valid JSON: {e:?}"))?;
    let reencoded = serde_json::to_string(&parsed).map_err(|e| format!("{e:?}"))?;
    assert!(
        reencoded.contains(REDACTED),
        "json secret not redacted: {reencoded}"
    );
    assert!(
        !reencoded.contains("vault"),
        "json secret prefix leaked: {reencoded}"
    );
    assert!(
        !reencoded.contains("backslash"),
        "json secret tail leaked: {reencoded}"
    );
    assert_eq!(parsed["ok"], Value::Bool(true));
    assert_eq!(parsed["count"], Value::from(3));

    // Tree-shaped scrubbing for run views / scorecard values.
    let tree_out = json_scrubber.scrub_json(&payload);
    assert!(serde_json::to_string(&tree_out)
        .map_err(|e| format!("{e:?}"))?
        .contains(REDACTED));
    assert!(!serde_json::to_string(&tree_out)
        .map_err(|e| format!("{e:?}"))?
        .contains("backslash"));

    // --- Base64 of whole value and base64 of prefixes (aligned and not) ---
    let b64_secret = "b64VaultSecret-7f6e5d4c3b2a1908ZzYy";
    let b64_scrubber = Scrubber::new([b64_secret], 6);
    for (label, piece) in [
        ("whole", base64_encode(b64_secret.as_bytes())),
        (
            "prefix multiple of 3",
            base64_encode(&b64_secret.as_bytes()[..15]),
        ),
        (
            "prefix unaligned",
            base64_encode(&b64_secret.as_bytes()[..14]),
        ),
        ("prefix short", base64_encode(&b64_secret.as_bytes()[..10])),
        (
            "suffix base64",
            base64_encode(&b64_secret.as_bytes()[b64_secret.len() - 14..]),
        ),
    ] {
        let body = format!("payload: data={piece} trailing");
        let out = b64_scrubber.scrub(&body);
        assert!(out.contains(REDACTED), "base64 {label} not redacted: {out}");
        assert!(!out.contains(&piece), "base64 {label} leaked: {out}");
    }
    Ok(())
}
#[test]
fn minimum_length_refusal_records_value_free_daemon_audit_entry() -> Result<(), String> {
    let daemon_dir = temp_dir("min-len-audit")?;
    let ts = format_rfc3339_utc(1_767_288_000);
    let short_secret = "Ab1!";
    let mut env = vec![("PATH".to_string(), "/usr/bin".to_string())];

    let mut registry = FilledValuesRegistry::new();
    let run_id = 77_101;
    let refusal = registry
        .inject_env(
            run_id,
            &mut env,
            "VAULT_TOKEN",
            short_secret,
            Some(&daemon_dir),
            &ts,
        )
        .expect_err("too-short secret must be refused");

    assert_eq!(env, vec![("PATH".to_string(), "/usr/bin".to_string())]);
    assert!(!registry.is_run_live(run_id));
    assert_eq!(registry.refusals().len(), 1);
    assert_eq!(refusal.secret_len, short_secret.chars().count());
    assert_eq!(refusal.min_len, DEFAULT_MIN_SECRET_LEN);
    assert!(!format!("{refusal:?}").contains(short_secret));
    assert!(!refusal.to_string().contains(short_secret));

    // Custom minimum threshold is honoured.
    let mut strict = FilledValuesRegistry::with_min_secret_len(24);
    assert!(strict.inject(1, "0123456789012345678901234").is_ok());
    assert!(strict.inject(1, "01234567890123456789012").is_err());
    strict.end_run(1);

    let log_path = daemon_dir.join("logs").join("daemon.jsonl");
    let content =
        fs::read_to_string(&log_path).map_err(|e| format!("daemon log written: {e:?}"))?;
    assert!(content.contains(SECRET_REFUSAL_KIND));
    assert!(
        !content.contains(short_secret),
        "short secret leaked to log: {content}"
    );
    for line in content.lines() {
        let span = daemon_line_to_span(line, "0123456789ab", None)
            .map_err(|e| format!("audit line parses through daemon ingest: {e:?}"))?
            .ok_or_else(|| "audit line produces a span".to_string())?;
        span.validate()
            .map_err(|e| format!("ingested refusal span is schema-valid: {e:?}"))?;
    }

    // Standalone audit helper also works with default-length refusals.
    let mut default_reg = FilledValuesRegistry::new();
    let err = default_reg.inject(run_id, "shorty").unwrap_err();
    append_refusal_to_daemon_log(&daemon_dir, &ts, run_id, &err).map_err(|e| format!("{e:?}"))?;
    let again = fs::read_to_string(&log_path).map_err(|e| format!("{e:?}"))?;
    assert!(!again.contains("shorty"));
    let _ = fs::remove_dir_all(&daemon_dir);
    Ok(())
}
#[test]
fn capture_refusal_emits_valid_neutral_span_and_skips_producer() -> Result<(), String> {
    let mut registry = FilledValuesRegistry::new();
    let run_id = 88_201;
    registry
        .inject(run_id, "captureSecret9f8e7d6c5b4a")
        .map_err(|e| format!("{e:?}"))?;

    let called = Cell::new(false);
    let outcome =
        registry.capture_or_refuse(run_id, "2027-01-01T00:00:00Z", "0123456789ab", || {
            called.set(true);
            Ok(vec![1, 2, 3])
        });
    assert!(!called.get(), "capture producer ran while values live");
    match outcome {
        CaptureOutcome::Refused(span) => {
            assert_eq!(span.kind, "capture_refused");
            assert_eq!(span.run, Some(run_id));
            assert!(span.validate().is_ok());
            let text = serde_json::to_string(&span).map_err(|e| format!("{e:?}"))?;
            assert!(!text.contains("captureSecret"), "{text}");
        }
        CaptureOutcome::Frame(_) => panic!("frame produced while values live"),
    }

    // Even when clear, a frame that cannot be screened is refused.
    registry.end_run(run_id);
    let unscreenable =
        registry.capture_or_refuse(run_id, "2027-01-01T00:00:00Z", "0123456789ab", || {
            Err("screening failed".to_string())
        });
    assert!(matches!(unscreenable, CaptureOutcome::Refused(_)));

    let direct = capture_refusal_span(
        None,
        "2027-01-01T00:00:00Z",
        "0123456789ab",
        "filled_values_live",
    );
    assert!(direct.validate().is_ok());
    Ok(())
}
#[test]
fn linear_scrubber_with_ten_values_redacts_all_and_scales() -> Result<(), String> {
    let secrets: Vec<String> = (0..10)
        .map(|i| format!("VaultTen-{i:02}-q9w8e7r6t5y4u3i2o1p0zXcVbN"))
        .collect();
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let scrubber = Scrubber::new(refs.clone(), 6);
    assert!(scrubber.pattern_count() >= 10);

    let build_payload = |repeats: usize| {
        let mut s = String::new();
        for r in 0..repeats {
            s.push_str("ordinary log line without secrets, title and url text padding ");
            if r % 40 == 0 {
                s.push_str(&secrets[r % secrets.len()]);
                s.push('\n');
            }
        }
        s
    };

    let small = build_payload(256);
    let large = build_payload(2048);
    // Warm up caches/allocator, then measure.
    let warm = scrubber.scrub(&small);
    assert!(warm.contains(REDACTED));

    let t0 = Instant::now();
    let out_small = scrubber.scrub(&small);
    let t_small = t0.elapsed();

    let t1 = Instant::now();
    let out_large = scrubber.scrub(&large);
    let t_large = t1.elapsed();

    for s in &secrets {
        assert!(!out_small.contains(s));
        assert!(!out_large.contains(s));
    }
    // 8x payload size should never cost anywhere near quadratic (64x) time;
    // allow a generous ceiling to stay immune to scheduler jitter in debug.
    assert!(
        t_large.as_secs_f64() < (t_small.as_secs_f64() * 32.0).max(2.0),
        "scrubbing looks non-linear: small={t_small:?}, large={t_large:?}"
    );

    // Ten simultaneous filled values in the in-memory registry scrub via one
    // shared matcher instance for an entire stream of 200 events quickly.
    let mut registry = FilledValuesRegistry::new();
    for (i, s) in secrets.iter().enumerate() {
        registry
            .inject(50_000 + i as u64, s)
            .map_err(|e| format!("{e:?}"))?;
    }
    let stream_scrubber = registry.scrubber();
    let start = Instant::now();
    for n in 0..200 {
        let event = format!(
            "event {n}: {} title={} url=https://t/?q={}",
            secrets[n % 10],
            secrets[(n + 3) % 10],
            percent_encode(&secrets[(n + 5) % 10])
        );
        let clean = stream_scrubber.scrub(&event);
        for s in &secrets {
            assert!(!clean.contains(s));
        }
    }
    assert!(
        start.elapsed().as_secs() < 30,
        "stream scrubbing exceeded linear budget"
    );
    Ok(())
}
#[test]
fn previous_trace_tail_self_check_and_whole_tree_grep() -> Result<(), String> {
    let home = temp_dir("tail-check")?;
    let traces = home.join("traces");
    fs::create_dir_all(&traces).map_err(|e| format!("{e:?}"))?;
    let clean_file = traces.join("clean.jsonl");
    fs::write(&clean_file, b"{\"kind\":\"ok\",\"msg\":\"clean\"}\n")
        .map_err(|e| format!("{e:?}"))?;

    let needles = ["NeverPersistThisSecret9f8e7d6c"];
    assert!(previous_trace_tail_leaks_for(&home, &needles));
    assert!(plaintext_hits_in_tree(&home, &needles).is_empty());

    fs::write(
        traces.join("leak.jsonl"),
        b"{\"msg\":\"NeverPersistThisSecret9f8e7d6c\"}\n",
    )
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(
        spiral_core::filled_values::previous_trace_tail_leaks(&home, None, &needles, 64 * 1024),
        vec![traces.join("leak.jsonl")]
    );
    assert_eq!(
        plaintext_hits_in_tree(&home, &needles),
        vec![traces.join("leak.jsonl")]
    );

    let _ = fs::remove_dir_all(&home);
    Ok(())
}

fn previous_trace_tail_leaks_for(home: &std::path::Path, needles: &[&str]) -> bool {
    spiral_core::filled_values::previous_trace_tail_leaks(home, None, needles, 64 * 1024).is_empty()
}
