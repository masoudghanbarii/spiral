//! Trace summary redaction (issue #3341): the boundary between raw trace
//! spans and the compact summary a run hands off to a provider model or
//! verifier.
//!
//! Tool invocations in the trace store carry their arguments twice: in
//! structured `input`/`output` payloads and inside the display title
//! (`"file_read /Users/me/.env"`, `shell_exec` titles that are the raw
//! command line, `file_read(path=...)`). Passing raw display titles or raw
//! tool names through to a handoff summary leaks paths, commands and
//! secrets, inflates tokens and hands the next model untrusted text.
//!
//! This module is pure and read-only with respect to persisted data:
//! - It borrows raw entries (`&TraceSummaryEntry`) or spans (`&[Span]`) and
//!   returns owned [`RedactedSummaryEntry`] values. It never mutates spans,
//!   JSONL files or cost/credit records.
//! - Tool names survive only when they match [`DEFAULT_TOOL_ALLOWLIST`] (or
//!   a caller-configured allowlist) exactly; anything else becomes
//!   [`UNKNOWN_TOOL`].
//! - Display titles are sanitized on the string itself, independently of
//!   `input`/`output`. Argument-bearing titles collapse to the canonical
//!   tool label; only allowlisted or `unknown` tool labels are guaranteed
//!   to survive. Structured `input`/`output` payloads are not part of
//!   [`RedactedSummaryEntry`] at all.
//! - `item_id` is copied through unchanged on every entry so a consumer
//!   can retrieve the full record from the trace store.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

use crate::span::Span;

/// The label substituted for any tool name not on the allowlist.
pub const UNKNOWN_TOOL: &str = "unknown";

/// Canonical tool names safe to include by name in a provider-bound
/// summary. Includes the file, shell and search operations the daemon and
/// agent sessions invoke; anything not listed here (or in
/// [`TraceRedactionConfig::extra_tools`]) redacts to [`UNKNOWN_TOOL`].
pub const DEFAULT_TOOL_ALLOWLIST: &[&str] = &[
    // Canonical summary names.
    "file_read",
    "file_write",
    "file_edit",
    "shell_exec",
    "search",
    "grep",
    "glob",
    "list_dir",
    "web_search",
    "web_fetch",
    // Tool names Spiral's own sessions and runners invoke today.
    "read",
    "write",
    "edit",
    "bash",
    "shell",
    "run_command",
    "write_file",
    "read_issue",
    "read_trace",
    "read_run_log",
    "git_status",
    "git_diff",
];

/// Span kinds that represent a tool invocation when reading summaries off
/// trace spans (the spellings `credential_lifecycle` and transcript parsers
/// recognise).
const TOOL_SPAN_KINDS: [&str; 5] = [
    "tool_use",
    "tool_execution",
    "tool_call",
    "tool",
    "tool_result",
];

/// Shell / command-execution tool labels whose display title is (or starts
/// with) a command line. For these, no part of the raw title is safe to
/// carry over: only the canonical label survives.
const COMMAND_TOOLS: [&str; 4] = ["shell_exec", "bash", "shell", "run_command"];

/// Keys that introduce a multi-word argument value after `key: value`
/// (`command: ls -la /tmp`); everything after them in that segment is the
/// value, not label prose.
const VALUE_KEYS: [&str; 19] = [
    "command", "cmd", "shell", "script", "args", "input", "query", "pattern", "path", "file",
    "filepath", "url", "code", "cwd", "env", "token", "secret", "password", "text",
];

/// Configuration for the tool-name allowlist. Extensible via configuration
/// files (deserializes from TOML/JSON, e.g. `[trace_redaction]` with
/// `extra_tools = [...]`) or programmatically.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceRedactionConfig {
    /// Extra canonical tool names allowed in addition to (or instead of,
    /// when `replace_defaults` is set) [`DEFAULT_TOOL_ALLOWLIST`].
    #[serde(default)]
    pub extra_tools: Vec<String>,
    /// Replace the built-in allowlist with `extra_tools` rather than
    /// extending it.
    #[serde(default)]
    pub replace_defaults: bool,
}

impl TraceRedactionConfig {
    /// A config starting from [`DEFAULT_TOOL_ALLOWLIST`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one canonical tool name to the allowlist (builder style).
    #[must_use]
    pub fn with_tool(mut self, tool: impl Into<String>) -> Self {
        self.extra_tools.push(tool.into());
        self
    }

    /// The effective set of allowlisted tool names.
    pub fn allowed_tools(&self) -> BTreeSet<&str> {
        let mut set = BTreeSet::new();
        if !self.replace_defaults {
            set.extend(DEFAULT_TOOL_ALLOWLIST.iter().copied());
        }
        for extra in &self.extra_tools {
            let trimmed = extra.trim();
            if !trimmed.is_empty() {
                set.insert(trimmed);
            }
        }
        set
    }

