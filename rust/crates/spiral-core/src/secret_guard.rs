//! `spiral_core::secret_guard` — the assignment-style secret redaction
//! guard (issue #4735).
//!
//! One shared predicate ([`is_secret_value`] / [`is_secret_assignment`])
//! decides what counts as a secret-like assignment; both the text
//! redactor ([`redact_assignments`]) and the retry-command suggestion
//! guard ([`redact_command`]) call it rather than matching on their own.
//!
//! Narrowness rules (what keeps prose and titles out):
//! - key is one identifier or flag name suggesting a credential (a
//!   credential keyword such as `token`, `secret`, `password`,
//!   `credential`, or a `key`/`auth`/`pwd` word segment — never an
//!   enumerated list of command flags, so new flags work unchanged);
//! - separator is `=`, `:`, or (only for `-`-prefixed flags) horizontal
//!   whitespace; spaces alone after a bare word never form an assignment,
//!   so prose like "API key rotation policy" is untouched;
//! - value is a single non-whitespace token of at least
//!   [`MIN_SECRET_VALUE_LEN`] characters with both letters and digits,
//!   and is not a known placeholder or variable reference.
//!
//! Replacement touches only the value characters: a `<redacted:N>` length
//! indicator (N = value character count) replaces the value while key,
//! separator, quotes, and surrounding text stay byte-for-byte identical.
//! The replacement alphabet excludes `"` and `\`, so passing serialized
//! JSON text through this guard leaves it valid JSON.
//!
//! Retry safety: [`DiagnosticPayload`] carries an explicit
//! [`EffectsApplied`] signal (never inferred from exit codes or prose)
//! and an explicit [`OutcomeClass`] (`definite_refusal` vs
//! `uncertain_outcome`). When effects may have been applied or the
//! caller does not know, redaction of retry-relevant input is refused.
//! Redacted diagnostic copies are marked `input_redacted` and never
//! replace the unredacted [`RetrySource`] a retry executes from.
//!
//! Pure: takes data and returns data — no I/O, clock, or process
//! spawning (ADR-0001 D2).

use serde::{Deserialize, Serialize};

/// Minimum character count for a value token to look like a credential.
pub const MIN_SECRET_VALUE_LEN: usize = 8;

/// Keyword substrings in a (lowercased) key name that suggest a
/// credential, regardless of which command or flag introduced it.
const CREDENTIAL_KEY_HINTS: [&str; 17] = [
    "token",
    "secret",
    "password",
    "passwd",
    "credential",
    "apikey",
    "api_key",
    "api-key",
    "privatekey",
    "private_key",
    "private-key",
    "accesskey",
    "access_key",
    "access-key",
    "signing_key",
    "signing-key",
    "authorization",
];

/// Word segments (split on `_`, `-`, `.`) that mark a key as
/// credential-bearing without matching unrelated words like `author`.
const CREDENTIAL_KEY_SEGMENTS: [&str; 4] = ["key", "auth", "pwd", "pass"];

/// Exact placeholder values that must never be redacted (case-insensitive).
const PLACEHOLDERS: [&str; 19] = [
    "changeme",
    "change-me",
    "change_me",
    "password",
    "secret",
    "token",
    "apikey",
    "api_key",
    "placeholder",
    "example",
    "dummy",
    "redacted",
    "replace-me",
    "replace_me",
    "todo",
    "tbd",
    "none",
    "null",
    "unknown",
];

// ------------------------------------------------------------- predicate

/// Whether a key name suggests a credential (substrings like `token` or
/// `secret`, or whole `key`/`auth`/`pwd`/`pass` segments). Works for any
/// newly introduced flag whose name indicates a credential; no flag list.
pub fn is_credential_key(key: &str) -> bool {
    let bare = key.trim_start_matches('-');
    if bare.is_empty() || !bare.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    if !bare
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return false;
    }
    let lower = bare.to_ascii_lowercase();
    if CREDENTIAL_KEY_HINTS.iter().any(|hint| lower.contains(hint)) {
        return true;
    }
    lower
        .split(['_', '-', '.'])
        .any(|seg| CREDENTIAL_KEY_SEGMENTS.contains(&seg))
}

