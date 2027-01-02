//! `failure_log` - the single redaction boundary between agent failure
//! output and the log stream (issue #5375).
//!
//! A caught error's text can carry agent stderr, prompt fragments, file
//! paths, argv or generated slugs. This module never accepts an error
//! object, an error message, or captured stream bytes at a log site:
//! `log_failure` / `write_failure_log` accept only [`FailureMetadata`],
//! which stores a closed-set operation name, an exit code, and the byte
//! lengths of captured stdout and stderr.
//!
//! User-facing failure copy (CLI verdicts, HTTP payloads, `StartError::message`)
//! is deliberately separate and stays unchanged.

use serde_json::Value;
use std::io::{self, Write};
use std::process::Output;

/// Fallback operation for anything outside the closed set.
pub const FALLBACK_OPERATION: &str = "unknown";

/// The closed set of operation names a failure log may carry.
pub const OPERATIONS: &[&str] = &[
    "agent.run",
    "agent.spawn",
    "serve.start",
    "serve.store",
    "serve.settings",
    "serve.credentials",
    "serve.memory",
    "serve.scorecards",
    "serve.workitems",
    "serve.trace_append",
    "factory.check",
    FALLBACK_OPERATION,
];

/// Fixed message emitted for every logged failure.
pub const FAILURE_MESSAGE: &str = "agent operation failed";

/// Explicit allowlist lookup on a string. Uses exact iteration over
/// [`OPERATIONS`] - never map/property lookup, so keys such as
/// `"constructor"`, `"toString"` or `"__proto__"` cannot match inherited
/// properties.
#[must_use]
pub fn lookup_operation(name: &str) -> &'static str {
    OPERATIONS
        .iter()
        .copied()
        .find(|op| *op == name)
        .unwrap_or(FALLBACK_OPERATION)
}

/// Allowlist lookup for dynamic input. Only a JSON string is examined;
/// objects (including ones carrying `__proto__`/`toString`/inherited
/// keys), arrays, numbers, booleans and null all map to the fallback
/// without coercion or stringification.
#[must_use]
pub fn lookup_operation_value(value: &Value) -> &'static str {
    match value {
        Value::String(name) => lookup_operation(name),
        _ => FALLBACK_OPERATION,
    }
}

/// The only payload the failure logger accepts. Fields are private so
/// every construction normalizes `operation` through the allowlist and
/// stores lengths, never stream bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureMetadata {
    operation: &'static str,
    exit_code: i32,
    stdout_bytes: usize,
    stderr_bytes: usize,
}

impl FailureMetadata {
    /// Build metadata from a caller-named operation (normalized through
    /// the allowlist). `exit_code` is `-1` when no exit code is known
    /// (for example, termination by signal).
    #[must_use]
    pub fn new(operation: &str, exit_code: i32, stdout_bytes: usize, stderr_bytes: usize) -> Self {
        Self {
            operation: lookup_operation(operation),
            exit_code,
            stdout_bytes,
            stderr_bytes,
        }
    }

    /// Build metadata from dynamic operation input (non-strings fall back).
    #[must_use]
    pub fn from_value(
        operation: &Value,
        exit_code: i32,
        stdout_bytes: usize,
        stderr_bytes: usize,
    ) -> Self {
        Self {
            operation: lookup_operation_value(operation),
            exit_code,
            stdout_bytes,
            stderr_bytes,
        }
    }

    /// Build metadata from captured streams, keeping only their lengths.
    #[must_use]
    pub fn from_streams(operation: &str, exit_code: i32, stdout: &[u8], stderr: &[u8]) -> Self {
        Self::new(operation, exit_code, stdout.len(), stderr.len())
    }

    /// Build metadata from a finished child process's `Output`.
    #[must_use]
    pub fn from_output(operation: &str, output: &Output) -> Self {
        Self::from_streams(
            operation,
            output.status.code().unwrap_or(-1),
            &output.stdout,
            &output.stderr,
        )
    }

    #[must_use]
    pub fn operation(&self) -> &'static str {
        self.operation
    }

    #[must_use]
    pub fn exit_code(&self) -> i32 {
        self.exit_code
    }

    #[must_use]
    pub fn stdout_bytes(&self) -> usize {
        self.stdout_bytes
    }

    #[must_use]
    pub fn stderr_bytes(&self) -> usize {
        self.stderr_bytes
    }
}

/// Render one fixed-format log line: fixed message plus closed-set
/// operation name, exit code and stream lengths only.
#[must_use]
pub fn format_failure(meta: &FailureMetadata) -> String {
    format!(
        "{FAILURE_MESSAGE} operation={} exit_code={} stdout_bytes={} stderr_bytes={}",
        meta.operation, meta.exit_code, meta.stdout_bytes, meta.stderr_bytes
    )
}

/// Write one redacted failure line to `writer`. Accepts only metadata.
pub fn write_failure_log<W: Write>(mut writer: W, meta: &FailureMetadata) -> io::Result<()> {
    writeln!(writer, "{}", format_failure(meta))
}

/// Emit one redacted failure line to stderr (the daemon log stream).
pub fn log_failure(meta: &FailureMetadata) {
    eprintln!("{}", format_failure(meta));
}
