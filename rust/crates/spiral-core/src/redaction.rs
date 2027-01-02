//! spiral_core::redaction — line-bounded credential redaction for span
//! text and error bodies (issues #122 and #5940; ADR-0001 D12).
//!
//! Grammar implemented by the text matcher, per credential label:
//!
//! - **Label**: one of [`SENSITIVE_KEYS`], case-insensitive, not preceded
//!   by an ASCII alphanumeric character (so `subtoken` is not `token`, while
//!   `hook_secret` still matches its trailing `secret`). In JSON-like text
//!   the label may carry a closing quote before the separator.
//! - **Separator**: optional horizontal whitespace (` ` or `\t`, never a
//!   line break), then `=` or `:`.
//! - **Value**: starts after optional horizontal whitespace on the label's
//!   own line and terminates at the end of the line (`\r` or `\n`, never
//!   crossed) or at an unquoted delimiter (` `, `\t`, `"`, `,`, `&`, `}`, `]`).
//!   - **Empty value** (nothing before the line end or delimiter): replaced
//!     by inserting the marker alone at that spot. No character of a
//!     following line is ever consumed, so the next line is untouched.
//!   - **Quoted value** (`"…"` or `'…'`): runs to its matching unescaped
//!     closing quote on the same line (or to the line end if unclosed) and
//!     is replaced whole, quotes included, so an `=` inside it is never
//!     re-parsed as another assignment.
//!   - **Block scalar value** (`|`, `>`, optionally with a chomp/indent
//!     indicator or `#` comment, then end of line): the indented lines
//!     beneath the label line (more leading spaces than the label line,
//!     plus blank lines inside the block) are part of the value and are
//!     replaced together with the block indicator by the marker.
//! - **Already-redacted value**: a value starting with `[REDACTED]` is left
//!   as-is. Combined with replacing whole ranges by the fixed marker and
//!   never shifting surrounding whitespace, a second pass is byte-for-byte
//!   identical to the first (idempotence).
//!
//! Over-redaction policy: a non-empty value on the label's own line is
//! redacted up to the first delimiter even if it is an ordinary word.
//! Plain prose on a line *after* an empty label is never treated as its
//! value — cross-line over-redaction is deliberately absent.

/// Replacement marker written wherever a credential value was removed.
pub const REDACTED: &str = "[REDACTED]";

/// Credential-shaped labels matched case-insensitively in text, alongside
/// the bare `Bearer <token>` form.
pub const SENSITIVE_KEYS: [&str; 30] = [
    "token",
    "secret",
    "password",
    "api_key",
    "apikey",
    "api-key",
    "authorization",
    "credential",
    "access_key",
    "private_key",
    "registration_token",
    // Hyphenated HTTP header forms and token/secret variants (issue #5633):
    // `X-Api-Key`, `Proxy-Authorization`, `Access-Token`, and siblings.
    "x-api-key",
    "proxy-authorization",
    "access-token",
    "access_token",
    "auth-token",
    "auth_token",
    "refresh-token",
    "refresh_token",
    "id-token",
    "id_token",
    "private-token",
    "private_token",
    "client-secret",
    "client_secret",
    "api-secret",
    "api_secret",
    "session-token",
    "x-auth-token",
    "x-gitlab-token",
];

const MARKER: &[u8] = b"[REDACTED]";
const BEARER: &[u8] = b"bearer ";

/// Redact credential values from text: first bare `Bearer <token>` runs,
/// then `key=value`, `key: value` and `"key": "value"` assignments under
/// the line-bounded grammar above. Idempotent and line-bounded.
pub fn redact_secrets(body: &str) -> String {
    redact_secrets_parts(body).0
}

/// `redact_secrets` plus match counts `(bearer values, assignments)` so a
/// caller can count redactions without touching or logging the secret.
pub(crate) fn redact_secrets_parts(body: &str) -> (String, usize, usize) {
    let (without_bearer, bearer_count) = redact_bearer(body);
    let (out, assignment_count) = redact_assignments(&without_bearer);
    (out, bearer_count, assignment_count)
}

/// `Bearer <token>` → `Bearer [REDACTED]`, case-insensitively, stopping at
/// the first space or line break on the same line. An existing marker is
/// left alone so repeated passes are unchanged.
fn redact_bearer(body: &str) -> (String, usize) {
    let lower = body.to_ascii_lowercase();
    let hay = lower.as_bytes();
    let mut edits: Vec<(usize, usize)> = Vec::new();
    let mut at = 0usize;
    while let Some(rel) = find(hay, BEARER, at) {
        let value_at = rel + BEARER.len();
        let end = value_at
            + hay[value_at..]
                .iter()
                .take_while(|b| {
                    !matches!(
                        **b,
                        b' ' | b'\n' | b'\r' | b'\t' | b'"' | b'\'' | b',' | b';'
                    )
                })
                .count();
        if end > value_at && &body.as_bytes()[value_at..end] != MARKER {
            edits.push((value_at, end));
        }
        at = end.max(rel + 1);
    }
    let count = edits.len();
    (apply_ranges(body, edits), count)
}

