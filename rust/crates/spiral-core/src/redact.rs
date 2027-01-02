//! spiral_core::redact - the secret-redaction layer (issue #304).
//!
//! One pure pass over any string replaces every credential-shaped token
//! with the deterministic [`REDACTED`] placeholder, so a secret that
//! reaches a log line, an error message or any other user-facing
//! surface renders as unmistakable redacted content - never the secret
//! itself. The shapes live in [`redact_patterns`] (one registry, never
//! a redaction call site) and the engine applies each as a whole-token,
//! word-boundary-anchored match:
//!
//! * a match may start only after a non-word character (or at the
//!   text's start) - `mysk-…` and `a_ghp_…` never match;
//! * a match always consumes the candidate's maximal body run, never a
//!   cut mid-token, and a body longer than the shape allows is spared
//!   whole;
//! * a provider body must carry its shape's character classes (and
//!   often a digit), which is what spares ordinary prose; the generic
//!   high-entropy shape needs all three classes in one run of ≥40
//!   chars, which is what spares lowercase commit hashes and ids.
//!
//! Matching walks ASCII bytes: every replaced range is an ASCII-only
//! run, so non-ASCII input (em-dashes, accented prose) is preserved
//! byte-for-byte and can never corrupt a pattern - the definitions are
//! token trees in a dedicated source file, not string literals (issue
//! #304's encoding-corruption pitfall).
//!
//! Pure: takes data and returns data (ADR-0001 D2). Idempotent: the
//! placeholder matches nothing, so redacting an already-redacted string
//! is the identity and layering the pass over the store, the ingest and
//! the API is safe.

use crate::redact_patterns::PATTERNS;
use crate::span::Span;
use serde_json::{Map, Value};

/// The placeholder every matched secret becomes (issue #304, the same
/// spelling the sandbox's error-body pass uses): deterministic, a
/// fixed-length marker, distinct from absent content.
pub const REDACTED: &str = "[REDACTED]";

/// The character set a pattern's token body may span. All are ASCII; a
/// body run therefore never splits a multi-byte rune.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CharSet {
    /// `A-Za-z0-9`.
    Alnum,
    /// Alphanumeric plus `_` and `-` (the slug shape most prefixed keys
    /// and the generic run use).
    Slug,
    /// Alphanumeric plus `. - _ =` (dotted token bodies: bearer scheme
    /// values, `SG.…`, `ya29.…`, JWT segments).
    Dotted,
}

/// One pattern's matching shape (each registry entry's comment spells
/// the regex equivalent; the engine is the executable definition).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A fixed prefix (one of `prefixes`, matched literally), then the
    /// whole maximal body run: `min_body..=max_body` chars of
    /// `charset`, at least `min_classes` distinct classes among
    /// lowercase / uppercase / digit, plus one ASCII digit when
    /// `require_digit` says so.
    Prefixed {
        prefixes: &'static [&'static str],
        charset: CharSet,
        min_body: usize,
        max_body: usize,
        min_classes: u8,
        require_digit: bool,
    },
    /// The `Bearer <token>` scheme, case-insensitive, boundary-anchored
    /// on the scheme word: the body is a ≥20-char dotted run with a
    /// digit and at least two classes.
    BearerScheme,
    /// A JSON Web Token: `eyJ`, a ≥15-char header segment, at least
    /// three dot-joined base64url segments in one run.
    Jwt,
    /// The generic high-entropy shape: one maximal [`CharSet::Slug`]
    /// run of ≥ `min_len` chars carrying all three character classes.
    Entropic { min_len: usize },
}

/// One registry entry: the shape, a representative (fake) sample the
/// tests prove is matched, and an ordinary-prose negative the tests
/// prove is spared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pattern {
    /// The provider / shape name (never carried into the placeholder,
    /// which stays a fixed-length marker).
    pub name: &'static str,
    /// The matching shape.
    pub kind: Kind,
    /// A fake-but-shaped sample secret.
    pub sample: &'static str,
    /// Ordinary prose that must not match this shape.
    pub negative: &'static str,
}

/// The registry, in its fixed (deterministic) order.
pub fn patterns() -> &'static [Pattern] {
    PATTERNS
}

/// The placeholder-free prefix of a PEM BEGIN marker (`-----BEGIN <label>-----`).
const PEM_BEGIN: &str = "-----BEGIN ";
/// The prefix of a PEM END marker (`-----END <label>-----`).
const PEM_END: &str = "-----END ";
/// The five hyphens framing every PEM marker and label.
const PEM_DASHES: &str = "-----";

/// The shared PEM label character set (issue #2422): uppercase ASCII
/// letters, digits, dots and the single spaces separating words. Both the
/// complete-block matcher and the truncated-tail matcher validate labels
/// through [`is_pem_label`], so the two paths cannot drift apart.
pub const PEM_LABEL_CLASS: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789. ";

/// The regex spelling of the shared label rule (documentation and parity
/// assertions): uppercase words of letters, digits and dots, single-space
/// separated. Executable matching is [`is_pem_label`], kept dependency-free.
pub const PEM_LABEL_PATTERN: &str = r"[A-Z0-9.]+( [A-Z0-9.]+)*";