    /// Whether `tool_name` (exact spelling, surrounding whitespace ignored)
    /// is allowlisted. A name with embedded arguments never matches.
    pub fn is_allowed(&self, tool_name: &str) -> bool {
        let trimmed = tool_name.trim();
        self.allowed_tools().contains(trimmed)
    }

    /// Redact one summary entry under this config.
    pub fn redact_entry(&self, entry: &TraceSummaryEntry) -> RedactedSummaryEntry {
        redact_summary_entry_with(entry, self)
    }

    /// Redact a slice of summary entries under this config.
    pub fn redact_summary(&self, entries: &[TraceSummaryEntry]) -> Vec<RedactedSummaryEntry> {
        redact_summary_with(entries, self)
    }
}

/// One raw summary entry before redaction. Carries the raw `tool_name`,
/// raw display `title` and optional structured `input`/`output` exactly as
/// they were observed; `item_id` identifies the record in the trace store.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TraceSummaryEntry {
    /// Identifier preserved verbatim so downstream consumers can fetch
    /// full detail from the trace store.
    pub item_id: String,
    /// Raw tool name (untrusted: may itself embed arguments).
    pub tool_name: String,
    /// Raw display title (untrusted: may embed arguments even when
    /// `input` and `output` are empty).
    pub title: String,
    /// Structured arguments, if present. Dropped from the redacted entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    /// Structured result, if present. Dropped from the redacted entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
}

impl TraceSummaryEntry {
    /// A raw summary entry with no structured `input`/`output` fields.
    pub fn new(
        item_id: impl Into<String>,
        tool_name: impl Into<String>,
        title: impl Into<String>,
    ) -> Self {
        Self {
            item_id: item_id.into(),
            tool_name: tool_name.into(),
            title: title.into(),
            input: None,
            output: None,
        }
    }

    /// Borrow a summary entry out of a trace span's `attrs` without
    /// mutating the span.
    pub fn from_span(span: &Span) -> Self {
        let item_id = span
            .attrs
            .get("item_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| span.item.as_ref().map(ToString::to_string))
            .unwrap_or_else(|| span.id.clone());
        let tool_name = ["tool", "tool_name"]
            .iter()
            .find_map(|key| span.attrs.get(*key).and_then(Value::as_str))
            .unwrap_or(&span.kind)
            .to_string();
        let title = ["title", "display_title"]
            .iter()
            .find_map(|key| span.attrs.get(*key).and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        let input = span
            .attrs
            .get("input")
            .or_else(|| span.attrs.get("args"))
            .cloned();
        let output = span.attrs.get("output").cloned();
        Self {
            item_id,
            tool_name,
            title,
            input,
            output,
        }
    }
}

/// One summary entry safe to hand off to a provider model or verifier.
/// Only `item_id`, a canonical or `"unknown"` `tool_name` and an
/// argument-free `title` exist — structured argument payloads have no
/// field here and cannot be serialized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedSummaryEntry {
    /// The original entry's `item_id`, unchanged.
    pub item_id: String,
    /// Allowlisted canonical tool name or [`UNKNOWN_TOOL`].
    pub tool_name: String,
    /// Argument-free display title (the canonical tool label whenever the
    /// raw title carried any tool argument content).
    pub title: String,
}

/// Sanitize a tool name against `config`'s allowlist: return the canonical
/// allowlisted spelling on an exact match, else [`UNKNOWN_TOOL`].
pub fn sanitize_tool_name(tool_name: &str, config: &TraceRedactionConfig) -> String {
    let trimmed = tool_name.trim();
    let allowed = config.allowed_tools();
    if allowed.contains(trimmed) {
        // Return the canonical spelling from the set, never extra raw text.
        if let Some(canonical) = DEFAULT_TOOL_ALLOWLIST.iter().find(|name| **name == trimmed) {
            return (*canonical).to_string();
        }
        return trimmed.to_string();
    }
    UNKNOWN_TOOL.to_string()
}

/// Strip argument-bearing substrings out of a raw display title.
///
/// Removes quoted strings (`"…"`, `'…'`, `` `…` ``), JSON and bracket
/// fragments (`{…}`, `[…]`) and parenthesized argument lists (`(…)`)
/// including unclosed ones (an unclosed fragment is dropped through the
/// end of the string rather than leaked), environment references (`$VAR`,
/// `${VAR}`), `key=value` and `key: value` pairs, CLI flags and their
/// values (`--path x`, `-o out`), URLs and file paths (anything with `/`,
/// `\` or a filename dot), filename-like or numeric tokens, and everything
/// after a shell command separator (`;`, `&&`, `||`, `|`). Remaining words
/// are whitespace-normalized.
pub fn sanitize_display_title(title: &str) -> String {
    let stripped = strip_delimited_spans(title);
    let tokens: Vec<&str> = stripped.split_whitespace().collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        // A shell separator starts a new command/pipeline (even attached as
        // `TOKEN;` or `cmd|next`): nothing past it belongs to a safe label.
        if tokens[i].contains([';', '|']) || tokens[i].contains("&&") {
            break;
        }
        let core = tokens[i].trim_matches(|c| c == ',' || c == ';');
        if core.is_empty() {
            i += 1;
            continue;
        }
        // Output/input redirection likewise introduces argument paths.
        if matches!(core, ">" | ">>" | "<") {
            i += 2;
            continue;
        }
        // `key = value` written with spaces around `=`.
        if core == "=" || core.starts_with('=') {
            out.pop();
            i += if core == "=" { 2 } else { 1 };
            continue;
        }
        if let Some((key, value)) = core.split_once('=') {
            if is_key_name(key) {
                // `key=value` or `key=` with the value in the next token.
                i += if value.is_empty() { 2 } else { 1 };
            } else {
                i += 1;
            }
            continue;
        }
        // `key:value` or `key:` followed by its value.
        if let Some((key, value)) = core.split_once(':') {
            if is_key_name(key) {
                if !value.is_empty() {
                    i += 1;
                    continue;
                }
                let lower = key.to_ascii_lowercase();
                if VALUE_KEYS.contains(&lower.as_str()) {
                    // Multi-word argument tail: skip to the end of the segment.
                    i += 1;
                    while i < tokens.len() && !tokens[i].ends_with(',') && !tokens[i].ends_with(';')
                    {
                        i += 1;
                    }
                    if i < tokens.len() {
                        i += 1;
                    }
                    continue;
                }
                // `label: word` — drop the key and its immediate value token.
                i += 2;
                continue;
            }
        }
        // CLI flag (`-la`, `--force`, `--output`): drop the flag and, for a
        // flag without `=`, its value token too.
        if is_flag_token(core) {
            i += if core.contains('=') { 1 } else { 2 };
            continue;
        }
        if is_argument_token(core) {
            i += 1;
            continue;
        }
        out.push(core.to_string());
        i += 1;
    }
    out.join(" ")
}