fn redact_assignments(body: &str) -> (String, usize) {
    let hay = body.as_bytes();
    let mut edits: Vec<(usize, usize)> = Vec::new();
    let mut pos = 0usize;
    while pos < hay.len() {
        if !hay[pos].is_ascii_alphabetic() || (pos > 0 && hay[pos - 1].is_ascii_alphanumeric()) {
            pos += 1;
            continue;
        }
        let Some(key_len) = match_key(hay, pos) else {
            pos += 1;
            continue;
        };
        let after_key = pos + key_len;
        // Separator: horizontal whitespace only (never `\n` or `\r`), an
        // optional closing quote of the key, horizontal whitespace again,
        // then `=` or `:` on the same line.
        let mut cursor = skip_hspace(hay, after_key);
        if cursor < hay.len() && matches!(hay[cursor], b'"' | b'\'') {
            cursor = skip_hspace(hay, cursor + 1);
        }
        if cursor >= hay.len() || !matches!(hay[cursor], b'=' | b':') {
            pos = after_key;
            continue;
        }

        let line_end = line_end(hay, cursor + 1);
        let mut value_at = skip_hspace(hay, cursor + 1);

        // An authorization scheme word (`Bearer`, `Basic`) describes how the
        // credential is carried: keep the scheme word and redact the value
        // after it (issue #5633 — `Authorization: Bearer <value>`).
        for scheme in [b"bearer".as_slice(), b"basic".as_slice()] {
            if value_at < line_end
                && line_end - value_at > scheme.len()
                && hay[value_at..value_at + scheme.len()].eq_ignore_ascii_case(scheme)
                && matches!(hay[value_at + scheme.len()], b' ' | b'\t')
            {
                let after_scheme = skip_hspace(hay, value_at + scheme.len());
                if after_scheme < line_end {
                    value_at = after_scheme;
                }
            }
        }

        // Already-redacted value: leave it byte for byte.
        if hay[value_at..].starts_with(MARKER) {
            pos = value_at + MARKER.len();
            continue;
        }

        // Block scalar: `|` or `>` header followed only by chomp/indent
        // indicators, spaces, or a `#` comment before the line end.
        if value_at < line_end
            && matches!(hay[value_at], b'|' | b'>')
            && is_block_header(hay, value_at, line_end)
        {
            let block_end = block_body_end(hay, line_end, line_indent(hay, pos));
            edits.push((value_at, block_end));
            pos = block_end.max(value_at + 1);
            continue;
        }

        // Quoted value: one value belonging to this label, terminated by
        // its unescaped closing quote on this line or by the line end.
        if value_at < line_end && matches!(hay[value_at], b'"' | b'\'') {
            let quote = hay[value_at];
            let mut j = value_at + 1;
            let mut close = None;
            while j < line_end {
                if hay[j] == b'\\' && j + 1 < line_end {
                    j += 2;
                    continue;
                }
                if hay[j] == quote {
                    close = Some(j + 1);
                    break;
                }
                j += 1;
            }
            let end = close.unwrap_or(line_end);
            edits.push((value_at, end));
            pos = end;
            continue;
        }

        // Unquoted value (possibly empty): stops at the line end or at an
        // unquoted delimiter. An empty value inserts only the marker.
        let end = value_at
            + hay[value_at..line_end]
                .iter()
                .take_while(|b| !is_value_delimiter(**b))
                .count();
        edits.push((value_at, end));
        pos = end.max(value_at + 1);
    }
    let count = edits.len();
    (apply_ranges(body, edits), count)
}

/// Longest sensitive key matching `hay[pos..]` case-insensitively.
fn match_key(hay: &[u8], pos: usize) -> Option<usize> {
    SENSITIVE_KEYS
        .iter()
        .map(|key| key.as_bytes())
        .filter(|k| hay[pos..].len() >= k.len() && hay[pos..pos + k.len()].eq_ignore_ascii_case(k))
        .map(<[u8]>::len)
        .max()
}

/// Skip `' '` and `'\t'` only — never a newline.
fn skip_hspace(hay: &[u8], from: usize) -> usize {
    let mut i = from;
    while i < hay.len() && matches!(hay[i], b' ' | b'\t') {
        i += 1;
    }
    i
}

/// Index of the first `\r` or `\n` at or after `from`, or `hay.len()`.
fn line_end(hay: &[u8], from: usize) -> usize {
    hay[from..]
        .iter()
        .position(|b| matches!(b, b'\r' | b'\n'))
        .map(|rel| from + rel)
        .unwrap_or(hay.len())
}

fn is_value_delimiter(b: u8) -> bool {
    matches!(b, b'"' | b',' | b'&' | b'}' | b']' | b' ' | b'\t')
}

