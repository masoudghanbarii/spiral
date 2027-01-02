//! Regression tests for issue #5633: one shared redaction routine for
//! diagnostic strings in agent prompts and spans.

use serde_json::{json, Map, Value};
use spiral_core::redact::{
    redact_diagnostic, redact_diagnostic_with_counts, redact_json, redact_span, REDACTED,
};
use spiral_core::redaction::redact_secrets;
use spiral_core::runner::{render_builder_prompt, BuilderJob, RUNNER_PROMPT_MAX_CHARS};
use spiral_core::signatures::render_analysis_prompt;
use spiral_core::span::{span_id, Span, Stage};
use spiral_core::verify::{render_verifier_prompt, Criterion};

const PROVIDER_KEY: &str = "sk-Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6";
const JWT: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6y";
const BEARER_VALUE: &str = "AbCdEf123456GhIj";
const AUTH_LABEL_VALUE: &str = "9f8e7d6c5b4a3c2d1e0f";
const PEM_BODY: &str = "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDxyzSECRETBODY987654321";

fn pem_block() -> String {
    format!("-----BEGIN RSA PRIVATE KEY-----\n{PEM_BODY}\n-----END RSA PRIVATE KEY-----")
}

fn raw_failure_log() -> String {
    format!(
        "CI step failed: provider rejected key={PROVIDER_KEY}\n\
         Authorization: Bearer {BEARER_VALUE}\n\
         standalone bearer {BEARER_VALUE} at edge\n\
         authorization: {AUTH_LABEL_VALUE}\n\
         X-Api-Key: hdrSecret998877\n\
         token value: {JWT}\n\
         {}\n\
         trailing log line after key stays readable",
        pem_block()
    )
}

fn assert_all_four_gone(label: &str, text: &str) {
    for needle in [
        PROVIDER_KEY,
        "Q1w2E3r4T5y6",
        JWT,
        "SflKxwRJSMeKKF2QT4fwpMeJf36POk6y",
        BEARER_VALUE,
        AUTH_LABEL_VALUE,
        PEM_BODY,
        "SECRETBODY987654321",
        "BEGIN RSA PRIVATE KEY",
        "END RSA PRIVATE KEY",
        "hdrSecret998877",
    ] {
        assert!(!text.contains(needle), "{label} leaked {needle:?}:\n{text}");
    }
    assert!(text.contains(REDACTED), "{label} carries no marker: {text}");
}

fn builder_job(body: String) -> BuilderJob {
    BuilderJob {
        repo: "octo/spiral".into(),
        number: 5633,
        issue_url: None,
        title: "CI failure on main".into(),
        state: "open".into(),
        author: "octocat".into(),
        labels: vec!["P0".into()],
        assignees: vec![],
        body: body.clone(),
        event: "issue_comment".into(),
        action: "created".into(),
        comment: Some(("ci-bot".into(), body.clone())),
        follow_up: Some(body),
    }
}

/// Pitfall 1 (raw failure logs in prompts): a builder prompt, a verifier
/// prompt and an analysis prompt built from an error string carrying a
/// provider key, a JWT, a PEM block and bearer values leak none of them.
#[test]
fn prompts_built_from_raw_failure_logs_leak_nothing() {
    let log = raw_failure_log();
    let template =
        "REPO={{repo}}\nTITLE={{title}}\nBODY={{body}}\n{{comment_block}}{{follow_up_block}}";
    let builder_prompt =
        render_builder_prompt(template, &builder_job(log.clone()), RUNNER_PROMPT_MAX_CHARS);
    assert_all_four_gone("builder prompt", &builder_prompt);

    let criteria = vec![Criterion {
        index: 1,
        text: format!("ci passes without token={AUTH_LABEL_VALUE}"),
        checked: false,
    }];
    let verifier_prompt = render_verifier_prompt(
        "Title: {{issue_title}}\nCI:\n{{ci}}\nDiff:\n{{diff}}\nCriteria:\n{{criteria}}",
        &format!("failed build {}", pem_block()),
        &criteria,
        &format!("+ added line\n{log}"),
        &log,
        100_000,
    );
    assert_all_four_gone("verifier prompt", &verifier_prompt);

    let mut attrs = Map::new();
    attrs.insert("stderr".into(), Value::String(log.clone()));
    attrs.insert("nested".into(), json!({ "stdout": log }));
    let sample_span = Span::new(
        span_id("ci", "5633"),
        "2027-01-02T12:00:00Z".into(),
        None,
        Some(7),
        Stage::Verify,
        "ci_failed",
        "ci",
        "abc123def456",
        attrs,
    );
    let analysis_prompt = render_analysis_prompt(
        "SIG={{signature}}\nSAMPLES={{samples}}",
        &log,
        1,
        std::slice::from_ref(&sample_span),
        &["octo/spiral".to_string()],
    );
    assert_all_four_gone("analysis prompt", &analysis_prompt);
    assert!(
        analysis_prompt.contains("trailing log line after key stays readable"),
        "non-secret log tail survives: {analysis_prompt}"
    );
}