/// Whether `label` is a conservative PEM label under [`PEM_LABEL_CLASS`]:
/// non-empty uppercase/digit/dot words separated by single spaces, each
/// carrying at least one letter or digit (so `...` or lowercase prose
/// never matches).
fn is_pem_label(label: &str) -> bool {
    if label.is_empty() || label.contains("  ") {
        return false;
    }
    label.split(' ').all(|word| {
        !word.is_empty()
            && word.bytes().any(|b| b.is_ascii_alphanumeric())
            && word.chars().all(|c| PEM_LABEL_CLASS.contains(c))
    })
}

/// Redact PEM blocks end to end (issue #2422), returning the redacted text
/// and the number of blocks redacted. A complete block from
/// `-----BEGIN <label>-----` through the matching `-----END <label>-----`
/// becomes one [`REDACTED`] placeholder (markers included). A truncated
/// block — a valid BEGIN marker with no matching END marker before the end
/// of the chunk — redacts from `-----BEGIN` to the end of the chunk, since
/// tail ingestion of a partial block leaks the body just like a whole one.
/// Text before `-----BEGIN` (timestamps, log levels) and after a complete
/// block's END marker (adjacent log lines) is preserved byte-for-byte.
pub fn redact_pem(input: &str) -> (String, usize) {
    if !input.contains(PEM_BEGIN) {
        return (input.to_string(), 0);
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut count = 0usize;
    while let Some(rel) = input[cursor..].find(PEM_BEGIN) {
        let begin = cursor + rel;
        let label_start = begin + PEM_BEGIN.len();
        let rest = &input[label_start..];
        let Some(dash_rel) = rest.find(PEM_DASHES) else {
            break;
        };
        let label = &rest[..dash_rel];
        if !is_pem_label(label) {
            // Not a PEM marker: emit what precedes the label verbatim and
            // keep scanning after this candidate's `-----BEGIN ` prefix.
            out.push_str(&input[cursor..label_start]);
            cursor = label_start;
            continue;
        }
        let body_start = label_start + dash_rel + PEM_DASHES.len();
        // Shared label rule for the matching END marker (Rust strings, no
        // regex backreferences needed); a mismatched END never ends a block.
        let mut search = body_start;
        let mut matched_end = None;
        while let Some(end_rel) = input[search..].find(PEM_END) {
            let end_begin = search + end_rel;
            let end_label_start = end_begin + PEM_END.len();
            let end_rest = &input[end_label_start..];
            let Some(end_dash_rel) = end_rest.find(PEM_DASHES) else {
                break;
            };
            if &end_rest[..end_dash_rel] == label {
                matched_end = Some(end_label_start + end_dash_rel + PEM_DASHES.len());
                break;
            }
            search = end_label_start;
        }
        out.push_str(&input[cursor..begin]);
        out.push_str(REDACTED);
        count += 1;
        match matched_end {
            Some(end_close) => cursor = end_close,
            None => {
                cursor = input.len();
                break;
            }
        }
    }
    out.push_str(&input[cursor..]);
    (out, count)
}

/// Redact one string: every whole-token match of every registered shape
/// becomes [`REDACTED`]; everything else (all non-ASCII content included)
/// is preserved byte-for-byte. Idempotent.
///
/// Token shapes never cross a quote or backslash, so `redact` is safe on
/// already-serialised JSON at the HTTP send boundary. PEM blocks span
/// escaped lines and are scrubbed on structured values and spans
/// ([`redact_json`], [`redact_span`]) and directly on raw log text via
/// [`redact_pem`].
pub fn redact(input: &str) -> String {
    let mut current: Option<String> = None;
    for pattern in patterns() {
        let text = current.as_deref().unwrap_or(input);
        if let Some(next) = redact_one(text, pattern) {
            current = Some(next);
        }
    }
    current.unwrap_or_else(|| input.to_string())
}

// ------------------------------------------------- diagnostic redaction

/// Per-category match counts for one diagnostic redaction pass (issue
/// #5633). Carries counts only - never any secret text - so a caller can
/// report how many credentials were scrubbed without logging one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RedactionCounts {
    /// Multi-line PEM private-key (and other PEM) blocks removed.
    pub pem_blocks: usize,
    /// Provider API keys with recognizable prefixes (plus high-entropy runs).
    pub provider_keys: usize,
    /// Three-segment JSON Web Tokens removed.
    pub tokens: usize,
    /// Bearer values (after `Bearer` or an authorization label) removed.
    pub bearer_values: usize,
    /// Credential-labelled assignments (`key=value`, `key: value`, …) removed.
    pub assignments: usize,
}

impl RedactionCounts {
    /// Total secrets scrubbed across every category.
    pub fn total(&self) -> usize {
        self.pem_blocks + self.provider_keys + self.tokens + self.bearer_values + self.assignments
    }
}