/// Whether a value is a known placeholder rather than a live credential.
pub fn is_placeholder(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    if PLACEHOLDERS.contains(&lower.as_str()) {
        return true;
    }
    lower.starts_with("changeme")
        || lower.starts_with("placeholder")
        || lower.starts_with("your-")
        || lower.starts_with("your_")
        || value.chars().all(|c| matches!(c, 'x' | 'X' | '*'))
}

/// The shared secret-value predicate: given a key name and one candidate
/// value token, decides whether this pair carries a secret-like value.
pub fn is_secret_value(key: &str, value: &str) -> bool {
    if value.chars().count() < MIN_SECRET_VALUE_LEN {
        return false;
    }
    if value.chars().any(char::is_whitespace) {
        return false;
    }
    if !value.bytes().any(|b| b.is_ascii_alphabetic()) || !value.bytes().any(|b| b.is_ascii_digit())
    {
        return false;
    }
    is_credential_key(key) && !is_placeholder(value)
}

// ------------------------------------------------------ candidate parser

/// Byte span of one syntactic candidate assignment: key at the start,
/// value characters in `[value_start, value_end)` (inside any quotes).
#[derive(Debug, Clone, Copy)]
struct Candidate {
    key_end: usize,
    value_start: usize,
    value_end: usize,
}

fn is_key_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

fn is_value_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'/' | b'=' | b'.' | b'-')
}

fn skip_hspace(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t') {
        i += 1;
    }
    i
}

/// Parse one candidate starting at byte `start` (a key start boundary).
/// Returns the candidate and the outer end offset (past a closing quote,
/// when present) so callers can check whole-string consumption.
fn parse_candidate(text: &str, start: usize) -> Option<(Candidate, usize)> {
    let b = text.as_bytes();
    let n = b.len();
    if start >= n {
        return None;
    }
    let mut i = start;
    if b[i] == b'-' {
        i += 1;
        if i < n && b[i] == b'-' {
            i += 1;
        }
    }
    let is_flag = i > start && b[start] == b'-';
    // Key body starts with an ASCII letter.
    if i >= n || !b[i].is_ascii_alphabetic() {
        return None;
    }
    while i < n && is_key_byte(b[i]) {
        i += 1;
    }
    let key_end = i;

    // Separator: optional horizontal space, optional closing key quote
    // (JSON `"password":"..."`), then `=` or `:`; or horizontal space
    // alone for `-` flags.
    let after_space = skip_hspace(b, i);
    let mut p = after_space;
    let mut skipped_quote = false;
    if p < n && matches!(b[p], b'"' | b'\'') {
        let q_end = skip_hspace(b, p + 1);
        if q_end < n && matches!(b[q_end], b'=' | b':') {
            p = q_end;
            skipped_quote = true;
        }
    }

    let value_open = if p < n && matches!(b[p], b'=' | b':') {
        skip_hspace(b, p + 1)
    } else if is_flag && !skipped_quote && after_space > key_end {
        after_space
    } else {
        return None;
    };

    let (value_start, inner_end) = if value_open < n && matches!(b[value_open], b'"' | b'\'') {
        let inner = value_open + 1;
        let mut end = inner;
        while end < n && is_value_byte(b[end]) {
            end += 1;
        }
        (inner, end)
    } else {
        let mut end = value_open;
        while end < n && is_value_byte(b[end]) {
            end += 1;
        }
        (value_open, end)
    };

    // Leave trailing sentence periods outside the value span.
    let mut value_end = inner_end;
    while value_end > value_start && b[value_end - 1] == b'.' {
        value_end -= 1;
    }
    if value_end == value_start {
        return None;
    }
    let outer_end = if inner_end < n
        && value_start > 0
        && matches!(b[value_start - 1], b'"' | b'\'')
        && b[inner_end] == b[value_start - 1]
    {
        inner_end + 1
    } else {
        value_end
    };
    Some((
        Candidate {
            key_end,
            value_start,
            value_end,
        },
        outer_end,
    ))
}