/// Pitfall 2 (narrow patterns): hyphenated header forms and non-canonical
/// vendor key shapes — and JWT/bearer forms stricter shapes miss — scrub.
#[test]
fn hyphenated_headers_and_vendor_shapes_are_redacted() {
    let cases = [
        ("X-Api-Key: headerSecretAbc123", "headerSecretAbc123"),
        (
            "api-key: hyphenated-key-value-77",
            "hyphenated-key-value-77",
        ),
        ("Access-Token=accessTokenValue99", "accessTokenValue99"),
        ("Private-Token: privateTok123456", "privateTok123456"),
        ("Auth-Token: authTokValue554433", "authTokValue554433"),
        (
            "Proxy-Authorization: Basic dXNlcjpwYXNzd29yZA==",
            "dXNlcjpwYXNzd29yZA==",
        ),
        ("sk-live-Ab1Cd2", "sk-live-Ab1Cd2"),
        ("glpat-abc12345", "glpat-abc12345"),
        ("glrt-xyZ987654", "glrt-xyZ987654"),
        ("sk-1234567890123456", "1234567890123456"),
        // Header segment shorter than the registry's 15-char floor.
        (
            "jwt eyJhbGciOiJ9.e30.sig1234 end",
            "eyJhbGciOiJ9.e30.sig1234",
        ),
        // Non-`eyJ` three-segment base64url token.
        (
            "token AbCdEfGhIjKlMnOp.123456.qwertyui end",
            "AbCdEfGhIjKlMnOp.123456.qwertyui",
        ),
        // Short bearer value under the registry's 20-char floor.
        ("denied for bearer TinyTok9 at gate", "TinyTok9"),
        // Bare credential after an authorization-style label, no `Bearer`.
        (
            "Authorization: opaqueCredential12345",
            "opaqueCredential12345",
        ),
        // Short non-canonical three-segment JWT with tiny payload.
        ("eyJhbGciOiJub25lfQ.e30.abc123", "eyJhbGciOiJub25lfQ"),
    ];
    for (sample, secret) in cases {
        let clean = redact_diagnostic(sample);
        assert!(!clean.contains(secret), "{sample:?} -> {clean:?}");
        assert!(clean.contains(REDACTED), "{sample:?} -> {clean:?}");
    }
}

/// The match-counting variant reports categories without returning secret
/// text in the counts, and sums to `total()`.
#[test]
fn counts_variant_reports_categories_without_secrets() {
    let log = raw_failure_log();
    let (clean, counts) = redact_diagnostic_with_counts(&log);
    assert_eq!(clean, redact_diagnostic(&log));
    assert!(counts.pem_blocks >= 1, "pem count: {counts:?}");
    assert!(counts.provider_keys >= 1, "provider count: {counts:?}");
    assert!(counts.tokens >= 1, "token count: {counts:?}");
    assert!(counts.bearer_values >= 1, "bearer count: {counts:?}");
    assert!(counts.total() >= 4, "total count: {counts:?}");
    assert_eq!(counts.total(), clean.matches(REDACTED).count());
}