/// The single shared routine for diagnostic text before it is embedded in
/// an agent prompt, stored on a span, or rendered on a dashboard (issue
/// #5633). Layers, broadest matchers first:
///
/// 1. PEM blocks (`redact_pem`, header, body and footer, truncated tails too);
/// 2. the registered provider/JWT/bearer/entropy token shapes ([`patterns`]);
/// 3. wider three-segment JWT and hyphenated vendor key shapes the strict
///    registry bounds pass over;
/// 4. the pre-existing label and bare-`bearer` pass
///    ([`crate::redaction::redact_secrets`]), preserved whole.
///
/// Pure and total: never panics on malformed, truncated or multi-line
/// input, never splits a UTF-8 character, and is idempotent.
pub fn redact_diagnostic(input: &str) -> String {
    redact_diagnostic_counted(input).0
}

/// [`redact_diagnostic`] plus the per-category [`RedactionCounts`] of what
/// was matched, without logging or returning any secret value.
pub fn redact_diagnostic_with_counts(input: &str) -> (String, RedactionCounts) {
    redact_diagnostic_counted(input)
}

fn redact_diagnostic_counted(input: &str) -> (String, RedactionCounts) {
    let (mut current, pem_blocks) = redact_pem(input);
    let mut counts = RedactionCounts {
        pem_blocks,
        ..RedactionCounts::default()
    };

    // Broad provider / token / bearer / entropy shapes, registry order.
    for pattern in patterns() {
        let ranges = matches_of(&current, pattern);
        if ranges.is_empty() {
            continue;
        }
        let n = ranges.len();
        match pattern.kind {
            Kind::Prefixed { .. } | Kind::Entropic { .. } => counts.provider_keys += n,
            Kind::Jwt => counts.tokens += n,
            Kind::BearerScheme => counts.bearer_values += n,
        }
        current = replace_ranges(&current, &ranges);
    }

    // Three-segment tokens the strict `eyJ` + header-length rule missed.
    let jwt_ranges = extra_jwt_ranges(&current);
    if !jwt_ranges.is_empty() {
        counts.tokens += jwt_ranges.len();
        current = replace_ranges(&current, &jwt_ranges);
    }

    // Hyphenated / non-canonical vendor key bodies the strict registry
    // length or class floors refused.
    let vendor_ranges = extra_vendor_ranges(&current);
    if !vendor_ranges.is_empty() {
        counts.provider_keys += vendor_ranges.len();
        current = replace_ranges(&current, &vendor_ranges);
    }

    // Pre-existing label-assignment and bare-`bearer` rules, kept whole.
    let (clean, bare_bearers, assignments) = crate::redaction::redact_secrets_parts(&current);
    counts.bearer_values += bare_bearers;
    counts.assignments += assignments;
    (clean, counts)
}

/// Replace non-overlapping `(start, end)` byte ranges (ascending order)
/// with [`REDACTED`], skipping any range that is not UTF-8-aligned.
fn replace_ranges(text: &str, ranges: &[(usize, usize)]) -> String {
    let mut out = String::from(text);
    for &(start, end) in ranges.iter().rev() {
        if start < end
            && end <= text.len()
            && text.is_char_boundary(start)
            && text.is_char_boundary(end)
        {
            out.replace_range(start..end, REDACTED);
        }
    }
    out
}

fn is_jwt_run_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
}

/// Three dot-joined base64url segments beyond the registry JWT shape:
/// `ey` headers down to 6 chars, or longer headers (≥16 chars) carrying
/// mixed character classes even without the `ey` lead-in. Segment floors
/// (payload ≥2, signature ≥4) and a left word boundary keep ordinary
/// dotted hostnames and prose untouched.
fn extra_jwt_ranges(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut at = 0usize;
    while at < bytes.len() {
        if !is_jwt_run_byte(bytes[at]) || bytes[at] == b'.' || !word_boundary_left(bytes, at) {
            at += 1;
            continue;
        }
        let run_end = bounded_run_end(bytes, at, is_jwt_run_byte, 8192);
        let mut bounds = Vec::new();
        let mut seg_start = at;
        for (offset, &byte) in bytes[at..run_end].iter().enumerate() {
            if byte == b'.' {
                let pos = at + offset;
                bounds.push((seg_start, pos));
                seg_start = pos + 1;
            }
        }
        bounds.push((seg_start, run_end));
        if bounds.len() < 3 {
            at = bounds.first().map_or(run_end, |b| b.1.saturating_add(1));
            continue;
        }
        let s0_len = bounds[0].1 - bounds[0].0;
        let s1_len = bounds[1].1 - bounds[1].0;
        let s2_len = bounds[2].1 - bounds[2].0;
        let s0 = &bytes[bounds[0].0..bounds[0].1];
        let end = bounds[2].1;
        let header_ok = (s0.starts_with(b"ey") && s0_len >= 6)
            || (s0_len >= 16 && class_count(&bytes[at..end]) >= 2);
        if header_ok && s1_len >= 2 && s2_len >= 4 {
            ranges.push((at, end));
            at = end.max(at + 1);
        } else {
            at = bounds[0].1.saturating_add(1);
        }
    }
    ranges
}