/// The shared predicate over one whole assignment string (`KEY=VALUE`,
/// `KEY: VALUE`, `--flag=VALUE`, or space-separated `--flag VALUE`).
/// True iff the entire (trimmed) string is one secret-like assignment and
/// nothing else; [`redact_assignments`] calls this on every candidate it
/// finds, so predicate and redactor cannot drift apart.
pub fn is_secret_assignment(text: &str) -> bool {
    let s = text.trim();
    let Some((cand, outer_end)) = parse_candidate(s, 0) else {
        return false;
    };
    outer_end == s.len()
        && is_secret_value(&s[..cand.key_end], &s[cand.value_start..cand.value_end])
}

/// Advance past one syntactic word when no assignment started at `i`, so
/// a long non-assignment word is never rescanned suffix by suffix.
fn next_word_offset(b: &[u8], i: usize) -> usize {
    let mut j = i + 1;
    while j < b.len() && is_key_byte(b[j]) {
        j += 1;
    }
    j
}

/// Find `(value_start, value_end)` spans for every assignment candidate
/// in `text` that the shared predicate ([`is_secret_assignment`]) accepts.
fn secret_value_spans(text: &str) -> Vec<(usize, usize)> {
    let b = text.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let boundary = i == 0 || !is_key_byte(b[i - 1]);
        if boundary {
            if let Some((cand, outer_end)) = parse_candidate(text, i) {
                // Single source of truth: the shared predicate judges the
                // exact candidate slice the redactor is looking at.
                if is_secret_assignment(&text[i..outer_end]) {
                    spans.push((cand.value_start, cand.value_end));
                }
                i = outer_end.max(i + 1);
                continue;
            }
            if b[i].is_ascii_alphabetic() || b[i] == b'_' || b[i] == b'-' {
                i = next_word_offset(b, i);
                continue;
            }
        }
        i += 1;
    }
    spans
}

/// Whether `text` contains at least one secret-like assignment — the
/// boolean predicate form of [`redact_assignments`], backed by the exact
/// same matcher.
pub fn is_secret_like(text: &str) -> bool {
    !secret_value_spans(text).is_empty()
}

// -------------------------------------------------------------- redactor

/// The length-indicator replacement for one secret value: character count,
/// never any byte of the original value.
pub fn length_indicator(value: &str) -> String {
    format!("<redacted:{}>", value.chars().count())
}

/// Replace only the value of every secret-like assignment in `text` with
/// its [`length_indicator`], preserving key, separator, quotes, and all
/// surrounding diagnostic text byte-for-byte. Calls the shared predicate
/// on every candidate; idempotent.
pub fn redact_assignments(text: &str) -> String {
    let spans = secret_value_spans(text);
    if spans.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (vs, ve) in spans {
        if vs < last {
            continue;
        }
        out.push_str(&text[last..vs]);
        out.push_str(&length_indicator(&text[vs..ve]));
        last = ve;
    }
    out.push_str(&text[last..]);
    out
}

/// Suggestion guard for retry commands: keeps command structure, argument
/// names, flags and non-secret values intact and substitutes redacted
/// values using the shared predicate and redactor. Output is for
/// diagnostics only — never the source a retry executes from.
pub fn redact_command(command: &str) -> String {
    redact_assignments(command)
}

/// Apply [`redact_assignments`] to string leaves of a JSON document only:
/// JSON object keys and bare structured token values (such as a session
/// `token_id` of `"sess-…"`) are never themselves parsed as assignments,
/// while assignments embedded in diagnostic message text are scrubbed.
pub fn redact_json_values(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(text) => serde_json::Value::String(redact_assignments(text)),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(redact_json_values).collect())
        }
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), redact_json_values(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// JSON-aware redaction boundary for serialized API and stream payloads:
/// when `text` is JSON, scrubs assignments inside string values and leaves
/// byte-identical JSON alone; otherwise treats `text` as plain text.
pub fn redact_json_assignments(text: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(value) => {
            let redacted = redact_json_values(&value);
            if redacted == value {
                text.to_string()
            } else {
                serde_json::to_string(&redacted).unwrap_or_else(|_| text.to_string())
            }
        }
        Err(_) => redact_assignments(text),
    }
}

