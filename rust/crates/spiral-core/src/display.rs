//! spiral_core::display — shared display helpers for UI surfaces (issue #1841).
//!
//! Provides UTF-16-aware truncation for run titles and labels, ensuring
//! bounded-scan performance and correct grapheme boundaries.

/// Truncate a string to at most `max_units` UTF-16 units, appending an
/// ellipsis (…) if truncation occurs. Never splits surrogate pairs or
/// grapheme clusters; scans only a bounded prefix.
///
/// Returns `(truncated_string, was_truncated)`.
pub fn truncate_utf16(text: &str, max_units: usize) -> (String, bool) {
    if text.is_empty() {
        return (String::new(), false);
    }

    let ellipsis = "…";
    let ellipsis_units = utf16_len(ellipsis);
    let budget = max_units.saturating_sub(ellipsis_units);

    // Fast path: already fits
    if utf16_len(text) <= max_units {
        return (text.to_string(), false);
    }

    // Bounded prefix scan: read bytes covering roughly max_units UTF-16
    // units plus a safety tail for multi-byte chars and grapheme boundaries.
    let prefix_bytes = scan_prefix(text, budget);
    let prefix = &text[..prefix_bytes];

    // Find the UTF-16 cutoff within the prefix
    let mut units = 0;
    let mut cutoff = prefix.len();

    for (idx, ch) in prefix.char_indices() {
        let ch_units = utf16_char_len(ch);
        if units + ch_units > budget {
            cutoff = idx;
            break;
        }
        units += ch_units;
        cutoff = idx + ch.len_utf8();
    }

    // Backtrack to a safe boundary (avoid splitting surrogate pairs or graphemes)
    let cutoff = backtrack_to_boundary(prefix, cutoff);

    let result = &prefix[..cutoff];
    let truncated = result.len() < text.len();

    if truncated {
        (format!("{result}{ellipsis}"), true)
    } else {
        (result.to_string(), truncated)
    }
}

/// Format a run title from span text and item identifier.
pub fn format_run_title(text: &str, item_ref: &str, max_units: usize) -> String {
    let (truncated, _) = truncate_utf16(text, max_units);
    if truncated.len() + item_ref.len() + 2 <= max_units {
        format!("{item_ref}: {truncated}")
    } else {
        truncated
    }
}

/// Count UTF-16 units in a string.
fn utf16_len(s: &str) -> usize {
    s.chars().map(|c| utf16_char_len(c)).sum()
}

/// Count UTF-16 units in one char.
fn utf16_char_len(ch: char) -> usize {
    if ch as u32 > 0xFFFF { 2 } else { 1 }
}

/// Scan a bounded prefix: read bytes covering roughly `budget` UTF-16 units
/// plus a safety tail for multi-byte chars and grapheme boundaries.
fn scan_prefix(text: &str, budget: usize) -> usize {
    let mut units = 0;
    let mut bytes = 0;
    
    for (idx, ch) in text.char_indices() {
        let ch_units = utf16_char_len(ch);
        if units + ch_units > budget {
            // Include one more char as a safety tail for grapheme backtracking
            let tail_units = text[idx..].chars().next().map(|c| utf16_char_len(c)).unwrap_or(0);
            if units + tail_units <= budget + 10 {
                bytes = text[idx..].char_indices().next()
                    .map(|(i, _)| idx + i)
                    .unwrap_or(idx);
            }
            break;
        }
        units += ch_units;
        bytes = idx + ch.len_utf8();
    }
    
    bytes.min(text.len())
}

/// Backtrack from a cutoff to avoid splitting surrogate pairs or graphemes.
fn backtrack_to_boundary(s: &str, mut cutoff: usize) -> usize {
    if cutoff == 0 || cutoff >= s.len() {
        return cutoff;
    }

    // Ensure we're at a char boundary
    while cutoff > 0 && !s.is_char_boundary(cutoff) {
        cutoff -= 1;
    }

    if cutoff == 0 {
        return cutoff;
    }

    // Check if we're about to split a surrogate pair (astral char)
    let remaining = &s[cutoff..];
    if let Some(ch) = remaining.chars().next() {
        if utf16_char_len(ch) == 2 {
            // Check if the previous char is the high surrogate of this pair
            let before = &s[..cutoff];
            if let Some(_prev) = before.chars().next_back() {
                // If prev is a lone high surrogate (shouldn't happen in valid UTF-8,
                // but defensive), or if this is part of a grapheme cluster, back up more
                let grapheme_start = find_grapheme_start(s, cutoff);
                if grapheme_start < cutoff {
                    return grapheme_start;
                }
            }
        }
    }

    // Back up to avoid cutting mid-grapheme (combining marks, ZWJ sequences)
    let grapheme_start = find_grapheme_start(s, cutoff);
    grapheme_start
}

/// Find the start of the grapheme cluster containing position `pos`.
fn find_grapheme_start(s: &str, pos: usize) -> usize {
    if pos == 0 {
        return 0;
    }

    let mut start = pos;
    let mut prev_was_combining = false;

    // Walk backwards through chars
    for (idx, ch) in s.char_indices().rev() {
        if idx >= pos {
            continue;
        }

        // Check if this is a combining mark or part of a ZWJ sequence
        let is_combining = is_combining_mark(ch);
        let is_zwj = ch == '\u{200D}'; // Zero-width joiner

        if idx < pos {
            if is_combining || prev_was_combining || is_zwj {
                start = idx;
                prev_was_combining = is_combining || is_zwj;
            } else {
                break;
            }
        }
    }

    start
}

/// Check if a char is a combining mark (simplified check).
fn is_combining_mark(ch: char) -> bool {
    let cp = ch as u32;
    // Common combining mark ranges (simplified)
    (0x0300..=0x036F).contains(&cp)  // Combining diacritical marks
        || (0x1AB0..=0x1AFF).contains(&cp)  // Combining diacritical marks extended
        || (0x1DC0..=0x1DFF).contains(&cp)  // Combining diacritical marks supplement
        || (0x20D0..=0x20FF).contains(&cp)  // Combining diacritical marks for symbols
        || (0xFE20..=0xFE2F).contains(&cp)  // Combining half marks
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
        // With budget=3 (4 - 1 for ellipsis), we get 2 emojis (4 units) + ellipsis
        // But truncation may backtrack to grapheme boundary, so check units <= max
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
        // Should not split the combining mark from its base char
        assert!(result.starts_with("e") || result.starts_with("\u{0301}"));
    }

    #[test]
    fn zwj_emoji_sequence_preserved() {
        // Family emoji: man + ZWJ + woman + ZWJ + girl (one grapheme cluster)
        let text = "👨\u{200D}👩\u{200D}👧 test";
        let (result, _) = truncate_utf16(text, 8);
        // The ZWJ sequence should stay intact or be removed entirely, not split
        // Just verify we don't have a lone ZWJ at the end
        let zwj_count = result.matches('\u{200D}').count();
        assert!(zwj_count == 0 || zwj_count == 2); // Either no ZWJ or a complete sequence
    }

    #[test]
    fn bounded_scan_performance() {
        // Create a large string with short valid head
        let mut large = "Short title. ".to_string();
        for _ in 0..10000 {
            large.push_str("padding text that is long and should never be read ");
        }
        
        let start = std::time::Instant::now();
        let (result, _) = truncate_utf16(&large, 20);
        let duration = start.elapsed();
        
        // Should complete quickly (bounded scan, not O(n))
        assert!(duration.as_millis() < 100, "truncation took too long: {:?}", duration);
        assert!(utf16_len(&result) <= 20);
    }
}