/// Vendor prefixes whose non-canonical or hyphenated bodies get a second
/// chance beyond the strict registry floors.
const EXTRA_VENDOR_PREFIXES: &[&str] = &[
    "sk-proj-",
    "sk-ant-",
    "sk-or-v1-",
    "github_pat_",
    "sk_live_",
    "sk_test_",
    "rk_live_",
    "rk_test_",
    "dckr_pat_",
    "dckr_oat_",
    "glpat-",
    "glrt-",
    "gloas-",
    "xapp-",
    "sk-",
    "sk_",
];

fn extra_vendor_ranges(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut at = 0usize;
    while at < bytes.len() {
        if !word_boundary_left(bytes, at) {
            at += 1;
            continue;
        }
        let best = EXTRA_VENDOR_PREFIXES
            .iter()
            .filter(|prefix| prefix_at(bytes, at, prefix))
            .max_by_key(|prefix| prefix.len());
        let Some(prefix) = best else {
            at += 1;
            continue;
        };
        let body_start = at + prefix.len();
        let mut body_end = bounded_body_run_end(bytes, body_start, CharSet::Slug, 401);
        while body_end > body_start && matches!(bytes[body_end - 1], b'-' | b'_') {
            body_end -= 1;
        }
        let body_len = body_end.saturating_sub(body_start);
        if (8..=400).contains(&body_len) {
            let body = &bytes[body_start..body_end];
            let has_digit = body.iter().any(u8::is_ascii_digit);
            if (class_count(body) >= 2 || has_digit) && (has_digit || body_len >= 16) {
                ranges.push((at, body_end));
                at = body_end.max(at + 1);
                continue;
            }
        }
        at = (at + prefix.len()).max(at + 1);
    }
    ranges
}

fn bounded_run_end(bytes: &[u8], start: usize, pred: fn(u8) -> bool, cap: usize) -> usize {
    let mut end = start;
    while end < bytes.len() && end - start < cap && pred(bytes[end]) {
        end += 1;
    }
    end
}

/// Every secret-shaped token of `text` as `(pattern name, token)`, for a
/// scanner that must name what it found without repeating it.
#[must_use]
pub fn secret_tokens(text: &str) -> Vec<(&'static str, &str)> {
    let mut found: Vec<(usize, usize, &'static str)> = Vec::new();
    for pattern in patterns() {
        for (start, end) in matches_of(text, pattern) {
            // The registry is ordered: the first shape to claim a token names it.
            if !found.iter().any(|(s, e, _)| start < *e && *s < end) {
                found.push((start, end, pattern.name));
            }
        }
    }
    found.sort_unstable();
    found
        .into_iter()
        .map(|(start, end, name)| (name, &text[start..end]))
        .collect()
}

/// Apply one registered shape to one string; `None` when the input
/// carries no such token (the identity, no allocation).
fn redact_one(text: &str, pattern: &Pattern) -> Option<String> {
    let ranges = matches_of(text, pattern);
    if ranges.is_empty() {
        return None;
    }
    // One shape's matches are non-overlapping, ASCII-aligned and walked
    // in order, so replacing back-to-front keeps every earlier range
    // index valid; both bounds stay character boundaries. The
    // placeholder itself carries no body any shape can match, so no
    // pass feeds on its own output.
    let mut out = String::from(text);
    for (start, end) in ranges.into_iter().rev() {
        out.replace_range(start..end, REDACTED);
    }
    Some(out)
}

/// Every whole-token match range of `pattern` in `text`, in text order,
/// non-overlapping: a claimed match resumes the scan at its end, so a
/// shape never matches inside one of its own matches.
fn matches_of(text: &str, pattern: &Pattern) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut at = 0usize;
    while at < bytes.len() {
        let claimed = match &pattern.kind {
            Kind::Prefixed { .. } => prefixed_at(bytes, at, &pattern.kind, &mut ranges),
            Kind::BearerScheme => bearer_at(bytes, at, &mut ranges),
            Kind::Jwt => jwt_at(bytes, at, &mut ranges),
            Kind::Entropic { min_len } => entropic_at(bytes, at, *min_len, &mut ranges),
        };
        match claimed {
            Some(end) => at = end,
            // No match here: step one byte - except under the generic
            // run shape, whose sub-runs can never qualify where the
            // run's start did not (a sub-run is shorter, and its
            // classes are a subset of the run's), so the run is
            // skipped whole.
            None if matches!(pattern.kind, Kind::Entropic { .. }) => {
                at = body_run_end(bytes, at, CharSet::Slug).max(at + 1);
            }
            None => at += 1,
        }
    }
    ranges
}