/// Redact one summary entry with the default allowlist.
pub fn redact_summary_entry(entry: &TraceSummaryEntry) -> RedactedSummaryEntry {
    redact_summary_entry_with(entry, &TraceRedactionConfig::default())
}

/// Redact one summary entry with `config`, reading only `entry` (never
/// mutating it).
pub fn redact_summary_entry_with(
    entry: &TraceSummaryEntry,
    config: &TraceRedactionConfig,
) -> RedactedSummaryEntry {
    let tool_name = sanitize_tool_name(&entry.tool_name, config);
    let title = if tool_name == UNKNOWN_TOOL {
        // A non-allowlisted raw tool name may itself embed arguments; do not
        // let it survive inside the title either.
        UNKNOWN_TOOL.to_string()
    } else {
        safe_title_for_known_tool(&entry.title, entry.tool_name.trim(), &tool_name)
    };
    RedactedSummaryEntry {
        item_id: entry.item_id.clone(),
        tool_name,
        title,
    }
}

/// Redact a summary's entries with the default allowlist.
pub fn redact_summary(entries: &[TraceSummaryEntry]) -> Vec<RedactedSummaryEntry> {
    redact_summary_with(entries, &TraceRedactionConfig::default())
}

/// Redact a summary's entries with `config`.
pub fn redact_summary_with(
    entries: &[TraceSummaryEntry],
    config: &TraceRedactionConfig,
) -> Vec<RedactedSummaryEntry> {
    entries
        .iter()
        .map(|entry| redact_summary_entry_with(entry, config))
        .collect()
}

/// Whether `span` records a tool invocation whose title/tool name needs
/// redaction before appearing in a provider-bound summary.
pub fn is_tool_span(span: &Span) -> bool {
    TOOL_SPAN_KINDS.contains(&span.kind.as_str())
        || span.attrs.get("tool").is_some_and(Value::is_string)
        || span.attrs.get("tool_name").is_some_and(Value::is_string)
}

/// Build the redacted trace summary for a span trail with the default
/// allowlist. Borrows `spans` read-only: stored records and cost data are
/// never touched.
pub fn redact_span_summary(spans: &[Span]) -> Vec<RedactedSummaryEntry> {
    redact_span_summary_with(spans, &TraceRedactionConfig::default())
}

/// Build the redacted trace summary for a span trail with `config`.
pub fn redact_span_summary_with(
    spans: &[Span],
    config: &TraceRedactionConfig,
) -> Vec<RedactedSummaryEntry> {
    spans
        .iter()
        .filter(|span| is_tool_span(span))
        .map(TraceSummaryEntry::from_span)
        .map(|entry| config.redact_entry(&entry))
        .collect()
}