/// Pitfall 3 (shared routine, existing rules preserved): prompt text and
/// span text are scrubbed by the exact same function, and every pre-existing
/// `redact_secrets` / `redact` rule still behaves as before.
#[test]
fn prompt_and_span_share_one_routine_and_keep_old_rules() {
    let log = raw_failure_log();
    let direct = redact_diagnostic(&log);

    // Span scrubbing (`TraceStore::append` uses `redact_span`) produces the
    // identical string on the same diagnostic text.
    let mut attrs = Map::new();
    attrs.insert("stderr".into(), json!(log));
    let span = Span::new(
        span_id("ci", "same-routine"),
        "2027-01-02T12:00:00Z".into(),
        None,
        Some(9),
        Stage::Build,
        "run_failed",
        "ci",
        "abc123def456",
        attrs,
    );
    let redacted_span = redact_span(&span);
    assert_eq!(
        redacted_span.attrs.get("stderr").and_then(Value::as_str),
        Some(direct.as_str()),
        "stored span scrubbing must equal the prompt routine"
    );

    // The prompt builder embeds the same redacted text.
    let prompt = render_builder_prompt(
        "{{body}}",
        &builder_job(direct.clone()),
        RUNNER_PROMPT_MAX_CHARS,
    );
    assert_eq!(prompt, direct, "prompt text is the shared routine's output");
    assert_eq!(
        redact_diagnostic(&redact_diagnostic(&log)),
        direct,
        "diagnostic redaction is idempotent on realistic logs"
    );

    // Pre-existing `redaction::redact_secrets` rules and exact outputs.
    assert_eq!(
        redact_secrets("token=\npassword: hunter2-live"),
        "token=[REDACTED]\npassword: [REDACTED]"
    );
    assert_eq!(
        redact_secrets(r#"token = "name=admin,secret=xyz" and password: 'p=q:r' keep=1"#),
        "token = [REDACTED] and password: [REDACTED] keep=1"
    );
    assert_eq!(
        redact_secrets("password: |\n  line one\n  line two\nkeep: plain\n"),
        "password: [REDACTED]\nkeep: plain\n"
    );
    assert_eq!(
        redact_secrets("denied for bearer AbCdEf123 at gate"),
        "denied for bearer [REDACTED] at gate"
    );
    // Overlapping old and new rules compose cleanly (one marker, label kept).
    assert_eq!(
        redact_secrets("Authorization: Bearer abc.def.ghi"),
        "Authorization: Bearer [REDACTED]"
    );
    assert_eq!(
        redact_diagnostic("token=sk-Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6"),
        "token=[REDACTED]"
    );

    // Ordinary prose and near-miss shapes survive untouched.
    for clean in [
        "the build failed because the lock file is stale",
        "sk-plain-prose",
        "sk-proj-short",
        "glpat- was mentioned in the prose",
        "version 1.2.3 and commit 3f5e2a9b4c8d1e7f0a3b5c6d7e8f90123a4b5c6d",
    ] {
        assert_eq!(redact_diagnostic(clean), clean, "prose must survive");
    }
}

fn next_rand(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

/// Pitfall 4 / totality: truncated, multi-line, and non-UTF8-boundary-adjacent
/// inputs (random byte noise coerced to UTF-8, split multi-byte sequences,
/// unterminated PEM blocks, half-written tokens and headers) never panic.
#[test]
fn never_panics_on_malformed_truncated_or_non_utf8_adjacent_input() {
    let pieces: &[&str] = &[
        "-----BEGIN ",
        "-----BEGIN RSA PRIVATE KEY-----\n",
        "-----END ",
        "-----",
        "PRIVATE KEY",
        "sk-",
        "sk-ant-",
        "glpat-",
        "ghp_",
        "Bearer ",
        "bearer\t",
        "Authorization:",
        "X-Api-Key",
        "token=",
        "password: ",
        "eyJ",
        ".",
        "=",
        "\"",
        "'",
        "\\",
        "|",
        "\n",
        "\r\n",
        " ",
        "\t",
        "é",
        "🚀",
        "中",
        "𝄞",
        "\u{fffd}",
        "[REDACTED]",
    ];

    let mut rng: u64 = 0x5633_cafe_1234_5678;
    for round in 0..2_000u32 {
        let mut bytes = Vec::new();
        let parts = (next_rand(&mut rng) % 12) as usize;
        for _ in 0..parts {
            let idx = (next_rand(&mut rng) as usize) % pieces.len();
            if next_rand(&mut rng).is_multiple_of(3) {
                // Raw UTF-8 bytes with an arbitrary byte inserted mid-rune.
                bytes.extend_from_slice(pieces[idx].as_bytes());
                bytes.push((next_rand(&mut rng) % 256) as u8);
            } else {
                bytes.extend_from_slice(pieces[idx].as_bytes());
            }
        }
        // Random raw non-UTF-8 byte runs interleaved with ASCII markers.
        if next_rand(&mut rng).is_multiple_of(2) {
            bytes.extend_from_slice(&[0xc3, b'B', 0x80, 0xe2, 0x82, b's', b'k', b'-', 0xff]);
        }

        let lossy = String::from_utf8_lossy(&bytes).into_owned();
        let _ = redact_diagnostic(&lossy);
        let _ = redact_json(&json!({ "log": lossy }));
        if let Ok(valid) = String::from_utf8(bytes.clone()) {
            let (clean, _) = redact_diagnostic_with_counts(&valid);
            // Second pass on already-redacted output must also be total.
            let again = redact_diagnostic(&clean);
            let mut span_attrs = Map::new();
            span_attrs.insert("raw".into(), Value::String(valid));
            let span = Span::new(
                span_id("fuzz", &round.to_string()),
                "2027-01-02T12:00:00Z".into(),
                None,
                None,
                Stage::Run,
                "fuzz",
                "fuzz",
                "abc123def456",
                span_attrs,
            );
            let _ = redact_span(&span);
            let _ = redact_diagnostic(&again);
        }

        // Every char-boundary truncation of a structured secret-heavy text.
        if round < 64 {
            let full = format!(
                "{}{}",
                pieces[round as usize % pieces.len()],
                raw_failure_log()
            );
            for (cut, _) in full.char_indices() {
                let prefix = &full[..cut];
                let clean = redact_diagnostic(prefix);
                assert!(std::str::from_utf8(clean.as_bytes()).is_ok());
            }
        }
    }
}
