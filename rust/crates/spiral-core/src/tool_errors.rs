//! spiral_core::tool_errors — cross-platform tool error classification
//! (#286).
//!
//! Coding agents shell out to platform-dependent utilities (grep, sed, awk,
//! find, xargs) during build, verification and linting steps. GNU and BSD
//! implementations word their stderr differently, so raw stderr cannot
//! distinguish "the agent wrote a bad regex" from "the platform's grep is
//! different" on its own.
//!
//! This module maps `(utility name, exit status, stderr)` into a small set of
//! platform-agnostic [`ErrorCategory`] values so trace spans and run
//! scorecards can count failures consistently across platforms. The rules
//! live in a data-driven registry: adding a utility or a platform variant is
//! a data change, never a change to the classification logic.
//!
//! Contract (ADR-0001 D2): [`classify`] is a pure function — no I/O, no
//! clock, no process spawning. [`tool_error_span`] takes the caller's
//! timestamp and factory version; the core takes no clock of its own.
//!
//! Public API:
//! - [`classify`] — the classification entry point.
//! - [`ErrorCategory`] — the platform-agnostic category enum.
//! - [`ToolError`] — the classified error record.
//! - [`ToolError::to_attrs`] — span attributes for trace ingestion.
//! - [`tool_error_span`] — build a span carrying the classified tool error.

use serde_json::{Map, Value};

use crate::span::{span_id, Span, Stage};

/// Platform-agnostic tool error category.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCategory {
    /// The utility rejected a pattern or regex (GNU/BSD wording differs).
    MalformedPattern,
    /// An unrecognized or unsupported flag was passed.
    InvalidFlag,
    /// A path argument does not exist.
    MissingFile,
    /// The utility could not access a path (permissions, read-only FS).
    PermissionDenied,
    /// The utility was killed by a timeout / ran too long.
    Timeout,
    /// No rule matched; the caller must not assume more than "failed".
    Unknown,
}

impl ErrorCategory {
    /// Stable snake_case name used in span attributes and scorecards.
    pub fn name(self) -> &'static str {
        match self {
            ErrorCategory::MalformedPattern => "malformed_pattern",
            ErrorCategory::InvalidFlag => "invalid_flag",
            ErrorCategory::MissingFile => "missing_file",
            ErrorCategory::PermissionDenied => "permission_denied",
            ErrorCategory::Timeout => "timeout",
            ErrorCategory::Unknown => "unknown",
        }
    }
}

/// A classified tool error: the inputs plus the normalized category.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolError {
    /// Utility name as invoked (e.g. `grep`, `find`); stored lowercased.
    pub utility: String,
    /// Exit status the utility returned.
    pub exit: i32,
    /// Raw stderr captured from the utility.
    pub stderr: String,
    /// The platform-agnostic category the inputs classified to.
    pub category: ErrorCategory,
}

impl ToolError {
    /// Span attributes for trace ingestion, mirroring
    /// [`crate::error_classification::ClassifiedError::to_attrs`].
    pub fn to_attrs(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert(
            "spiral.tool.error".to_string(),
            Value::String(self.category.name().to_string()),
        );
        m.insert(
            "spiral.tool.utility".to_string(),
            Value::String(self.utility.clone()),
        );
        m.insert("spiral.tool.exit".to_string(), Value::from(self.exit));
        m
    }
}

/// A classification rule: matches on exit status (exact set) plus an
/// optional message-shape predicate over the lowercased stderr.
///
/// Rules are data, not code paths: the classifier only ever asks "does this
/// rule's exit set contain the exit?" and "does this rule's predicate match
/// the message?" — so a new utility or platform variant is registered by
/// adding rules, never by touching classification logic.
#[derive(Debug, Clone)]
struct Rule {
    /// Utility names this rule applies to (lowercased).
    utilities: &'static [&'static str],
    /// Exit statuses that trigger this rule (empty = any exit).
    exits: &'static [i32],
    /// Message-shape predicate over lowercased stderr; `None` = any message.
    /// Predicates match message *shape* (keywords, prefixes) — never a full
    /// exact-string match — so GNU/BSD wording divergences classify the same.
    shape: Option<fn(&str) -> bool>,
    /// The category a matching rule produces.
    category: ErrorCategory,
}

fn has_any_kw(message: &str, keywords: &[&str]) -> bool {
    keywords.iter().any(|kw| message.contains(kw))
}

// --- Message-shape predicates (data: shared by GNU and BSD rules) ---------

fn regex_shape(message: &str) -> bool {
    has_any_kw(
        message,
        &[
            "unmatched",
            "repetition",
            "bracket",
            "character class",
            "trailing backslash",
            "unexpected end of pattern",
            "re error",
            "regex",
            "regular expression",
        ],
    )
}