// ------------------------------------------- diagnostic retry payload

/// Explicit side-effect signal carried by a diagnostic payload. Never
/// inferred from an exit code, HTTP status or message wording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EffectsApplied {
    /// Definite refusal before anything ran: no effects applied.
    No,
    /// Effects were or may have been applied (partial write, timeout after dispatch).
    Yes,
    /// Caller does not know whether effects were applied (fail-safe default).
    #[default]
    Unknown,
}

impl EffectsApplied {
    /// Whether retry-relevant input may be redacted: only an explicit `No`.
    pub fn allows_redaction(self) -> bool {
        matches!(self, EffectsApplied::No)
    }
}

/// How a command attempt ended, kept distinct from the effects signal so
/// callers never conflate "refused" with "timed out after sending".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeClass {
    /// Refused outright before execution (validation, authz, policy refusal).
    DefiniteRefusal,
    /// Outcome unknown (timeout, dropped connection after send, ambiguous 5xx).
    UncertainOutcome,
}

/// Guidance a consumer shows or follows for retrying.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryGuidance {
    /// Retry the original command from the unredacted source record.
    RetryOriginal,
    /// Do not blind-retry: inspect target state before deciding.
    InspectBeforeRetry,
}

/// Unredacted command source held outside diagnostic surfaces (run ledger,
/// retry queue, caller memory). A retry always reconstructs its command
/// from here, never from a [`DiagnosticPayload`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetrySource {
    command: String,
}

impl RetrySource {
    /// Keep the original command verbatim as the authoritative retry source.
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
        }
    }

    /// The unredacted original command.
    pub fn command(&self) -> &str {
        &self.command
    }

    /// Reconstruct the command a retry executes from the unredacted source.
    pub fn retry_command(&self) -> String {
        self.command.clone()
    }

    /// Produce the scrubbed (or, when effects are not ruled out, verbatim)
    /// diagnostic payload for this command. `self` stays unredacted.
    pub fn diagnostic(
        &self,
        message: &str,
        outcome: OutcomeClass,
        effects_applied: EffectsApplied,
    ) -> DiagnosticPayload {
        DiagnosticPayload::from_source(message, Some(&self.command), outcome, effects_applied)
    }
}

/// Operator-facing diagnostic record for an error and its suggested retry
/// command. Diagnostic copy only: when `input_redacted` is true the
/// original input cannot be recovered from this payload and must come
/// from the caller's unredacted source (`RetrySource` / run ledger).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticPayload {
    /// Diagnostic message (scrubbed when redaction is allowed).
    pub message: String,
    /// Suggested retry command copy — structure and argument names kept,
    /// secret values replaced with length indicators when redacted.
    pub suggested_command: Option<String>,
    /// Explicit outcome class: definite refusal vs uncertain outcome.
    pub outcome: OutcomeClass,
    /// Explicit effects-applied signal (defaults to `unknown`, never inferred).
    #[serde(default)]
    pub effects_applied: EffectsApplied,
    /// True when redaction removed secret material from this copy, so the
    /// original input is not recoverable from the diagnostic copy alone.
    pub input_redacted: bool,
}

impl DiagnosticPayload {
    /// Build a diagnostic payload from unredacted source strings. Redacts
    /// only when `effects_applied` is explicitly [`EffectsApplied::No`];
    /// when `Yes` or `Unknown` both message and command pass through
    /// untouched and `input_redacted` stays false.
    pub fn from_source(
        message: &str,
        source_command: Option<&str>,
        outcome: OutcomeClass,
        effects_applied: EffectsApplied,
    ) -> Self {
        if effects_applied.allows_redaction() {
            let clean_message = redact_assignments(message);
            let clean_command = source_command.map(redact_command);
            let input_redacted = clean_message != message
                || match (&clean_command, source_command) {
                    (Some(clean), Some(orig)) => clean != orig,
                    _ => false,
                };
            DiagnosticPayload {
                message: clean_message,
                suggested_command: clean_command,
                outcome,
                effects_applied,
                input_redacted,
            }
        } else {
            DiagnosticPayload {
                message: message.to_string(),
                suggested_command: source_command.map(str::to_string),
                outcome,
                effects_applied,
                input_redacted: false,
            }
        }
    }