/// Try one prefixed match at `at`: the left word boundary, then the
/// family's longest literal prefix, then the whole maximal body run
/// with its shape checks. Pushes the match and returns its end.
fn prefixed_at(
    bytes: &[u8],
    at: usize,
    kind: &Kind,
    ranges: &mut Vec<(usize, usize)>,
) -> Option<usize> {
    let Kind::Prefixed {
        prefixes,
        charset,
        min_body,
        max_body,
        min_classes,
        require_digit,
    } = *kind
    else {
        return None;
    };
    if !word_boundary_left(bytes, at) {
        return None;
    }
    let best = prefixes
        .iter()
        .filter(|prefix| prefix_at(bytes, at, prefix))
        .max_by_key(|prefix| prefix.len())?;
    let body_start = at + best.len();
    // Over-long bodies can never qualify, so the walk is capped one
    // past the shape's maximum - the scan is bounded by the shape, not
    // by the payload, and a body longer than `max_body` is spared
    // whole (never cut mid-token).
    let body_end = bounded_body_run_end(bytes, body_start, charset, max_body + 1);
    let body_len = body_end - body_start;
    if body_len < min_body || body_len > max_body {
        return None;
    }
    let body = &bytes[body_start..body_end];
    if class_count(body) < min_classes {
        return None;
    }
    if require_digit && !body.iter().any(u8::is_ascii_digit) {
        return None;
    }
    ranges.push((at, body_end));
    Some(body_end)
}

/// Try one `Bearer <token>` match at `at`: the case-insensitive
/// boundary-anchored scheme word, then (an optional `:`), then one or
/// more spaces, then the whole dotted body run (≥20 chars, ≥2 classes,
/// a digit). `Bearerly prose` is not the scheme.
fn bearer_at(bytes: &[u8], at: usize, ranges: &mut Vec<(usize, usize)>) -> Option<usize> {
    if !word_boundary_left(bytes, at) {
        return None;
    }
    let scheme = b"bearer";
    for (offset, expected) in scheme.iter().enumerate() {
        match bytes.get(at + offset) {
            Some(byte) if byte.to_ascii_lowercase() == *expected => {}
            _ => return None,
        }
    }
    let mut cursor = at + scheme.len();
    if bytes
        .get(cursor)
        .copied()
        .unwrap_or(b' ')
        .is_ascii_alphanumeric()
    {
        return None;
    }
    if bytes.get(cursor) == Some(&b':') {
        cursor += 1;
    }
    let mut spaces = 0usize;
    while bytes.get(cursor) == Some(&b' ') || bytes.get(cursor) == Some(&b'\t') {
        cursor += 1;
        spaces += 1;
    }
    if spaces == 0 {
        return None;
    }
    let body_end = bounded_body_run_end(bytes, cursor, CharSet::Dotted, 600);
    let body_len = body_end - cursor;
    if body_len < 20 {
        return None;
    }
    let body = &bytes[cursor..body_end];
    if class_count(body) < 2 || !body.iter().any(u8::is_ascii_digit) {
        return None;
    }
    ranges.push((at, body_end));
    Some(body_end)
}

/// Try one JWT match at `at`: `eyJ`, then one dotted run whose header
/// segment is ≥15 chars and whose dot count admits three base64url
/// segments. A bare `eyJ…` fragment without the dot structure is prose
/// and passes.
fn jwt_at(bytes: &[u8], at: usize, ranges: &mut Vec<(usize, usize)>) -> Option<usize> {
    if !word_boundary_left(bytes, at) {
        return None;
    }
    if !prefix_at(bytes, at, "eyJ") {
        return None;
    }
    let body_end = bounded_body_run_end(bytes, at, CharSet::Dotted, 4096);
    let body = &bytes[at..body_end];
    let head_len = body
        .split(|byte| *byte == b'.')
        .next()
        .map_or(0, <[u8]>::len);
    if head_len < 15 {
        return None;
    }
    if body.split(|byte| *byte == b'.').count() < 3 {
        return None;
    }
    ranges.push((at, body_end));
    Some(body_end)
}

/// Try one generic high-entropy match at `at`: the maximal slug run
/// from `at` (never empty there), ≥ `min_len` chars, all three
/// character classes. The three-class rule is what spares the
/// ordinary near-misses - hex commit hashes and ids carry two.
fn entropic_at(
    bytes: &[u8],
    at: usize,
    min_len: usize,
    ranges: &mut Vec<(usize, usize)>,
) -> Option<usize> {
    if !is_slug_byte(*bytes.get(at)?) {
        return None;
    }
    let end = body_run_end(bytes, at, CharSet::Slug);
    let body = &bytes[at..end];
    if body.len() < min_len {
        return None;
    }
    if class_count(body) < 3 {
        return None;
    }
    ranges.push((at, end));
    Some(end)
}

/// The maximal body-run end from `start` (an ASCII whole-token rule:
/// multi-byte continuation bytes are in no set, so a run never splits
/// a rune).
fn body_run_end(bytes: &[u8], start: usize, charset: CharSet) -> usize {
    let mut end = start;
    while end < bytes.len() && in_charset(bytes[end], charset) {
        end += 1;
    }
    end
}

/// [`body_run_end`] with a cap: the walk stops once `cap` bytes have
/// been taken even when the real run is longer (the shape can never
/// claim it anyway).
fn bounded_body_run_end(bytes: &[u8], start: usize, charset: CharSet, cap: usize) -> usize {
    let mut end = start;
    while end < bytes.len() && end - start < cap && in_charset(bytes[end], charset) {
        end += 1;
    }
    end
}