fn flag_shape(message: &str) -> bool {
    has_any_kw(
        message,
        &["unrecognized option", "unknown option", "illegal option"],
    )
}

fn missing_shape(message: &str) -> bool {
    has_any_kw(
        message,
        &["no such file or directory", "does not exist", "cannot find"],
    )
}

fn permission_shape(message: &str) -> bool {
    has_any_kw(message, &["permission denied", "operation not permitted"])
}

fn timeout_shape(message: &str) -> bool {
    has_any_kw(message, &["timed out", "timeout", "killed after"])
}

// --- The registry ----------------------------------------------------------
//
// Order matters: the first matching rule wins, so the more specific
// (flag/pattern/missing/permission/timeout) rules precede the generic
// exit-2 fallbacks. Utilities not listed here fall through to the generic
// rules and finally to `Unknown` — never a panic.

static REGISTRY: &[Rule] = &[
    // grep — GNU and BSD word regex errors differently; both hit the same
    // shape predicate and classify identically (#286 regression).
    Rule {
        utilities: &["grep"],
        exits: &[2],
        shape: Some(flag_shape),
        category: ErrorCategory::InvalidFlag,
    },
    Rule {
        utilities: &["grep"],
        exits: &[2],
        shape: Some(regex_shape),
        category: ErrorCategory::MalformedPattern,
    },
    Rule {
        utilities: &["grep"],
        exits: &[2],
        shape: Some(missing_shape),
        category: ErrorCategory::MissingFile,
    },
    Rule {
        utilities: &["grep"],
        exits: &[2],
        shape: Some(permission_shape),
        category: ErrorCategory::PermissionDenied,
    },
    // sed
    Rule {
        utilities: &["sed"],
        exits: &[1],
        shape: Some(flag_shape),
        category: ErrorCategory::InvalidFlag,
    },
    Rule {
        utilities: &["sed"],
        exits: &[1],
        shape: Some(regex_shape),
        category: ErrorCategory::MalformedPattern,
    },
    Rule {
        utilities: &["sed"],
        exits: &[1],
        shape: Some(missing_shape),
        category: ErrorCategory::MissingFile,
    },
    Rule {
        utilities: &["sed"],
        exits: &[1],
        shape: Some(permission_shape),
        category: ErrorCategory::PermissionDenied,
    },
    // awk
    Rule {
        utilities: &["awk"],
        exits: &[2],
        shape: Some(flag_shape),
        category: ErrorCategory::InvalidFlag,
    },
    Rule {
        utilities: &["awk"],
        exits: &[2],
        shape: Some(regex_shape),
        category: ErrorCategory::MalformedPattern,
    },
    Rule {
        utilities: &["awk"],
        exits: &[2],
        shape: Some(missing_shape),
        category: ErrorCategory::MissingFile,
    },
    Rule {
        utilities: &["awk"],
        exits: &[2],
        shape: Some(permission_shape),
        category: ErrorCategory::PermissionDenied,
    },
    // find
    Rule {
        utilities: &["find"],
        exits: &[1],
        shape: Some(flag_shape),
        category: ErrorCategory::InvalidFlag,
    },
    Rule {
        utilities: &["find"],
        exits: &[1],
        shape: Some(regex_shape),
        category: ErrorCategory::MalformedPattern,
    },
    Rule {
        utilities: &["find"],
        exits: &[1],
        shape: Some(missing_shape),
        category: ErrorCategory::MissingFile,
    },
    Rule {
        utilities: &["find"],
        exits: &[1],
        shape: Some(permission_shape),
        category: ErrorCategory::PermissionDenied,
    },
    // xargs
    Rule {
        utilities: &["xargs"],
        exits: &[123, 127],
        shape: None,
        category: ErrorCategory::Unknown,
    },
    Rule {
        utilities: &["xargs"],
        exits: &[1],
        shape: Some(flag_shape),
        category: ErrorCategory::InvalidFlag,
    },
    Rule {
        utilities: &["xargs"],
        exits: &[1],
        shape: Some(missing_shape),
        category: ErrorCategory::MissingFile,
    },
    Rule {
        utilities: &["xargs"],
        exits: &[1],
        shape: Some(permission_shape),
        category: ErrorCategory::PermissionDenied,
    },
    // Timeout (any utility, exit 124 = GNU timeout(1) convention).
    Rule {
        utilities: &[],
        exits: &[124],
        shape: None,
        category: ErrorCategory::Timeout,
    },
    // Message-shape fallbacks that work regardless of exit status.
    Rule {
        utilities: &[],
        exits: &[],
        shape: Some(timeout_shape),
        category: ErrorCategory::Timeout,
    },
    Rule {
        utilities: &[],
        exits: &[],
        shape: Some(permission_shape),
        category: ErrorCategory::PermissionDenied,
    },
    Rule {
        utilities: &[],
        exits: &[],
        shape: Some(missing_shape),
        category: ErrorCategory::MissingFile,
    },
    // Generic exit-2 fallback (last so it never shadows a utility-specific
    // rule): GNU grep uses 2 for usage errors, BSD tools commonly use 2 for
    // fatal errors with no message shape we know.
    Rule {
        utilities: &[],
        exits: &[2],
        shape: None,
        category: ErrorCategory::Unknown,
    },
];