    /// Retry guidance driven by the distinct outcome and explicit effects
    /// signal: verbatim retry only on a definite refusal with `effects_applied`
    /// = `no`; every other combination requires inspecting target state.
    pub fn retry_guidance(&self) -> RetryGuidance {
        if self.outcome == OutcomeClass::DefiniteRefusal
            && self.effects_applied == EffectsApplied::No
        {
            RetryGuidance::RetryOriginal
        } else {
            RetryGuidance::InspectBeforeRetry
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predicate_and_redactor_agree_on_assignment_patterns() {
        let cases = [
            ("token=Abcd1234Efgh", "token=", "Abcd1234Efgh"),
            ("API_KEY: \"9f8e7d6c5b4a\"", "API_KEY: \"", "9f8e7d6c5b4a"),
            ("--vault-token Zz9y8x7w6v", "--vault-token ", "Zz9y8x7w6v"),
            ("password=Sup3rSecret99", "password=", "Sup3rSecret99"),
            (
                r#"password":"Passw0rd1234""#,
                r#"password":""#,
                "Passw0rd1234",
            ),
        ];
        for (text, prefix, value) in cases {
            assert!(is_secret_assignment(text), "predicate should accept {text}");
            assert!(is_secret_like(text), "predicate should find {text}");
            let redacted = redact_assignments(text);
            assert!(
                redacted.contains(prefix),
                "key/separator/quotes preserved: {redacted}"
            );
            assert!(
                !redacted.contains(value),
                "value must not survive: {redacted}"
            );
            assert!(
                redacted.contains(&length_indicator(value)),
                "length indicator expected: {redacted}"
            );
            assert!(!is_secret_like(&redacted), "redacted output is clean");
            // Idempotence.
            assert_eq!(redact_assignments(&redacted), redacted);
        }
        // Embedded in surrounding prose with a delimiter tail, only the value changes.
        assert_eq!(
            redact_assignments("password=Sup3rSecret99, done"),
            "password=<redacted:13>, done"
        );
    }

    #[test]
    fn redactor_preserves_surrounding_diagnostic_text() {
        let line = "connect failed token=Abcd1234Efgh retry after 30s (attempt 2)";
        let clean = redact_assignments(line);
        assert_eq!(
            clean,
            "connect failed token=<redacted:12> retry after 30s (attempt 2)"
        );
        let punct = "bad credentials (password=Sup3rSecret1). Check config.";
        assert_eq!(
            redact_assignments(punct),
            "bad credentials (password=<redacted:12>). Check config."
        );
    }

    #[test]
    fn negative_controls_are_never_redacted() {
        let negatives = [
            // Ordinary prose titles.
            "Secret token rotation runbook",
            "Password reset and recovery policy",
            "API key management overview",
            "Token-based authentication design",
            "Credential rotation guide",
            "api key rotation policy",
            // Short values (< MIN_SECRET_VALUE_LEN).
            "token=abc123",
            "password=ab12cd",
            "secret=xyz99",
            // All-letter values (no digit mix).
            "password=correcthorse",
            "token=abcdefghij",
            "secret: hunterandhunters",
            // Known placeholders.
            "token=changeme123",
            "password=your_password_here",
            "api_key=placeholder123",
            "secret=<redacted>",
            "token=XXXXXXXX",
            "password=${DB_PASSWORD}",
            "password=$DB_PASSWORD",
            // Non-assignment lookalikes.
            "monkey=abcdefghij12",
            "author=JohnDoe123456",
        ];
        for text in negatives {
            assert!(!is_secret_like(text), "must not flag: {text}");
            assert!(!is_secret_assignment(text), "must not accept: {text}");
            assert_eq!(redact_assignments(text), text, "must not change: {text}");
        }
    }

    #[test]
    fn no_enumerated_flag_list_and_new_flags_work() {
        // Static check: the implementation (everything before tests) names
        // zero flag literals such as "--some-flag". Credential keywords only.
        let impl_src = include_str!("secret_guard.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap_or("");
        assert!(
            !impl_src.contains("\"--"),
            "guard must not enumerate command flags"
        );

        // Brand-new flags never named anywhere in the module: handled purely
        // by the shared predicate on key shape + value shape.
        for flag in [
            "--zz-quantum-credential",
            "--brand-new-token-v42",
            "--x9-password-hash-key",
        ] {
            let cmd = format!("deploy-tool {flag} N3wFlagValue987 extra-arg");
            let cleaned = redact_command(&cmd);
            assert_eq!(
                cleaned,
                format!("deploy-tool {flag} <redacted:15> extra-arg")
            );
            assert!(!cleaned.contains("N3wFlagValue987"));
            assert!(is_secret_like(&cmd));
        }
    }

    #[test]
    fn retry_command_reconstructable_from_unredacted_source() {
        let original = "spiral deploy --region us-east-1 --replicas 3 --vault-token SecRet987654xy";
        let source = RetrySource::new(original);
        let payload = source.diagnostic(
            "deploy auth failed token=SecRet987654xy",
            OutcomeClass::DefiniteRefusal,
            EffectsApplied::No,
        );

        let suggested = payload
            .suggested_command
            .as_deref()
            .unwrap_or_else(|| panic!("suggested command missing"));
        assert!(suggested.contains("spiral deploy"));
        assert!(suggested.contains("--vault-token "));
        assert!(suggested.contains("--region us-east-1 --replicas 3"));
        assert!(suggested.contains("<redacted:14>"));
        assert!(!suggested.contains("SecRet987654xy"));
        assert!(payload.input_redacted, "copy must be marked unrecoverable");

        // Serialized diagnostic JSON never carries the secret.
        let json = serde_json::to_string(&payload).unwrap_or_else(|e| panic!("serialize: {e}"));
        assert!(!json.contains("SecRet987654xy"));
        assert!(json.contains("\"input_redacted\":true"));

        // The unredacted source reconstructs the exact retry command.
        assert_eq!(source.retry_command(), original);
        assert_eq!(payload.retry_guidance(), RetryGuidance::RetryOriginal);
    }

    #[test]
    fn redaction_skipped_when_effects_applied_or_unknown() {
        let original = "spiral release --token SecRet987654xy";
        let secret_msg = "publish failed password=Passw0rd9876";
        for effects in [EffectsApplied::Yes, EffectsApplied::Unknown] {
            let payload = DiagnosticPayload::from_source(
                secret_msg,
                Some(original),
                OutcomeClass::UncertainOutcome,
                effects,
            );
            assert_eq!(payload.suggested_command.as_deref(), Some(original));
            assert_eq!(payload.message, secret_msg);
            assert!(!payload.input_redacted);
            assert_eq!(payload.retry_guidance(), RetryGuidance::InspectBeforeRetry);
            assert!(!effects.allows_redaction());
        }

        // Explicit signal, never inferred: even a definite refusal with
        // unknown effects refuses redaction and blocks blind retry.
        let uncertain_refusal = DiagnosticPayload::from_source(
            secret_msg,
            Some(original),
            OutcomeClass::DefiniteRefusal,
            EffectsApplied::Unknown,
        );
        assert_eq!(
            uncertain_refusal.suggested_command.as_deref(),
            Some(original)
        );
        assert!(!uncertain_refusal.input_redacted);
        assert_eq!(
            uncertain_refusal.retry_guidance(),
            RetryGuidance::InspectBeforeRetry
        );

        // Missing field on read defaults to Unknown (fail-safe).
        let decoded: DiagnosticPayload = serde_json::from_str(
            r#"{"message":"m","suggested_command":"c --token Abcd1234ef","outcome":"definite_refusal","input_redacted":false}"#,
        )
        .unwrap_or_else(|e| panic!("decode: {e}"));
        assert_eq!(decoded.effects_applied, EffectsApplied::Unknown);
        assert_eq!(decoded.retry_guidance(), RetryGuidance::InspectBeforeRetry);
    }

    #[test]
    fn definite_refusal_and_uncertain_outcome_drive_distinct_guidance() {
        let refusal = DiagnosticPayload::from_source(
            "rejected by policy",
            Some("tool --token Abcd1234ef"),
            OutcomeClass::DefiniteRefusal,
            EffectsApplied::No,
        );
        let uncertain = DiagnosticPayload::from_source(
            "timed out after sending",
            Some("tool --token Abcd1234ef"),
            OutcomeClass::UncertainOutcome,
            EffectsApplied::Unknown,
        );
        assert_eq!(refusal.outcome, OutcomeClass::DefiniteRefusal);
        assert_eq!(uncertain.outcome, OutcomeClass::UncertainOutcome);
        assert_ne!(refusal.retry_guidance(), uncertain.retry_guidance());
        assert_eq!(refusal.retry_guidance(), RetryGuidance::RetryOriginal);
        assert_eq!(
            uncertain.retry_guidance(),
            RetryGuidance::InspectBeforeRetry
        );
        assert!(refusal.input_redacted);
        assert!(!uncertain.input_redacted);

        // Distinct wire representations.
        let r_json = serde_json::to_string(&refusal).unwrap_or_else(|e| panic!("json: {e}"));
        let u_json = serde_json::to_string(&uncertain).unwrap_or_else(|e| panic!("json: {e}"));
        assert!(r_json.contains("\"outcome\":\"definite_refusal\""));
        assert!(r_json.contains("\"effects_applied\":\"no\""));
        assert!(u_json.contains("\"outcome\":\"uncertain_outcome\""));
        assert!(u_json.contains("\"effects_applied\":\"unknown\""));

        // Uncertain outcome even with effects explicitly `No` stays inspect-first.
        let rare = DiagnosticPayload::from_source(
            "timeout",
            Some("tool --token Abcd1234ef"),
            OutcomeClass::UncertainOutcome,
            EffectsApplied::No,
        );
        assert_eq!(rare.retry_guidance(), RetryGuidance::InspectBeforeRetry);
        assert!(rare.input_redacted);
    }

    #[test]
    fn json_boundary_scrubs_text_leaves_not_structured_credentials() {
        let doc = serde_json::json!({
            "token_id": "sess-abcd1234ef567890",
            "secret": "Abcd1234Efgh5678",
            "error": "upstream failed token=Abcd1234Efgh",
        })
        .to_string();
        let out = redact_json_assignments(&doc);
        let parsed: serde_json::Value =
            serde_json::from_str(&out).unwrap_or_else(|e| panic!("valid JSON: {e}"));
        assert_eq!(
            parsed.get("token_id").and_then(|v| v.as_str()),
            Some("sess-abcd1234ef567890")
        );
        assert_eq!(
            parsed.get("secret").and_then(|v| v.as_str()),
            Some("Abcd1234Efgh5678")
        );
        assert_eq!(
            parsed.get("error").and_then(|v| v.as_str()),
            Some("upstream failed token=<redacted:12>")
        );
        // Unchanged documents pass through byte-identically.
        let clean = r#"{"token_id":"sess-abc","ok":true}"#;
        assert_eq!(redact_json_assignments(clean), clean);
    }

    #[test]
    fn suggestion_guard_shares_redactor_verdict() {
        // Both `--flag value` and `--flag=value` forms go through the one
        // shared matcher; non-secret arguments and flags stay untouched.
        let cmd = "retryctl run --region eu-west-2 --zz-next-auth-token Zq8w2e9r4t5 --flag=other --yy-api-key=Kp9m3n7b6v5 --dry-run";
        let via_suggestion = redact_command(cmd);
        let via_redactor = redact_assignments(cmd);
        assert_eq!(via_suggestion, via_redactor);
        assert_eq!(
            via_suggestion,
            "retryctl run --region eu-west-2 --zz-next-auth-token <redacted:11> --flag=other --yy-api-key=<redacted:11> --dry-run"
        );
        assert!(is_secret_like(cmd));
        assert!(!is_secret_like(&via_suggestion));
    }
}
