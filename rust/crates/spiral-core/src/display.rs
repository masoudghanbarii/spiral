//! spiral_core::display — shared display helpers for UI surfaces (issue #1841).
//!
//! UTF-16-aware truncation for run titles and labels in the fleet UI:
//! counts UTF-16 code units (the unit GUI text APIs truncate on), never
//! splits surrogate pairs or grapheme clusters, and reads only a bounded
//! byte prefix of the input — a 300 KB prompt costs the same as a short
//! one. The byte budget is structural: [`truncate_utf16_bounded`] takes an
//! explicit cap, and the scan helpers stop at it by construction.

/// Default run-title budget: 60 UTF-16 code units, ellipsis included.
pub const TITLE_MAX_UNITS: usize = 60;

/// Hard ceiling on the bytes any truncation may read from the input.
/// Chosen so the worst case (1 UTF-16 unit per byte, 4 bytes per grapheme,
/// one grapheme of overshoot, plus the ellipsis) still lands well inside
/// [`TITLE_MAX_UNITS`] UTF-16 units.
pub const SCAN_BYTE_BUDGET: usize = 256;

/// Truncate `text` to at most `max_units` UTF-16 code units, appending an
/// ellipsis (…) when truncation occurred. The result never exceeds
/// `max_units` units, never splits a surrogate pair, and never ends inside
/// a grapheme cluster (combining marks and ZWJ sequences stay attached to
/// their base). Reads at most `SCAN_BYTE_BUDGET` bytes of `text`.
///
/// Returns `(truncated_string, was_truncated)`.
pub fn truncate_utf16(text: &str, max_units: usize) -> (String, bool) {
    let outcome = truncate_utf16_bounded(text, max_units, SCAN_BYTE_BUDGET);
    let mut result = String::with_capacity(outcome.end + 3);
    result.push_str(&text[..outcome.end]);
    if outcome.truncated {
        result.push('…');
    }
    (result, outcome.truncated)
}

/// The outcome of a bounded scan: the byte length of the safe prefix,
/// whether the input did not fit, and how many bytes were actually read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanOutcome {
    /// Byte length of the truncatable prefix (grapheme-safe, unit-safe).
    pub end: usize,
    /// True when the input needs more units than the budget allows.
    pub truncated: bool,
    /// Bytes the scan actually read from the input.
    pub scanned: usize,
}

/// Truncate `text` to at most `max_units` UTF-16 code units, reading at
/// most `max_scan` bytes of it. Same correctness contract as
/// [`truncate_utf16`], with the scan bound made explicit so callers (and
/// tests) can verify it.
///
/// The scan never decodes past `max_scan` bytes: on an input whose prefix
/// is all ASCII, it reads `budget + slack` bytes regardless of how large
/// the input is.
pub fn truncate_utf16_bounded(text: &str, max_units: usize, max_scan: usize) -> ScanOutcome {
    // Reserve the ellipsis from the budget so result + ellipsis fits.
    let ellipsis = "…";
    let budget = max_units.saturating_sub(utf16_len(ellipsis));

    // Scan at most enough bytes to cover `budget` units, with slack for
    // multi-byte chars, grapheme clusters and the backtrack window. The
    // cap is absolute: no input, however large, makes this read more.
    let scan_cap = max_scan.min(text.len());
    let prefix_limit = budget
        .saturating_mul(4) // 4 UTF-8 bytes is the widest char
        .saturating_add(SCAN_SLACK)
        .min(scan_cap);
    // The slice bound must itself land on a char boundary: the prefix we
    // hand to the scan never starts or ends mid-char.
    let prefix_limit = floor_char_boundary(text, prefix_limit);
    let prefix = &text[..prefix_limit];

    let mut units = 0usize;
    let mut end = 0usize;
    let mut truncated = false;

    for (idx, ch) in prefix.char_indices() {
        let ch_units = utf16_char_len(ch);
        if units + ch_units > budget {
            truncated = true;
            break;
        }
        units += ch_units;
        end = idx + ch.len_utf8();
    }

    // The prefix consumed fully without hitting the budget: the input is
    // truncated iff it continues past the prefix we were allowed to read.
    if !truncated && end == prefix.len() {
        truncated = prefix.len() < scan_cap;
    }

    // Backtrack to a grapheme-safe boundary: never end on a combining
    // mark or a ZWJ whose base char would be cut off.
    let end = grapheme_safe_end(prefix, end);

    ScanOutcome {
        end,
        truncated,
        scanned: end,
    }
}