/// Choose the redacted title for an entry whose tool name is allowlisted.
fn safe_title_for_known_tool(title: &str, raw_tool: &str, tool_name: &str) -> String {
    // Command lines never contribute title words.
    if COMMAND_TOOLS.contains(&tool_name) {
        return tool_name.to_string();
    }
    let trimmed = title.trim();
    if trimmed.is_empty() || trimmed == tool_name {
        return tool_name.to_string();
    }
    // `"{tool} {subject}"` / `"tool(args)"` puts arguments after the tool
    // label: the label itself is all that survives.
    if strip_tool_prefix(trimmed, raw_tool).is_some()
        || strip_tool_prefix(trimmed, tool_name).is_some()
    {
        return tool_name.to_string();
    }
    let cleaned = sanitize_display_title(trimmed);
    // Only a title that needed no argument removal is kept verbatim; a title
    // that carried arguments (or still echoes the raw tool name) collapses
    // to the canonical tool label so no adjacent fragment leaks.
    if cleaned.is_empty()
        || cleaned != trimmed
        || (!raw_tool.is_empty() && cleaned.contains(raw_tool))
    {
        return tool_name.to_string();
    }
    cleaned
}

/// If `title` starts with `tool` followed by a non-word boundary, return
/// the tail after the tool label and that one separator.
fn strip_tool_prefix<'a>(title: &'a str, tool: &str) -> Option<&'a str> {
    if tool.is_empty() {
        return None;
    }
    let rest = title.strip_prefix(tool)?;
    let mut chars = rest.chars();
    match chars.next() {
        None => Some(""),
        Some(c) if c.is_whitespace() || matches!(c, '(' | '[' | '{' | ':' | '=' | ',') => {
            Some(chars.as_str().trim_start())
        }
        Some(_) => None,
    }
}

fn is_key_name(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn is_flag_token(token: &str) -> bool {
    let mut chars = token.chars();
    if chars.next() != Some('-') {
        return false;
    }
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => true,
        Some('-') => chars.next().is_some_and(|c| c.is_ascii_alphanumeric()),
        _ => false,
    }
}

fn is_argument_token(token: &str) -> bool {
    if token.chars().any(|c| c.is_ascii_digit()) {
        return true;
    }
    token.chars().any(|c| {
        matches!(
            c,
            '/' | '\\'
                | '.'
                | '$'
                | '{'
                | '}'
                | '['
                | ']'
                | '*'
                | '?'
                | '~'
                | '^'
                | '='
                | ':'
                | '\''
                | '"'
                | '`'
                | '|'
                | '&'
                | ';'
                | '<'
                | '>'
                | '('
                | ')'
        )
    }) || token.starts_with(['~', '.', '-'])
}

/// Remove quoted strings, bracketed/JSON/parenthesized fragments and
/// environment-variable references, preserving surrounding plain words.
/// Unclosed quotes or delimiters swallow the rest of the string so a
/// truncated payload cannot leak its tail.
fn strip_delimited_spans(title: &str) -> String {
    let chars: Vec<char> = title.chars().collect();
    let mut out = String::with_capacity(title.len());
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '"' | '\'' | '`' => {
                i = skip_quoted(&chars, i);
                out.push(' ');
            }
            '(' | '[' | '{' => {
                i = skip_balanced(&chars, i);
                out.push(' ');
            }
            '$' => {
                let next = chars.get(i + 1).copied();
                match next {
                    Some('{') => {
                        i = skip_balanced(&chars, i + 1);
                        out.push(' ');
                    }
                    Some(c) if c.is_ascii_alphanumeric() || c == '_' => {
                        i += 2;
                        while i < chars.len()
                            && (chars[i].is_ascii_alphanumeric() || chars[i] == '_')
                        {
                            i += 1;
                        }
                        out.push(' ');
                    }
                    _ => {
                        out.push('$');
                        i += 1;
                    }
                }
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

fn skip_quoted(chars: &[char], start: usize) -> usize {
    let quote = chars[start];
    let mut i = start + 1;
    while i < chars.len() {
        if quote == '"' && chars[i] == '\\' {
            i = (i + 2).min(chars.len());
            continue;
        }
        if chars[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    i
}

fn skip_balanced(chars: &[char], start: usize) -> usize {
    let open = chars[start];
    let close = match open {
        '(' => ')',
        '[' => ']',
        _ => '}',
    };
    let mut depth = 1usize;
    let mut i = start + 1;
    while i < chars.len() {
        match chars[i] {
            '"' | '\'' | '`' => {
                i = skip_quoted(chars, i);
                continue;
            }
            c if c == open => depth += 1,
            c if c == close => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    i
}