/// Classify a tool failure from `(utility, exit status, stderr)`.
///
/// Pure and total: never panics on empty stderr, unknown utilities or
/// unexpected exit codes. Exit status is the primary signal; the message
/// shape (keyword families, not exact strings) is the secondary signal.
pub fn classify(utility: &str, exit: i32, stderr: &str) -> ErrorCategory {
    let utility = utility.trim().to_lowercase();
    let message = stderr.trim().to_lowercase();
    for rule in REGISTRY {
        if !rule.utilities.is_empty() && !rule.utilities.contains(&utility.as_str()) {
            continue;
        }
        if !rule.exits.is_empty() && !rule.exits.contains(&exit) {
            continue;
        }
        if let Some(shape) = rule.shape {
            if !shape(&message) {
                continue;
            }
        }
        return rule.category;
    }
    ErrorCategory::Unknown
}

/// Classify and return the full [`ToolError`] record for span emission.
pub fn classify_error(utility: &str, exit: i32, stderr: &str) -> ToolError {
    ToolError {
        utility: utility.trim().to_lowercase(),
        exit,
        stderr: stderr.to_string(),
        category: classify(utility, exit, stderr),
    }
}

/// Build a trace span carrying the classified tool error, mirroring
/// [`crate::error_classification::http_error_span`]. The caller supplies the
/// timestamp and factory version; the core takes no clock (ADR-0001 D2).
pub fn tool_error_span(error: &ToolError, ts: &str, factory: &str) -> Span {
    let mut attrs = error.to_attrs();
    attrs.insert(
        "spiral.tool.factory".to_string(),
        Value::String(factory.to_string()),
    );
    Span::new(
        span_id(
            "spiral",
            &format!(
                "tool_error|{ts}|{}|{}",
                error.utility,
                error.category.name()
            ),
        ),
        ts.to_string(),
        None,
        None,
        Stage::Run,
        "tool_error",
        "spiral",
        factory,
        attrs,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Regression 1: GNU and BSD grep produce different wording for the same
    // malformed regex, but both classify identically via exit status + shape.
    #[test]
    fn gnu_and_bsd_grep_malformed_regex_classify_identically() {
        // GNU grep (Linux) wording.
        let gnu = classify("grep", 2, "grep: unmatched [ or \\) in pattern");
        // BSD grep (macOS) wording for the same class of failure.
        let bsd = classify("grep", 2, "grep: RE error: trailing backslash (\\)");
        assert_eq!(gnu, ErrorCategory::MalformedPattern);
        assert_eq!(bsd, ErrorCategory::MalformedPattern);
        assert_eq!(gnu, bsd);
    }

    // Regression 2: a macOS-only message with no GNU counterpart still
    // classifies via exit status + message shape.
    #[test]
    fn macos_only_message_classifies_via_exit_and_shape() {
        let out = classify("sed", 1, "sed: 1: \"s/foo/\": RE error: empty (empty)");
        assert_eq!(out, ErrorCategory::MalformedPattern);
    }

    // Regression 3: a partial message match with exit 2 classifies correctly
    // even though the wording is not a full rule string.
    #[test]
    fn partial_message_match_exit_2_classifies() {
        let out = classify(
            "grep",
            2,
            "grep: error: unmatched [ in pattern — check your regex",
        );
        assert_eq!(out, ErrorCategory::MalformedPattern);
    }

    // Regression 4: adding a new utility at test time requires no core
    // change — the registry is data, and an unregistered utility falls
    // through to the generic rules without touching classification logic.
    #[test]
    fn new_utility_at_test_time_needs_no_core_change() {
        // Unregistered utility: generic exit-2 fallback, never a panic.
        let out = classify("rg", 2, "rg: unrecognized option --foo");
        assert_eq!(out, ErrorCategory::Unknown);
        // A rule added for a new utility would be data-only; simulate by
        // confirming an unknown utility with a timeout message still lands
        // on the generic message-shape fallback.
        let out = classify("rg", 1, "rg: command timed out after 30s");
        assert_eq!(out, ErrorCategory::Timeout);
    }

    // --- Edge cases: total function, never panics -------------------------

    #[test]
    fn empty_stderr_is_safe() {
        assert_eq!(classify("grep", 2, ""), ErrorCategory::Unknown);
        assert_eq!(classify("", 0, ""), ErrorCategory::Unknown);
        assert_eq!(classify("grep", 0, ""), ErrorCategory::Unknown);
    }

    #[test]
    fn unknown_utility_is_safe() {
        assert_eq!(
            classify("definitely-not-a-tool", 1, "whatever"),
            ErrorCategory::Unknown
        );
        assert_eq!(
            classify("definitely-not-a-tool", 2, "unmatched ["),
            ErrorCategory::Unknown
        );
    }

    #[test]
    fn unexpected_exit_codes_are_safe() {
        assert_eq!(classify("grep", 42, "boom"), ErrorCategory::Unknown);
        assert_eq!(classify("grep", -1, "boom"), ErrorCategory::Unknown);
    }

    // --- Known-utility coverage -------------------------------------------

    #[test]
    fn grep_rules_cover_the_documented_keywords() {
        // Issue #286: exit 2 + keywords -> MalformedPattern.
        for msg in [
            "grep: unmatched [",
            "grep: repetition-operator operand invalid",
            "grep: trailing backslash before ]",
            "grep: Unmatched [ or [^",
            "grep: brackets not balanced",
            "grep: Invalid character class name",
        ] {
            assert_eq!(
                classify("grep", 2, msg),
                ErrorCategory::MalformedPattern,
                "expected malformed pattern for: {msg}"
            );
        }
    }

    #[test]
    fn flag_and_missing_and_permission_shapes() {
        assert_eq!(
            classify("grep", 2, "grep: unrecognized option: z"),
            ErrorCategory::InvalidFlag
        );
        assert_eq!(
            classify("grep", 2, "grep: missing.txt: No such file or directory"),
            ErrorCategory::MissingFile
        );
        assert_eq!(
            classify("sed", 1, "sed: can't read secret.txt: Permission denied"),
            ErrorCategory::PermissionDenied
        );
        assert_eq!(
            classify("find", 1, "find: nosuchdir: No such file or directory"),
            ErrorCategory::MissingFile
        );
        assert_eq!(
            classify("awk", 2, "awk: illegal option -- Z"),
            ErrorCategory::InvalidFlag
        );
    }

    #[test]
    fn timeout_exit_and_message_shapes() {
        // GNU timeout(1) convention: exit 124.
        assert_eq!(classify("grep", 124, ""), ErrorCategory::Timeout);
        // Message-shape fallback regardless of exit.
        assert_eq!(
            classify("awk", 1, "awk: command timed out"),
            ErrorCategory::Timeout
        );
    }

    // --- Record and span integration --------------------------------------

    #[test]
    fn tool_error_carries_inputs_and_category() {
        let err = classify_error("grep", 2, "grep: unmatched [");
        assert_eq!(err.utility, "grep");
        assert_eq!(err.exit, 2);
        assert_eq!(err.category, ErrorCategory::MalformedPattern);
        assert_eq!(err.stderr, "grep: unmatched [");
    }

    #[test]
    fn tool_error_attrs_have_stable_keys() {
        let err = classify_error("grep", 2, "grep: unmatched [");
        let attrs = err.to_attrs();
        assert_eq!(
            attrs.get("spiral.tool.error"),
            Some(&json!("malformed_pattern"))
        );
        assert_eq!(attrs.get("spiral.tool.utility"), Some(&json!("grep")));
        assert_eq!(attrs.get("spiral.tool.exit"), Some(&json!(2)));
    }

    #[test]
    fn tool_error_span_carries_category_attribute() {
        let err = classify_error("grep", 2, "grep: unmatched [");
        let span = tool_error_span(&err, "2026-12-17T00:00:00Z", "spiral-test/0.1");
        assert_eq!(
            span.attrs.get("spiral.tool.error"),
            Some(&json!("malformed_pattern"))
        );
        assert_eq!(
            span.attrs.get("spiral.tool.factory"),
            Some(&json!("spiral-test/0.1"))
        );
        assert_eq!(span.stage, Stage::Run);
    }

    #[test]
    fn category_names_are_stable_snake_case() {
        assert_eq!(ErrorCategory::MalformedPattern.name(), "malformed_pattern");
        assert_eq!(ErrorCategory::InvalidFlag.name(), "invalid_flag");
        assert_eq!(ErrorCategory::MissingFile.name(), "missing_file");
        assert_eq!(ErrorCategory::PermissionDenied.name(), "permission_denied");
        assert_eq!(ErrorCategory::Timeout.name(), "timeout");
        assert_eq!(ErrorCategory::Unknown.name(), "unknown");
    }
}
