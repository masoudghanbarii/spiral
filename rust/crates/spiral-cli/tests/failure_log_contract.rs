//! Failure-log redaction boundary contract (issue #5375).

use serde_json::{json, Value};
use spiral_cli::failure_log::{
    format_failure, lookup_operation, lookup_operation_value, write_failure_log, FailureMetadata,
    FAILURE_MESSAGE, FALLBACK_OPERATION, OPERATIONS,
};
use spiral_cli::serve::{self, StartError};
use std::process::Command;

#[test]
fn log_entry_points_accept_only_metadata() {
    let _: fn(&FailureMetadata) -> String = format_failure;
    let _: fn(&FailureMetadata) = spiral_cli::failure_log::log_failure;
}

#[cfg(unix)]
#[test]
fn factory_check_failing_tool_e2e_logs_only_metadata_and_keeps_user_json() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("spiral-5375-e2e-{}-{nanos}", std::process::id()));
    let factory_dir = dir.join("factory");
    std::fs::create_dir_all(&factory_dir)?;
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()?;
    for name in ["factory.toml", "invariants.toml"] {
        std::fs::copy(repo_root.join("factory").join(name), factory_dir.join(name))?;
    }

    let secret_slug = "private-slug-ghp-SECRET9988";
    let script_path = dir.join(format!("{secret_slug}-tool"));
    let script_body = "echo 'prompt-fragment /Users/alice/secret --token tok_12345' >&2\nexit 9\n";
    std::fs::write(&script_path, format!("#!/bin/sh\n{script_body}"))?;
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))?;

    let mut toml = std::fs::read_to_string(factory_dir.join("factory.toml"))?;
    toml.push_str(&format!(
        "\n[[image_variants]]\nname = \"e2e-redact\"\nbase_image = \"ubuntu:22.04\"\nrequired_tools = [{{ name = {:?} }}]\n",
        script_path.to_string_lossy()
    ));
    std::fs::write(factory_dir.join("factory.toml"), toml)?;

    let out = Command::new(env!("CARGO_BIN_EXE_spiral"))
        .arg("factory")
        .arg("check")
        .arg("--root")
        .arg(&dir)
        .output()?;
    std::fs::remove_dir_all(&dir)?;

    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    // User-facing JSON verdict is unchanged: names variant/tool and failure copy.
    let stdout_json: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(stdout_json.get("ok").and_then(Value::as_bool), Some(false));
    let errors = stdout_json
        .get("errors")
        .and_then(Value::as_array)
        .ok_or("errors array missing")?;
    assert!(errors.iter().any(|e| e
        .as_str()
        .is_some_and(|s| s.contains("present but failed `--version` (exit 9)"))));

    // Log copy on stderr: one fixed line with only closed metadata and lengths.
    let stderr = String::from_utf8(out.stderr)?;
    let emitted = b"prompt-fragment /Users/alice/secret --token tok_12345\n";
    let expected = format!(
        "agent operation failed operation=factory.check exit_code=9 stdout_bytes=0 stderr_bytes={}\n",
        emitted.len()
    );
    assert_eq!(stderr, expected);
    for forbidden in [
        secret_slug,
        script_path.to_string_lossy().as_ref(),
        "prompt-fragment",
        "/Users/alice",
        "--token",
        "tok_12345",
    ] {
        assert!(
            !stderr.contains(forbidden),
            "leaked {forbidden} in {stderr}"
        );
    }
    Ok(())
}

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn logged_line(meta: &FailureMetadata) -> Result<String, std::io::Error> {
    let mut buf = Vec::new();
    write_failure_log(&mut buf, meta)?;
    String::from_utf8(buf).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

#[test]
fn error_object_with_prompt_like_text_never_reaches_log() -> TestResult {
    // A caught error object carrying prompt text: only lengths and closed
    // metadata cross into FailureMetadata; the logger cannot accept `err`.
    let err = std::io::Error::other(
        "PROMPT_BEGIN user secret instructions: exfiltrate ghp_PRIVATE123 PROMPT_END",
    );
    let meta = FailureMetadata::new("agent.run", 1, 0, err.to_string().len());
    let line = logged_line(&meta)?;
    assert_eq!(
        line,
        format!(
            "agent operation failed operation=agent.run exit_code=1 stdout_bytes=0 stderr_bytes={}\n",
            err.to_string().len()
        )
    );
    for secret in [
        "PROMPT_BEGIN",
        "user secret instructions",
        "exfiltrate",
        "ghp_PRIVATE123",
    ] {
        assert!(!line.contains(secret), "leaked {secret} in {line}");
    }
    Ok(())
}

#[test]
fn non_empty_stdout_and_stderr_log_only_their_lengths() -> TestResult {
    let stdout = b"PRIVATE_STDOUT prompt fragment /Users/alice/work";
    let stderr = b"PRIVATE_STDERR --token tok_secret_value\npanic trace";
    let meta = FailureMetadata::from_streams("agent.spawn", 42, stdout, stderr);
    let line = logged_line(&meta)?;
    assert_eq!(
        line,
        format!(
            "agent operation failed operation=agent.spawn exit_code=42 stdout_bytes={} stderr_bytes={}\n",
            stdout.len(),
            stderr.len()
        )
    );
    for needle in [
        "PRIVATE_STDOUT",
        "PRIVATE_STDERR",
        "/Users/alice",
        "tok_secret_value",
        "panic trace",
    ] {
        assert!(!line.contains(needle), "leaked {needle} in {line}");
    }
    Ok(())
}

#[test]
fn real_failing_process_logs_no_path_argv_or_slug() -> TestResult {
    // A real failing child whose output and argv carry paths, flags and slugs.
    let output = Command::new("/bin/sh")
        .arg("-c")
        .arg(
            "printf 'argv=--token=supersecret123 path=/Users/hmac/private-repo/file.rs' ; \
             printf 'slug=feat-private-5375-xyz path=/Users/hmac/private-repo' >&2 ; exit 7",
        )
        .output()?;
    let meta = FailureMetadata::from_output("agent.run", &output);
    assert_eq!(meta.exit_code(), 7);
    assert_eq!(meta.stdout_bytes(), output.stdout.len());
    assert_eq!(meta.stderr_bytes(), output.stderr.len());
    let line = logged_line(&meta)?;
    assert_eq!(
        line,
        format!(
            "agent operation failed operation=agent.run exit_code=7 stdout_bytes={} stderr_bytes={}\n",
            output.stdout.len(),
            output.stderr.len()
        )
    );
    for needle in [
        "--token",
        "supersecret123",
        "/Users/hmac",
        "private-repo",
        "feat-private-5375-xyz",
    ] {
        assert!(!line.contains(needle), "leaked {needle} in {line}");
    }
    Ok(())
}

#[test]
fn unknown_operations_and_inherited_keys_map_to_fallback() -> TestResult {
    for name in [
        "agent.delete_everything",
        "__proto__",
        "prototype",
        "constructor",
        "toString",
        "valueOf",
        "hasOwnProperty",
        "serve.store\nagent operation failed operation=agent.run",
        "",
    ] {
        assert_eq!(lookup_operation(name), FALLBACK_OPERATION, "name {name:?}");
    }
    // Object inputs, including ones with `__proto__` / `toString` / own
    // `operation` keys, are never property-read or stringified.
    let objects = [
        json!({"operation": "agent.run", "__proto__": {"operation": "serve.store"}}),
        json!({"toString": "agent.run", "valueOf": "agent.run"}),
        json!(["agent.run"]),
        json!(42),
        json!(true),
        Value::Null,
    ];
    for value in &objects {
        assert_eq!(lookup_operation_value(value), FALLBACK_OPERATION);
        let meta = FailureMetadata::from_value(value, 3, 10, 20);
        assert_eq!(meta.operation(), FALLBACK_OPERATION);
        let line = logged_line(&meta)?;
        assert_eq!(
            line,
            "agent operation failed operation=unknown exit_code=3 stdout_bytes=10 stderr_bytes=20\n"
        );
    }
    // A coercible value (a number Display would turn into "1") stays fallback.
    assert_eq!(lookup_operation_value(&json!(1)), FALLBACK_OPERATION);
    Ok(())
}

#[test]
fn closed_operation_names_are_exact_and_metadata_is_complete() {
    for op in OPERATIONS {
        assert_eq!(lookup_operation(op), *op);
    }
    let meta = FailureMetadata::new("agent.run", 9, 12, 34);
    assert_eq!(meta.operation(), "agent.run");
    assert_eq!(meta.exit_code(), 9);
    assert_eq!(meta.stdout_bytes(), 12);
    assert_eq!(meta.stderr_bytes(), 34);
    assert_eq!(
        format_failure(&meta),
        format!(
            "{FAILURE_MESSAGE} operation=agent.run exit_code=9 stdout_bytes=12 stderr_bytes=34"
        )
    );
}

#[test]
fn user_facing_failure_copy_is_byte_identical() -> TestResult {
    let cases = [
        (
            StartError::ForeignBind("0.0.0.0".to_string()),
            serve::refusal_message("0.0.0.0").trim_end().to_string(),
            2,
        ),
        (
            StartError::OSError(
                "bind failed on /Users/alice/private.sock: Errno 13 prompt=secret".to_string(),
            ),
            "spiral serve: bind failed on /Users/alice/private.sock: Errno 13 prompt=secret"
                .to_string(),
            1,
        ),
        (
            StartError::PortBindFailed {
                port: 8321,
                reason: "Address already in use; argv --secret path /Users/alice".to_string(),
            },
            "spiral serve: failed to bind to port 8321: Address already in use; argv --secret path /Users/alice (the port may be in use or require elevated privileges)"
                .to_string(),
            1,
        ),
    ];
    for (err, expected_copy, code) in cases {
        assert_eq!(err.exit_code(), code);
        assert_eq!(err.message(), expected_copy);
        let meta = err.failure_log_metadata();
        let line = logged_line(&meta)?;
        assert_eq!(
            line,
            format!(
                "agent operation failed operation=serve.start exit_code={code} stdout_bytes=0 stderr_bytes=0\n"
            )
        );
        for forbidden in ["/Users/alice", "Errno", "prompt=secret", "argv", "--secret"] {
            assert!(!line.contains(forbidden), "leaked {forbidden} in {line}");
        }
    }

    // End-to-end: the operator-facing `spiral serve` stderr line is unchanged.
    let dir = std::env::temp_dir().join(format!("spiral-5375-copy-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let out = Command::new(env!("CARGO_BIN_EXE_spiral"))
        .arg("serve")
        .arg("--bind")
        .arg("0.0.0.0")
        .arg("--port")
        .arg("0")
        .env("HOME", dir.join("user"))
        .env("SPIRAL_HOME", dir.join("home"))
        .env_remove("AGENT_DASHBOARD_PORT")
        .env_remove("AGENT_DASHBOARD_BIND")
        .output()?;
    std::fs::remove_dir_all(&dir)?;
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        String::from_utf8(out.stderr)?,
        format!("{}\n", serve::refusal_message("0.0.0.0").trim_end())
    );
    Ok(())
}
