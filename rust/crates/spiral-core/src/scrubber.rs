//! spiral_core::scrubber — streaming credential scrubber (issue #3370).
//!
//! Sits between an agent's stdout/stderr (and every span's text attributes)
//! and the append-only trace store. Matches are compiled patterns
//! ([`crate::pattern::Pattern`], dependency-free per ADR-0001 D13) covering
//! API key formats, token prefixes, private key headers and connection
//! strings, plus caller-supplied patterns.
//!
//! Two modes share the same compiled rules:
//!
//! - [`CredentialScrubber::push`] / [`CredentialScrubber::flush`] is the
//!   byte-stream transformer for raw output pipes. It holds back at least
//!   `hold_back` trailing bytes (default 4096) plus any tail that is a live
//!   prefix of a match, so a secret split across chunk boundaries is
//!   replaced whole and no fragment leaks early.
//! - [`CredentialScrubber::scrub_text`] scrubs one discrete span string
//!   immediately (so every span's JSONL line is clean on write) while
//!   keeping a bounded raw tail of prior text for cross-span context: a
//!   secret whose start was in a previous span is redacted in this one and
//!   any trailing partial prefix at a chunk end is redacted rather than
//!   written to disk.
//!
//! Pure: holds buffers in memory only — no file I/O, no clock, no spawning.

use crate::pattern::Pattern;
use serde_json::{Map, Value};

/// Default redaction marker replacing every matched secret.
pub const DEFAULT_REDACTION: &str = "[REDACTED]";

/// Default hold-back buffer size in bytes (issue #3370 step 5).
pub const DEFAULT_HOLD_BACK_BYTES: usize = 4096;

/// Built-in secret patterns: API keys, token prefixes, private key blocks
/// and credential-bearing connection strings.
pub fn default_secret_patterns() -> Vec<&'static str> {
    vec![
        // Anthropic / OpenAI style API keys
        "sk-ant-[A-Za-z0-9_-]{20,}",
        "sk-[A-Za-z0-9]{20,}",
        // GitHub tokens
        "ghp_[A-Za-z0-9]{30,}",
        "gho_[A-Za-z0-9]{30,}",
        "ghu_[A-Za-z0-9]{30,}",
        "ghs_[A-Za-z0-9]{30,}",
        "ghr_[A-Za-z0-9]{30,}",
        "github_pat_[A-Za-z0-9_]{20,}",
        // GitLab personal access tokens
        "glpat-[A-Za-z0-9_-]{20}",
        // Slack tokens
        "xox[baprs]-[A-Za-z0-9-]{10,}",
        // AWS access key IDs
        "AKIA[0-9A-Z]{16}",
        // Google API keys
        "AIza[0-9A-Za-z_-]{35}",
        // Stripe live keys
        "(sk_live|rk_live)_[0-9a-zA-Z]{24,}",
        // Bearer tokens in headers / logs
        "(?i)Bearer [A-Za-z0-9._~+/=-]{20,}",
        // Private key headers and PEM blocks
        "-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\\s\\S]*-----END [A-Z0-9 ]*PRIVATE KEY-----",
        "-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----",
        // Connection strings with user:password@ authority
        "[a-zA-Z][a-zA-Z0-9+.-]*://[^:/@\\s]+:[^@/\\s]+@",
        // Assigned secret fields: password=..., api_key: "..." (value part only is matched)
        "(?i)(password|passwd|api_key|apikey|secret_key|access_token|auth_token)[\"']?\\s*[:=]\\s*[\"']?[A-Za-z0-9_+/=-]{12,}",
    ]
}

#[derive(Debug, Clone)]
struct Rule {
    pattern: Pattern,
    replacement: String,
}

/// A compiled, stateful streaming credential scrubber.
#[derive(Debug, Clone)]
pub struct CredentialScrubber {
    rules: Vec<Rule>,
    hold_back: usize,
    redaction: String,
    /// Unflushed stream bytes for `push`/`flush`.
    stream_buf: Vec<u8>,
    /// Raw tail of text already scrubbed via `scrub_text`, kept only in
    /// memory to catch secrets that straddle two span strings.
    context_tail: Vec<u8>,
}

impl Default for CredentialScrubber {
    fn default() -> Self {
        Self::with_defaults()
    }
}

impl CredentialScrubber {
    /// A scrubber with the built-in secret patterns, the default redaction
    /// marker and the default 4096-byte hold-back window.
    pub fn with_defaults() -> Self {
        let rules = default_secret_patterns()
            .into_iter()
            .filter_map(|expr| {
                Pattern::new(expr).ok().map(|pattern| Rule {
                    pattern,
                    replacement: DEFAULT_REDACTION.to_string(),
                })
            })
            .collect();
        Self {
            rules,
            hold_back: DEFAULT_HOLD_BACK_BYTES,
            redaction: DEFAULT_REDACTION.to_string(),
            stream_buf: Vec::new(),
            context_tail: Vec::new(),
        }
    }