/// Whether `[value_at, line_end)` is a YAML-style block header: `|` or `>`
/// plus optional chomp/indent indicators, then spaces or a `#` comment.
fn is_block_header(hay: &[u8], value_at: usize, line_end: usize) -> bool {
    let mut i = value_at + 1;
    while i < line_end && (hay[i].is_ascii_digit() || matches!(hay[i], b'+' | b'-')) {
        i += 1;
    }
    i = skip_hspace(hay, i);
    i == line_end || hay[i] == b'#'
}

/// Number of leading spaces on the line containing `pos`.
fn line_indent(hay: &[u8], pos: usize) -> usize {
    let start = hay[..pos]
        .iter()
        .rposition(|b| *b == b'\n')
        .map(|i| i + 1)
        .unwrap_or(0);
    count_indent(hay, start, line_end(hay, start))
}

fn count_indent(hay: &[u8], start: usize, end: usize) -> usize {
    hay[start..end].iter().take_while(|b| **b == b' ').count()
}

/// End offset (exclusive, before its newline) of the last non-blank body
/// line belonging to a block scalar whose header ended at `header_end`.
/// Lines belong to the block when they are blank or indented strictly more
/// than `base_indent`. Returns `header_end` when there is no body line, so
/// only the indicator itself is replaced and following prose stays put.
fn block_body_end(hay: &[u8], header_end: usize, base_indent: usize) -> usize {
    let mut end = header_end;
    let mut scan = next_line(hay, header_end);
    while scan < hay.len() {
        let le = line_end(hay, scan);
        let indent = count_indent(hay, scan, le);
        let blank = indent == le - scan;
        if !blank && indent <= base_indent {
            break;
        }
        if !blank {
            end = le;
        }
        scan = next_line(hay, le);
    }
    end
}

fn next_line(hay: &[u8], line_end_idx: usize) -> usize {
    if line_end_idx >= hay.len() {
        return hay.len();
    }
    if hay[line_end_idx] == b'\r' && line_end_idx + 1 < hay.len() && hay[line_end_idx + 1] == b'\n'
    {
        line_end_idx + 2
    } else {
        line_end_idx + 1
    }
}

/// Replace `(start, end)` ranges with `REDACTED`. Unlike a replace-only
/// pass, `start == end` is a valid empty-range insertion (an empty value).
fn apply_ranges(body: &str, mut edits: Vec<(usize, usize)>) -> String {
    if edits.is_empty() {
        return body.to_string();
    }
    edits.sort_unstable();
    let mut out = String::with_capacity(body.len() + edits.len() * REDACTED.len());
    let mut copied = 0usize;
    for (start, end) in edits {
        if start < copied
            || end < start
            || end > body.len()
            || !body.is_char_boundary(start)
            || !body.is_char_boundary(end)
        {
            continue;
        }
        out.push_str(&body[copied..start]);
        out.push_str(REDACTED);
        copied = end;
    }
    out.push_str(&body[copied..]);
    out
}

/// First index of `needle` in `hay` at or after `at`.
fn find(hay: &[u8], needle: &[u8], at: usize) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (at..=hay.len() - needle.len()).find(|i| &hay[*i..*i + needle.len()] == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_label_never_crosses_the_line_break() {
        assert_eq!(
            redact_secrets("token=\npassword: hunter2-live"),
            "token=[REDACTED]\npassword: [REDACTED]"
        );
        assert_eq!(
            redact_secrets("token:  \r\nordinary prose stays"),
            "token:  [REDACTED]\r\nordinary prose stays"
        );
        assert_eq!(redact_secrets("secret="), "secret=[REDACTED]");
    }

    #[test]
    fn quoted_values_redact_whole_even_with_separators() {
        assert_eq!(
            redact_secrets(r#"token = "name=admin,secret=xyz" and password: 'p=q:r' keep=1"#),
            "token = [REDACTED] and password: [REDACTED] keep=1"
        );
        assert_eq!(
            redact_secrets(r#""token": "a=b\"c""#),
            r#""token": [REDACTED]"#
        );
        assert_eq!(redact_secrets("token=\"unclosed rest"), "token=[REDACTED]");
    }

    #[test]
    fn block_scalars_redact_indented_body_and_keep_following_lines() {
        assert_eq!(
            redact_secrets("password: |\n  line one\n  line two\nkeep: plain\n"),
            "password: [REDACTED]\nkeep: plain\n"
        );
        assert_eq!(
            redact_secrets("  token: >-\n    folded secret\n    more secret\n  keep: yes"),
            "  token: [REDACTED]\n  keep: yes"
        );
        assert_eq!(
            redact_secrets("token: |\nnot indented prose"),
            "token: [REDACTED]\nnot indented prose"
        );
    }

    #[test]
    fn idempotent_on_a_mixed_fixture() {
        let input = "token=\npassword: \"a=b\"\napi_key: |\n  body secret\nkeep: [REDACTED]\nsecret: [REDACTED]\nBearer xyz. plain prose";
        let once = redact_secrets(input);
        assert_eq!(redact_secrets(&once), once);
    }
}