fn in_charset(byte: u8, charset: CharSet) -> bool {
    match charset {
        CharSet::Alnum => byte.is_ascii_alphanumeric(),
        CharSet::Slug => is_slug_byte(byte),
        CharSet::Dotted => {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'=')
        }
    }
}

fn prefix_at(bytes: &[u8], at: usize, prefix: &str) -> bool {
    let needle = prefix.as_bytes();
    bytes.len() >= at + needle.len() && &bytes[at..at + needle.len()] == needle
}

/// The regex `\b` on a candidate's left edge: the previous byte is
/// missing (the text's start) or a non-word character. Multi-byte
/// characters - an em-dash, accented prose - are non-word bytes, so
/// the boundary holds around them (issue #304's encoding pitfall).
fn word_boundary_left(bytes: &[u8], at: usize) -> bool {
    at == 0 || !is_word(bytes[at - 1])
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn is_slug_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

/// How many of the three classes (lowercase, uppercase, digit) `body`
/// carries - the false-positive shield: plain prose and hex ids carry
/// one or two classes, real random secrets carry all three (or their
/// prefix carries the specificity).
fn class_count(body: &[u8]) -> u8 {
    let mut count = 0u8;
    if body.iter().any(u8::is_ascii_lowercase) {
        count += 1;
    }
    if body.iter().any(u8::is_ascii_uppercase) {
        count += 1;
    }
    if body.iter().any(u8::is_ascii_digit) {
        count += 1;
    }
    count
}

/// Redact one JSON value's string leaves, recursively: objects and
/// arrays descend, every other scalar and every key (identifiers the
/// consumers address) passes through.
pub fn redact_json(value: &Value) -> Value {
    redact_json_counted(value).0
}

/// `redact_json` plus the count of PEM blocks redacted in string leaves.
/// Every string leaf goes through the shared [`redact_diagnostic`] routine
/// so stored spans and agent prompts scrub with one function (issue #5633).
fn redact_json_counted(value: &Value) -> (Value, usize) {
    match value {
        Value::String(text) => {
            let (clean, counts) = redact_diagnostic_counted(text);
            (Value::String(clean), counts.pem_blocks)
        }
        Value::Array(items) => {
            let mut count = 0;
            let out = items
                .iter()
                .map(|item| {
                    let (v, c) = redact_json_counted(item);
                    count += c;
                    v
                })
                .collect();
            (Value::Array(out), count)
        }
        Value::Object(map) => {
            let mut count = 0;
            let mut out = Map::new();
            for (key, item) in map {
                let (v, c) = redact_json_counted(item);
                count += c;
                out.insert(key.clone(), v);
            }
            (Value::Object(out), count)
        }
        other => (other.clone(), 0),
    }
}

/// One span with every free-form string field redacted (issue #304):
/// `kind`, the optional attribution labels and the whole `attrs` tree.
/// The schema-validated identity fields - `id`, `ts`, `item`, `run`,
/// `stage`, `source`, `factory`, the counts - pass through untouched,
/// so a redacted span re-validates and keeps the id the store's dedup
/// and the ingest's idempotence rely on.
pub fn redact_span(span: &Span) -> Span {
    let mut out = span.clone();
    redact_span_in_place(&mut out);
    out
}

/// In-place spelling of [`redact_span`] for conversion code that built
/// a span and scrubs it before the store ever sees it. Call after the
/// span's `id` is set (the id hashes the pre-redaction raw record and
/// must stay stable); running twice is a no-op.
pub fn redact_span_in_place(span: &mut Span) {
    let mut pem_count = 0usize;
    let (kind, stats) = redact_diagnostic_counted(&span.kind);
    span.kind = kind;
    pem_count += stats.pem_blocks;
    for field in [
        &mut span.source_identity,
        &mut span.source_label,
        &mut span.creator_identity,
        &mut span.origin_ticket,
        &mut span.cost_scope,
        &mut span.created_by_automation,
    ] {
        if let Some(text) = field.as_deref() {
            let (clean, stats) = redact_diagnostic_counted(text);
            *field = Some(clean);
            pem_count += stats.pem_blocks;
        }
    }
    span.attrs = redact_map_counted(&span.attrs, &mut pem_count);
    span.extensions = redact_map_counted(&span.extensions, &mut pem_count);
    if pem_count > 0 {
        // Per-span redaction count (issue #2422): persisted inside `attrs`
        // so the state fold, run scorecards, trace JSON API and dashboard
        // all see how much scrubbing happened on this span. Idempotent:
        // a second pass finds no PEM markers and leaves the count as is.
        let prior = span
            .attrs
            .get("redactions")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        span.attrs
            .insert("redactions".into(), Value::from(prior + pem_count as u64));
    }
}

fn redact_map_counted(attrs: &Map<String, Value>, pem_count: &mut usize) -> Map<String, Value> {
    let mut out = Map::new();
    for (key, value) in attrs {
        let (v, c) = redact_json_counted(value);
        out.insert(key.clone(), v);
        *pem_count += c;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::{span_id, Stage};

    /// The sample's secret-bearing tail: 8 token-body characters, the
    /// smallest slice no placeholder could ever carry.
    fn sample_body(pattern: &Pattern) -> String {
        String::from(&pattern.sample[pattern.sample.len() - 8..])
    }

    /// The registry is well-formed and self-checked: every entry's
    /// name/sample/negative stay pure ASCII (no encoding pass can
    /// corrupt a definition), the shapes carry coherent bounds, and
    /// each sample matches its own shape alone while its negative
    /// passes through byte-identical.
    #[test]
    fn registry_definitions_are_well_formed_and_self_checked() {
        for pattern in patterns() {
            assert!(!pattern.name.is_empty() && pattern.name.is_ascii());
            assert!(
                pattern.sample.is_ascii(),
                "pattern {} sample must stay pure ASCII (the encoding pitfall)",
                pattern.name
            );
            assert!(
                pattern.negative.is_ascii(),
                "pattern {} negative must be ASCII",
                pattern.name
            );
            match &pattern.kind {
                Kind::Prefixed {
                    prefixes,
                    min_body,
                    max_body,
                    min_classes,
                    ..
                } => {
                    assert!(!prefixes.is_empty(), "{} needs prefixes", pattern.name);
                    for prefix in prefixes.iter() {
                        assert!(!prefix.is_empty() && prefix.is_ascii());
                    }
                    assert!(
                        min_body <= max_body,
                        "{} body bounds are inverted",
                        pattern.name
                    );
                    assert!(
                        (1..=3).contains(min_classes),
                        "{} classes out of 1..=3",
                        pattern.name
                    );
                }
                Kind::Entropic { min_len } => {
                    assert!(*min_len >= 24, "{} run too short", pattern.name)
                }
                Kind::BearerScheme | Kind::Jwt => {}
            }
            assert_eq!(
                redact_one(pattern.sample, pattern),
                Some(String::from(REDACTED)),
                "pattern {} must match its sample whole",
                pattern.name
            );
            assert_eq!(
                redact_one(pattern.negative, pattern),
                None,
                "pattern {} must not match its negative",
                pattern.name
            );
        }
    }

    /// Folded over the registry: each shape matches its sample inside a
    /// full pass and - the false-positive test - its negative prose
    /// survives byte-identical.
    #[test]
    fn every_pattern_matches_its_sample_and_spares_its_negative() {
        for pattern in patterns() {
            let redacted = redact(pattern.sample);
            assert!(
                !redacted.contains(&sample_body(pattern)),
                "{}: the sample leaked unredacted ({redacted})",
                pattern.name
            );
            assert!(
                redacted.contains(REDACTED),
                "{}: placeholder missing",
                pattern.name
            );
            let spared = redact(pattern.negative);
            assert_eq!(
                spared, pattern.negative,
                "{}: the negative was redacted",
                pattern.name
            );
        }
    }

    /// One pass over a string carrying every covered secret kind -
    /// provider keys, the bearer scheme, JWTs and the generic shape -
    /// redacts all of them at once.
    #[test]
    fn one_pass_redacts_every_covered_secret_kind() {
        let samples: Vec<String> = patterns().iter().map(|p| String::from(p.sample)).collect();
        let redacted = redact(&samples.join(" | "));
        assert!(
            redacted.contains(REDACTED),
            "no placeholder at all: {redacted}"
        );
        for pattern in patterns() {
            assert!(
                !redacted.contains(&sample_body(pattern)),
                "{} leaked in the single pass",
                pattern.name
            );
        }
    }

    /// A string with no secrets - the registry's near-miss negatives,
    /// boundary-glued lookalikes, lowercase commit hashes, span ids and
    /// timestamps - round-trips byte-identical.
    #[test]
    fn prose_and_near_misses_round_trip_unchanged() {
        let negatives: Vec<String> = patterns()
            .iter()
            .map(|p| String::from(p.negative))
            .collect();
        let mut parts: Vec<String> = vec![negatives.join(" | ")];
        parts.push(String::from("mysk-Q1w2E3r4T5y6-glued"));
        parts.push(String::from("a_ghp_AbCd3f5G7h9Jk1Lm3No5Pq7Rs9Tv1Wx"));
        parts.push(String::from("3f5e2a9b4c8d1e7f0a3b5c6d7e8f90123a4b5c6d"));
        parts.push(String::from("a1b2c3d4e5f60789 2026-12-18T10:11:12Z"));
        let joined = parts.join(" || ");
        assert_eq!(redact(&joined), joined, "false positive on near-miss prose");
    }

    /// Em-dashes, accents and CJK around a secret never corrupt the
    /// matching - the boundary holds on non-ASCII bytes and the Unicode
    /// prose is preserved byte-for-byte.
    #[test]
    fn non_ascii_prose_keeps_its_unicode_and_redacts_its_secret() {
        // The separators are en dashes: non-ASCII, non-word bytes that keep
        // this test about Unicode prose rather than about a token-body
        // character (a hyphen is in the token body).
        let input = "café – naïve résumé; 错误: sk-Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6 – done";
        let redacted = redact(input);
        assert!(redacted.contains(REDACTED));
        assert!(!redacted.contains("Q1w2E3r4T5y6"));
        for kept in ["café", "naïve", "résumé", "错误:", "– done"] {
            assert!(
                redacted.contains(kept),
                "{kept:?} must survive in {redacted:?}"
            );
        }
        // The token glued straight to en-dashes: the run stops on the
        // non-word lead byte and the left boundary still holds.
        let redacted = redact("café–sk-Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6–après");
        assert!(
            redacted.contains(REDACTED),
            "the glued token must be redacted"
        );
        assert!(!redacted.contains("Q1w2E3r4T5y6"));
        assert!(redacted.starts_with("café–") && redacted.ends_with("–après"));
    }

    /// Redaction is idempotent: the placeholder matches nothing, so the
    /// layered calls (ingest, store, API) are the identity on already
    /// redacted text - including inside a JSON tree.
    #[test]
    fn redaction_is_idempotent() {
        let once = redact("Bearer qL3wZe7kN2mS9pT5vR8xU4cJ6gH1fYaBo");
        assert_ne!(once, "Bearer qL3wZe7kN2mS9pT5vR8xU4cJ6gH1fYaBo");
        assert_eq!(redact(&once), once);
        let value: Value = serde_json::from_str(r#"{"error": "Bearer [REDACTED] acknowledged"}"#)
            .unwrap_or(Value::Null);
        assert_eq!(redact_json(&value), value, "the placeholder passes through");
    }

    /// `redact_json` descends the tree, redacts string leaves and
    /// spares keys, numbers and booleans.
    #[test]
    fn json_redaction_descends_and_keeps_scalars() {
        let value: Value = serde_json::json!({
            "error": "401 for key sk-Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6",
            "nest": {"deep": ["plain", "ghp_AbCd3f5G7h9Jk1Lm3No5Pq7Rs9Tv1Wx"]},
            "n": 7,
            "flag": true,
        });
        let out_text = redact_json(&value).to_string();
        assert!(!out_text.contains("Q1w2E3r4T5y6"));
        assert!(!out_text.contains("AbCd3f5G7h9"));
        assert!(out_text.contains(REDACTED));
        assert!(out_text.contains(r#""n":7"#));
        assert!(out_text.contains(r#""flag":true"#));
        assert!(out_text.contains(r#""plain""#));
    }

    /// Redacting a span scrubs the free-form fields and leaves the
    /// schema and identity fields byte-identical - a redacted span
    /// still validates and dedups on the same id.
    #[test]
    fn span_redaction_scrubs_free_form_fields_only() {
        let mut attrs = Map::new();
        attrs.insert(
            String::from("error"),
            Value::String(String::from("401 - sk-Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6")),
        );
        let span = Span {
            kind: String::from("failed_run"),
            source_label: Some(String::from("ghp_AbCd3f5G7h9Jk1Lm3No5Pq7Rs9Tv1Wx")),
            attrs,
            ..Span::new(
                span_id("daemon", "raw"),
                String::from("2026-12-18T10:11:12Z"),
                None,
                Some(3),
                Stage::Build,
                "",
                "daemon",
                "abc123def456",
                Map::new(),
            )
        };
        let redacted = redact_span(&span);
        assert_eq!(redacted.kind, "failed_run", "kind is prose, not a secret");
        let label = redacted.source_label.clone().unwrap_or_default();
        assert!(label.contains(REDACTED) && !label.contains("AbCd3f5G7h9"));
        let error_text = redacted.attrs["error"].as_str().unwrap_or_default();
        assert!(error_text.contains(REDACTED) && !error_text.contains("Q1w2E3r4"));
        assert_eq!(redacted.id, span.id);
        assert_eq!(redacted.ts, span.ts);
        assert_eq!(redacted.factory, span.factory);
        assert_eq!(redacted.run, span.run);
        assert_eq!(redacted.stage, span.stage);
        assert_eq!(redacted.v, span.v);
        assert!(
            redacted.validate().is_ok(),
            "the redacted span still validates"
        );
    }

    /// The engine's structural rules: an over-long body is spared whole
    /// (never cut mid-token), and a mid-word prefix has no boundary.
    #[test]
    fn engine_maximality_and_boundary_rules_hold() {
        for pattern in patterns() {
            match pattern.name {
                "github_classic" => {
                    // A 60-char `ghp_` body is not a ≤42-char token:
                    // nothing is redacted, nothing is cut.
                    let long_body = format!("ghp_{}", "A".repeat(60));
                    assert_eq!(
                        redact_one(&long_body, pattern),
                        None,
                        "over-long body must be spared"
                    );
                }
                "openai" => {
                    // `mysk-…` is a prefix glued inside a longer word:
                    // the left boundary refuses it.
                    let glued = format!("mysk-{}", "Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6");
                    assert_eq!(
                        redact_one(&glued, pattern),
                        None,
                        "mid-word prefix has no boundary"
                    );
                }
                _ => {}
            }
        }
    }
}