    /// Build a scrubber from extra/custom patterns plus the built-in set,
    /// with a custom hold-back window (`hold_back` 0 means no fixed tail
    /// window, still holding partial match prefixes).
    pub fn with_extra_patterns<I, S>(extra: I, hold_back: usize) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut all: Vec<String> = default_secret_patterns()
            .into_iter()
            .map(str::to_string)
            .collect();
        all.extend(extra.into_iter().map(Into::into));
        Self::new(all, hold_back)
    }

    /// Build a scrubber from exactly the supplied regex patterns (plus
    /// none other) and hold-back byte count. Invalid patterns are rejected
    /// with their error text rather than silently skipped.
    pub fn new<I, S>(patterns: I, hold_back: usize) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut rules = Vec::new();
        for expr in patterns {
            let expr = expr.into();
            let pattern = Pattern::new(&expr)?;
            rules.push(Rule {
                pattern,
                replacement: DEFAULT_REDACTION.to_string(),
            });
        }
        Ok(CredentialScrubber {
            rules,
            hold_back,
            redaction: DEFAULT_REDACTION.to_string(),
            stream_buf: Vec::new(),
            context_tail: Vec::new(),
        })
    }

    /// Set a custom redaction marker for subsequent replacements.
    pub fn with_redaction_token(mut self, token: impl Into<String>) -> Self {
        let token = token.into();
        for rule in &mut self.rules {
            rule.replacement = token.clone();
        }
        self.redaction = token;
        self
    }

    /// The configured hold-back window in bytes.
    pub fn hold_back(&self) -> usize {
        self.hold_back
    }

    /// The redaction marker.
    pub fn redaction_marker(&self) -> &str {
        &self.redaction
    }

    /// Non-overlapping match ranges in left-to-right priority order (rules
    /// earlier in the list win overlaps). Ranges are byte offsets in `text`.
    fn match_ranges(&self, text: &str) -> Vec<(usize, usize, String)> {
        let mut taken: Vec<(usize, usize)> = Vec::new();
        let mut out: Vec<(usize, usize, String)> = Vec::new();
        for rule in &self.rules {
            for (s, e) in rule.pattern.find_all(text) {
                if e <= s {
                    continue;
                }
                if taken.iter().any(|&(ts, te)| s < te && ts < e) {
                    continue;
                }
                taken.push((s, e));
                out.push((s, e, rule.replacement.clone()));
            }
        }
        out.sort_by_key(|(s, _, _)| *s);
        out
    }

    fn is_char_boundary(text: &[u8], mut idx: usize) -> usize {
        idx = idx.min(text.len());
        while idx > 0 && idx < text.len() && (text[idx] & 0xC0) == 0x80 {
            idx -= 1;
        }
        idx
    }

    /// Stateless one-shot scrub of a complete string (no hold-back).
    pub fn scrub(&self, text: &str) -> String {
        self.redact_slice(text, None)
    }

    fn redact_slice(&self, text: &str, only_within: Option<(usize, usize)>) -> String {
        let matches = self.match_ranges(text);
        let mut out = Vec::with_capacity(text.len());
        let mut cursor = 0;
        for (s, e, replacement) in matches {
            let mut rs = Self::is_char_boundary(text.as_bytes(), s);
            let mut re = e;
            while re < text.len() && (text.as_bytes()[re] & 0xC0) == 0x80 {
                re += 1;
            }
            if let Some((lo, hi)) = only_within {
                if re <= lo || rs >= hi {
                    continue;
                }
                rs = rs.max(lo);
                re = re.min(hi);
                // Expand again in case boundary clamping split a codepoint.
                rs = Self::is_char_boundary(text.as_bytes(), rs);
                re = re.max(rs);
            }
            if rs < cursor || rs >= re {
                continue;
            }
            out.extend_from_slice(&text.as_bytes()[cursor..rs]);
            out.extend_from_slice(replacement.as_bytes());
            cursor = re;
        }
        if cursor <= text.len() {
            out.extend_from_slice(&text.as_bytes()[cursor..]);
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// Stream transformer: feed raw stdout/stderr bytes, get back clean
    /// bytes safe to write now. Holds back the last `hold_back` bytes and
    /// any in-progress secret match so secrets split across chunks never
    /// leak a fragment.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.stream_buf.extend_from_slice(chunk);
        self.drain_stream(false)
    }

    /// End-of-stream (or explicit flush): scrub and return everything still
    /// held in the buffer.
    pub fn flush(&mut self) -> Vec<u8> {
        self.drain_stream(true)
    }

    fn drain_stream(&mut self, end_of_stream: bool) -> Vec<u8> {
        let buf_len = self.stream_buf.len();
        if buf_len == 0 {
            return Vec::new();
        }
        let mut cut = if end_of_stream {
            buf_len
        } else {
            buf_len.saturating_sub(self.hold_back)
        };
        if !end_of_stream {
            // Never cut in the middle of a match that is still open at the
            // buffer end: pull `cut` back to the match start.
            if let Ok(text) = std::str::from_utf8(&self.stream_buf) {
                for (s, _, _) in self.match_ranges(text) {
                    if s < cut {
                        cut = s;
                    }
                }
                // Also hold back a trailing partial prefix of a secret.

                for rule in &self.rules {
                    if let Some(p) = rule.pattern.trailing_partial_start(&self.stream_buf, 128) {
                        cut = cut.min(p);
                    }
                }
            }
            cut = Self::is_char_boundary(&self.stream_buf, cut);
        }
        if cut == 0 {
            return Vec::new();
        }
        let prefix = &self.stream_buf[..cut];
        let emitted = match std::str::from_utf8(prefix) {
            Ok(text) => self.redact_slice(text, None).into_bytes(),
            Err(_) => {
                // Binary chunk with invalid UTF-8: scrub lossily-converted
                // representation only for matched ASCII secrets; safer to
                // emit lossy text so no raw secret survives encoding.
                self.redact_slice(&String::from_utf8_lossy(prefix), None)
                    .into_bytes()
            }
        };
        self.stream_buf.drain(..cut);
        emitted
    }

    /// Scrub one span text value immediately, keeping cross-value context
    /// so a secret split between two span strings never appears in full in
    /// either, and redacting trailing partial secret prefixes so even
    /// fragments of a boundary-spanning secret do not reach disk.
    pub fn scrub_text(&mut self, text: &str) -> String {
        let tail_len = self.context_tail.len();
        let mut combined_bytes = self.context_tail.clone();
        combined_bytes.extend_from_slice(text.as_bytes());
        let combined_len = combined_bytes.len();
        let combined_str = String::from_utf8_lossy(&combined_bytes).into_owned();

        // Collect edits over `combined`: complete matches plus any
        // trailing partial secret prefix at the end of the text.
        let mut edits: Vec<(usize, usize, String)> = self.match_ranges(&combined_str);

        for rule in &self.rules {
            if let Some(p) = rule.pattern.trailing_partial_start(&combined_bytes, 128) {
                edits.push((p, combined_len, self.redaction.clone()));
            }
        }
        if edits.is_empty() {
            self.remember_tail(text);
            return text.to_string();
        }
        edits.sort_by_key(|(s, e, _)| (*s, std::cmp::Reverse(*e)));
        let mut merged: Vec<(usize, usize, String)> = Vec::new();
        for (s, e, r) in edits {
            if merged.last().is_some_and(|(_, pe, _)| s < *pe) {
                continue;
            }
            merged.push((s, e, r));
        }

        // Project the edits onto the slice [tail_len, combined_len) — the
        // bytes belonging to THIS span string — emitting each intersecting
        // replacement marker at most once and keeping untouched text verbatim.
        let mut out: Vec<u8> = Vec::new();
        let mut cursor = tail_len;
        for (s, e, replacement) in merged {
            let mut rs = Self::is_char_boundary(combined_str.as_bytes(), s).max(tail_len);
            let mut re = e.min(combined_len);
            while re < combined_len && (combined_str.as_bytes()[re] & 0xC0) == 0x80 {
                re += 1;
            }
            if re <= tail_len || rs >= combined_len || re <= rs {
                continue;
            }
            if rs < cursor {
                rs = cursor;
            }
            if rs < cursor || re <= cursor {
                // This edit's visible portion was already emitted.
                if re > cursor {
                    cursor = re;
                }
                continue;
            }
            if rs < cursor || rs > combined_str.len() {
                continue;
            }
            out.extend_from_slice(&combined_str.as_bytes()[cursor..rs]);
            out.extend_from_slice(replacement.as_bytes());
            cursor = re.max(rs);
        }
        if cursor < combined_str.len() {
            out.extend_from_slice(&combined_str.as_bytes()[cursor..]);
        }
        let result = String::from_utf8_lossy(&out).into_owned();

        // Update raw context tail from original input text.
        self.remember_tail(text);
        result
    }

    fn remember_tail(&mut self, text: &str) {
        self.context_tail.extend_from_slice(text.as_bytes());
        // Cross-span context only needs enough bytes for one token.
        let cap = self.hold_back.clamp(128, 512);
        if self.context_tail.len() > cap {
            let mut drop = self.context_tail.len() - cap;
            while drop < self.context_tail.len() && (self.context_tail[drop] & 0xC0) == 0x80 {
                drop += 1;
            }
            self.context_tail.drain(..drop);
        }
    }

    /// Recursively scrub every string value inside a JSON object/array
    /// (keys are left untouched — they are schema field names, and folding
    /// logic reads them).
    pub fn scrub_value(&mut self, value: &mut Value) {
        match value {
            Value::String(s) => {
                *s = self.scrub_text(s);
            }
            Value::Array(items) => {
                for item in items {
                    self.scrub_value(item);
                }
            }
            Value::Object(map) => self.scrub_map(map),
            _ => {}
        }
    }

    /// Scrub all string values of a JSON map in place.
    pub fn scrub_map(&mut self, map: &mut Map<String, Value>) {
        for value in map.values_mut() {
            self.scrub_value(value);
        }
    }
}