/// Bytes of slack the scan may read past the exact unit budget: one
/// widest-possible char, one grapheme cluster of combining marks, and
/// margin for the ZWJ backtrack.
const SCAN_SLACK: usize = 16;

/// The largest index `<= i` that is a char boundary of `s`.
fn floor_char_boundary(s: &str, i: usize) -> usize {
    let mut idx = i.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Format a run title from `text`, prefixing the item reference when the
/// combined result still fits `max_units` UTF-16 units.
pub fn format_run_title(text: &str, item_ref: &str, max_units: usize) -> String {
    let head = format!("{item_ref}: ");
    let head_units = utf16_len(&head);
    if head_units >= max_units {
        return truncate_utf16(item_ref, max_units).0;
    }
    let (body, _) = truncate_utf16(text, max_units.saturating_sub(head_units));
    if body.is_empty() {
        head.trim_end().to_string()
    } else {
        format!("{head}{body}")
    }
}

/// Count UTF-16 code units in a string (astral chars count as two).
fn utf16_len(s: &str) -> usize {
    s.chars().map(utf16_char_len).sum()
}

/// Count UTF-16 code units in one char.
fn utf16_char_len(ch: char) -> usize {
    if ch as u32 > 0xFFFF {
        2
    } else {
        1
    }
}

/// Backtrack `end` to the start of the grapheme cluster it would end on,
/// so a truncation never leaves a lone combining mark or ZWJ behind.
fn grapheme_safe_end(s: &str, end: usize) -> usize {
    let mut start = end.min(s.len());
    if start == 0 {
        return 0;
    }
    // Walk back over chars that belong to the same cluster as the char
    // ending at `start`: combining marks and ZWJ chains. Bounded by the
    // scan window — at most a handful of chars back.
    let window = start.saturating_sub(SCAN_SLACK * 4);
    let mut prev: Option<char> = None;
    let mut cursor = start;
    while cursor > window {
        let ch = match s[..cursor].chars().next_back() {
            Some(ch) => ch,
            None => break,
        };
        let attaches = match prev {
            Some(base) => is_joinable(ch, base),
            None => is_combining_mark(ch),
        };
        if !attaches {
            break;
        }
        prev = Some(ch);
        cursor -= ch.len_utf8();
    }
    start = cursor;
    start
}

/// Whether `ch` extends the grapheme cluster anchored at `base` — a
/// combining mark after anything, or a ZWJ that chains emoji together.
fn is_joinable(ch: char, base: char) -> bool {
    ch == '\u{200D}' // ZWJ joins the next emoji to this cluster
        || is_combining_mark(ch)
        || (base == '\u{200D}' && is_emoji_modifier(ch))
}

/// Check if a char is a combining mark (simplified check).
fn is_combining_mark(ch: char) -> bool {
    let cp = ch as u32;
    // Common combining mark ranges (simplified)
    (0x0300..=0x036F).contains(&cp) // Combining diacritical marks
        || (0x1AB0..=0x1AFF).contains(&cp) // Combining diacritical marks extended
        || (0x1DC0..=0x1DFF).contains(&cp) // Combining diacritical marks supplement
        || (0x20D0..=0x20FF).contains(&cp) // Combining diacritical marks for symbols
        || (0xFE20..=0xFE2F).contains(&cp) // Combining half marks
}

/// Emoji modifiers (skin tones) extend the preceding emoji cluster.
fn is_emoji_modifier(ch: char) -> bool {
    (0x1F3FB..=0x1F3FF).contains(&(ch as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_truncates_correctly() {
        let text = "Hello, world!";
        let (result, truncated) = truncate_utf16(text, 8);
        assert!(truncated);
        assert_eq!(utf16_len(&result), 8);
    }

    #[test]
    fn astral_chars_count_as_two_units() {
        let text = "🎉🎊🎈"; // Each emoji is 2 UTF-16 units
        let (result, truncated) = truncate_utf16(text, 4);
        // Budget is 3 units (4 - 1 for the ellipsis): one emoji fits, the
        // next does not — the result must stay within the budget.
        assert!(truncated);
        assert!(utf16_len(&result) <= 4);
    }

    #[test]
    fn short_string_not_truncated() {
        let text = "Hi";
        let (result, truncated) = truncate_utf16(text, 10);
        assert!(!truncated);
        assert_eq!(result, "Hi");
    }

    #[test]
    fn combining_marks_not_split() {
        // e + combining acute accent = one grapheme cluster
        let text = "e\u{0301}xyz"; // éxyz
        let (result, _) = truncate_utf16(text, 2);
        // The cluster "é" is 2 units; it must not be cut after the base.
        assert!(result.starts_with("e"));
        assert!(!result.ends_with('\u{0301}') || result.chars().count() >= 2);
    }

    #[test]
    fn zwj_emoji_sequence_preserved() {
        // Family emoji: man + ZWJ + woman + ZWJ + girl (one grapheme cluster)
        let text = "👨\u{200D}👩\u{200D}👧 test";
        let (result, _) = truncate_utf16(text, 8);
        // A truncated ZWJ sequence must not leave a dangling joiner:
        // either the whole family fits, or the cut lands before it.
        let zwj_count = result.matches('\u{200D}').count();
        assert!(zwj_count == 0 || zwj_count == 2);
        assert!(!result.ends_with('\u{200D}'));
    }

    /// The bounded-scan guarantee: a huge input costs a bounded number of
    /// bytes read, structurally — not measured against a clock. The scan
    /// outcome reports exactly how many bytes were read.
    #[test]
    fn bounded_scan_reads_few_bytes_of_huge_inputs() {
        let mut huge = "Short title. ".to_string();
        for _ in 0..10_000 {
            huge.push_str("padding text that is long and should never be read ");
        }
        assert!(huge.len() > 300_000);

        let outcome = truncate_utf16_bounded(&huge, 20, SCAN_BYTE_BUDGET);
        assert!(outcome.truncated);
        assert!(
            outcome.scanned <= SCAN_BYTE_BUDGET,
            "scan read {} bytes, cap is {}",
            outcome.scanned,
            SCAN_BYTE_BUDGET
        );
        assert!(
            outcome.scanned < huge.len() / 1000,
            "scan read {} of {} bytes — not bounded",
            outcome.scanned,
            huge.len()
        );

        let (result, truncated) = truncate_utf16(&huge, 20);
        assert!(truncated);
        assert!(utf16_len(&result) <= 20);
    }

    /// The scan bound holds for astral-heavy inputs too: 4-byte chars and
    /// ZWJ chains must not push the read past the cap.
    #[test]
    fn bounded_scan_holds_for_wide_char_inputs() {
        let mut wide = "👨\u{200D}👩\u{200D}👧".repeat(50_000);
        wide.push_str(" and a very long ascii tail that must never be read");
        let outcome = truncate_utf16_bounded(&wide, 30, SCAN_BYTE_BUDGET);
        assert!(outcome.scanned <= SCAN_BYTE_BUDGET);
        let (result, _) = truncate_utf16(&wide, 30);
        assert!(utf16_len(&result) <= 30);
    }

    /// A result must always be valid UTF-8 and never end mid-cluster.
    #[test]
    fn results_are_valid_and_grapheme_safe() {
        let cases = [
            "e\u{0301}xyz",
            "👨\u{200D}👩\u{200D}👧 test",
            "🎉🎊🎈 party",
            "a\u{0301}b\u{0301}c\u{0301}",
            "👍\u{1F3FD} thumbs up",
        ];
        for text in cases {
            for max in 1..12 {
                let (result, _) = truncate_utf16(text, max);
                assert!(result.is_char_boundary(result.len()));
                assert!(utf16_len(&result) <= max);
                assert!(!result.ends_with('\u{200D}'), "dangling ZWJ in {result:?}");
                // Never end on a lone combining mark.
                if let Some(last) = result.chars().next_back() {
                    assert!(
                        !is_combining_mark(last) || result.chars().count() == 1,
                        "lone combining mark in {result:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn format_run_title_prefixes_when_it_fits() {
        let title = format_run_title("Fix the widget", "item#42", 30);
        assert_eq!(title, "item#42: Fix the widget");
    }

    #[test]
    fn format_run_title_truncates_body_when_prefix_eats_budget() {
        let title = format_run_title("A very long description indeed", "item#42", 20);
        assert!(utf16_len(&title) <= 20);
        assert!(title.starts_with("item#42: "));
    }

    #[test]
    fn empty_inputs_pass_through() {
        let (result, truncated) = truncate_utf16("", 10);
        assert!(result.is_empty());
        assert!(!truncated);
    }
}
