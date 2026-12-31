//! spiral-core - transcript parsing and chunked rendering (ADR-0001 A4,
//! issue #1565). The words the run view says about each step of a run
//! live behind `spiral-store`, the bytes live in the store's files; this
//! module is the pure middle: one log line in, one [`Block`] out;
//! arbitrarily long span text in, an ordered list of chunks out that
//! never split a UTF-8 code point, and a render-budget function that
//! answers which chunks a viewport needs.

use crate::span::ItemRef;
use serde_json::Value;

/// The largest [`Block::body`] a viewer sees (ADR-0001 A4): 4000
/// characters, counted per Unicode scalar value. Everything past it
/// becomes the omitted note [`cap_body`] appends.
pub const BODY_LIMIT: usize = 4000;

/// The byte target of one chunk of span text (issue #1565): above it the
/// chunker switches on, so a single 5 MB line renders as a bounded list
/// of chunks the view can paint one window at a time.
pub const CHUNK_TARGET_BYTES: usize = 256 * 1024;

/// One chunk of a span's text: the slice's byte range in the source, so
/// the rich-parse cache keys on the span's identity plus this index.
/// The range never splits a UTF-8 code point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpanChunk {
    /// The chunk's first byte in the source text.
    pub start: usize,
    /// The chunk's first byte past its last byte (exclusive end).
    pub end: usize,
}

/// One block of the run view (ADR-0001 A4): what the agent did in one
/// step, in the words [`parse_transcript_line`] chose.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Block {
    /// The step's dialect, from the JSON line's `type` field - or `text`
    /// for a line that did not parse as a typed JSON object.
    pub kind: String,
    /// The step's short name: the first string value under `tool`,
    /// `name`, `title` (in that order); otherwise the `type`. Empty only
    /// for `text` blocks, which have nothing to name.
    pub title: String,
    /// The step's words: the first string value under `text`, `content`,
    /// `output`, `message`, `error` (in that order), else the raw line
    /// for a `text` block, else empty. Never longer than
    /// [`BODY_LIMIT`] plus the omitted note.
    pub body: String,
    /// The exact source line, uncapped - the block's identity, kept for
    /// tools that want the JSON the viewer summarised.
    pub raw: String,
}

/// One line of a run log as a [`Block`] (ADR-0001 A4):
///
/// - a JSON object with a string `type` field names the block:
///   `kind` is the `type`, [`Block::title`] is the first string value
///   under `tool`, `name`, `title` (in that order, the `type` itself as
///   the fallback) and [`Block::body`] the first string value under
///   `text`, `content`, `output`, `message`, `error` (in that order,
///   empty as the fallback);
/// - any other line - not JSON, JSON that is not an object (an array, a
///   number, a bare string), or an object without a string `type` -
///   becomes one `text` block whose body is the whole line.
///
/// The body is capped ([`cap_body`]) whatever the block is. Pure.
pub fn parse_transcript_line(line: &str) -> Block {
    if let Ok(value) = serde_json::from_str::<Value>(line) {
        if let Some(object) = value.as_object() {
            if let Some(kind) = string_of(object, "type") {
                let title = ["tool", "name", "title"]
                    .iter()
                    .find_map(|key| string_of(object, key))
                    .unwrap_or_else(|| kind.clone());
                let body = ["text", "content", "output", "message", "error"]
                    .iter()
                    .find_map(|key| string_of(object, key))
                    .unwrap_or_default();
                return Block {
                    kind,
                    title,
                    body: cap_body(body),
                    raw: line.to_string(),
                };
            }
        }
    }
    Block::default_text(line)
}

/// The `text` block of one non-typed line: kind `text`, no title, the
/// line (capped) as the body. [`parse_transcript_line`]'s fallback.
impl Block {
    fn default_text(line: &str) -> Block {
        Block {
            kind: "text".to_string(),
            title: String::new(),
            body: cap_body(line.to_string()),
            raw: line.to_string(),
        }
    }
}

/// Chunk one span's text into an ordered list of [`SpanChunk`]s (issue
/// #1565): the pure chunking half of the incremental transcript render.
///
/// The whole text is one chunk when it fits the byte target (the common
/// case - the chunker is not worth running); above it the text splits
/// at the last line break at or before each target boundary, so a
/// code-fence marker is never split mid-line and a chunk never ends
/// inside a line when a break exists. The chunk boundary always snaps
/// forward to a UTF-8 code point start, so no chunk can cut a multi-byte
/// character. A line longer than the target with no break inside it
/// (pathological: one enormous word) still splits at code-point
/// boundaries, because the ceiling is a correctness rule, not a
/// preference.
///
/// The returned chunks cover the whole text exactly, in order, with no
/// gap and no overlap. Pure.
pub fn chunk_span_text(text: &str, target: usize) -> Vec<SpanChunk> {
    let target = target.max(1);
    let bytes = text.as_bytes();
    if bytes.len() <= target {
        return vec![SpanChunk {
            start: 0,
            end: bytes.len(),
        }];
    }
    let mut chunks = Vec::new();
    let mut start = 0usize;
    while start < bytes.len() {
        let horizon = start.saturating_add(target);
        let end = if horizon >= bytes.len() {
            bytes.len()
        } else {
            // Prefer the last line break inside [start, horizon): the
            // chunk ends after it, whole lines only.
            match bytes[start..horizon].iter().rposition(|&b| b == b'\n') {
                Some(break_at) if break_at + 1 < horizon => start + break_at + 1,
                // No break in reach (a huge single line): the horizon
                // snapped to a code point start - never mid-character.
                _ => code_point_start(bytes, horizon),
            }
        };
        let end = code_point_start(bytes, end);
        chunks.push(SpanChunk { start, end });
        start = end;
    }
    chunks
}

/// Snap `index` forward to the start of a UTF-8 code point (the first
/// byte that is not a continuation byte `10xxxxxx`), never past the
/// end of the text. Pure.
fn code_point_start(bytes: &[u8], index: usize) -> usize {
    let mut index = index.min(bytes.len());
    while index < bytes.len() && bytes[index] & 0xC0 == 0x80 {
        index += 1;
    }
    index
}

/// The visible chunk window of a chunked span (issue #1565): the pure
/// render-budget half. Given the chunk list (from [`chunk_span_text`]),
/// a scroll offset in bytes and a viewport height in bytes, returns the
/// inclusive range of chunk indices to lay out - the chunks the window
/// shows plus one chunk of overdraw on each side, so scrolling one
/// byte does not expose a blank frame.
///
/// `offset` and `height` are measured in the chunk's own byte space;
/// the mapping is linear, so the window is a bounded arithmetic
/// computation - no layout, no rich parse. Pure.
pub fn visible_chunk_window(
    chunks: &[SpanChunk],
    offset: usize,
    height: usize,
) -> std::ops::Range<usize> {
    if chunks.is_empty() {
        return 0..0;
    }
    if height == 0 {
        // A zero-height viewport still needs the chunk it sits on.
        let first = window_first(chunks, offset);
        return first..(first + 1).min(chunks.len());
    }
    let first = window_first(chunks, offset.saturating_sub(height / 2));
    let last = window_first(
        chunks,
        offset.saturating_add(height).saturating_add(height / 2),
    );
    first..(last + 1).min(chunks.len())
}

/// The index of the chunk whose byte span contains `byte`. Pure.
fn window_first(chunks: &[SpanChunk], byte: usize) -> usize {
    // The chunks are ordered and cover the text; a linear scan is
    // proportional to the chunk count, and callers pass a bounded
    // window. Binary search would only pay off above ~100k chunks.
    let mut index = chunks.len() - 1;
    for (i, chunk) in chunks.iter().enumerate() {
        if byte < chunk.end {
            index = i;
            break;
        }
    }
    index.min(chunks.len() - 1)
}

/// The string value of one key of a JSON object - `None` when the key is
/// absent or its value is not a string.
fn string_of(object: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    object.get(key).and_then(Value::as_str).map(str::to_string)
}

/// The [`Block`]s of one tail batch (ADR-0001 A4): every line parsed
/// ([`parse_transcript_line`]) and then [`collapse`]d, so a run of plain
/// chatter lines lands as one block. Pure.
pub fn blocks(lines: &[String]) -> Vec<Block> {
    collapse(
        lines
            .iter()
            .map(|line| parse_transcript_line(line))
            .collect(),
    )
}

/// Merge consecutive `text` blocks into one (ADR-0001 A4): chatter that
/// arrived line by line reads as one block of output. Every other block
/// is kept, in order, untouched. The merged body is rejoined with line
/// breaks and capped again, so a merge never un-does the
/// [`BODY_LIMIT`]; the merged `raw` keeps the exact source lines.
pub fn collapse(mut blocks: Vec<Block>) -> Vec<Block> {
    let mut merged: Vec<Block> = Vec::new();
    for block in blocks.drain(..) {
        match merged.last_mut() {
            Some(last) if block.kind == "text" && last.kind == "text" => {
                if !last.body.is_empty() && !block.body.is_empty() {
                    last.body.push('\n');
                }
                last.body.push_str(&block.body);
                if !last.raw.is_empty() {
                    last.raw.push('\n');
                }
                last.raw.push_str(&block.raw);
                last.body = cap_body(std::mem::take(&mut last.body));
            }
            _ => merged.push(block),
        }
    }
    merged
}

/// Cut a body to [`BODY_LIMIT`] characters (ADR-0001 A4, issue #30):
/// everything past the limit is replaced by a note that states how many
/// characters were omitted, so the viewer knows the block is abridged
/// rather than short. Within the limit, the body returns unchanged.
pub fn cap_body(body: impl Into<String>) -> String {
    let body: String = body.into();
    let total: Vec<char> = body.chars().collect();
    if total.len() <= BODY_LIMIT {
        return body;
    }
    let omitted = total.len() - BODY_LIMIT;
    let kept: String = total[..BODY_LIMIT].iter().collect();
    format!("{kept}\n… {omitted} characters omitted")
}

/// Does a run-log file name belong to one run of one work item (issues
/// #30)? True exactly when the name contains `-run<run>-` bounded by the
/// dashes and ends with `-i<issue>.log` - the daemon names its run logs
/// `<timestamp>-run<run>-<slug>-i<issue>.log`, so
/// `20261210T205655Z-run11-spiral-i7.log` matches run 11, issue 7 and
/// not run 1 (the dash after `run1` is part of `run11`). Pure.
pub fn run_log_name_matches(file_name: &str, run: u64, issue: u64) -> bool {
    file_name.contains(&format!("-run{run}-")) && file_name.ends_with(&format!("-i{issue}.log"))
}

/// Is a run log's header line one of this item's repo and issue? A log's
/// name carries the repo without its owner, and run and issue numbers
/// repeat across repos (issue #5329); both writers open the log with
/// `# run N repo owner/repo issue #M ...`. GitHub names ignore case. Pure.
pub fn run_log_header_matches(line: &str, item: &ItemRef) -> bool {
    let words: Vec<&str> = line.split_whitespace().take(7).collect();
    let ["#", "run", _, "repo", repo, "issue", issue] = words.as_slice() else {
        return false;
    };
    repo.eq_ignore_ascii_case(&format!("{}/{}", item.owner, item.repo))
        && issue.strip_prefix('#').and_then(|n| n.parse::<u64>().ok()) == Some(item.issue)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `text` kind of every fallback line.
    const TEXT: &str = "text";

    #[test]
    fn a_typed_json_line_becomes_its_block() {
        let block = parse_transcript_line(r#"{"type":"tool_use","tool":"edit","text":"patched"}"#);
        assert_eq!(block.kind, "tool_use");
        assert_eq!(block.title, "edit");
        assert_eq!(block.body, "patched");
    }

    #[test]
    fn a_json_object_without_a_type_is_a_text_block_of_the_whole_line() {
        // objects only.
        for line in ["[1,2,3]", "42", "\"just a string\"", "not json at all", ""] {
            let block = parse_transcript_line(line);
            assert_eq!(block.kind, TEXT, "line {line:?} is text");
            assert_eq!(block.body, line);
        }
    }

    #[test]
    fn a_non_string_type_field_is_a_text_block_too() {
        let block = parse_transcript_line(r#"{"type":7,"text":"words"}"#);
        assert_eq!(block.kind, TEXT);
        assert_eq!(block.body, r#"{"type":7,"text":"words"}"#);
    }

    #[test]
    fn title_follows_the_key_order_tool_name_title() {
        let block = parse_transcript_line(
            r#"{"type":"tool_use","title":"third","name":"second","tool":"first"}"#,
        );
        assert_eq!(block.title, "first");

        // Without `tool`, `name` is the first string value.
        let block = parse_transcript_line(r#"{"type":"tool_use","title":"third","name":"second"}"#);
        assert_eq!(block.title, "second");

        // Without both, `title` carries the name.
        let block = parse_transcript_line(r#"{"type":"tool_use","title":"third"}"#);
        assert_eq!(block.title, "third");
    }

    #[test]
    fn the_type_falls_back_to_the_title() {
        let block = parse_transcript_line(r#"{"type":"note"}"#);
        assert_eq!(block.title, "note");
    }

    #[test]
    fn a_non_string_title_value_is_skipped() {
        // `tool` is there but not a string: `name` is the first *string*
        // value after it, `title` the next.
        let block =
            parse_transcript_line(r#"{"type":"tool_use","tool":5,"name":"second","title":"t"}"#);
        assert_eq!(block.title, "second");
    }

    #[test]
    fn body_follows_the_key_order_text_content_output_message_error() {
        let block = parse_transcript_line(
            r#"{"type":"note","text":"a","content":"b","output":"c","message":"d","error":"e"}"#,
        );
        assert_eq!(block.body, "a");
        let block =
            parse_transcript_line(r#"{"type":"note","content":"b","output":"c","message":"d"}"#);
        assert_eq!(block.body, "b");
        let block = parse_transcript_line(r#"{"type":"note","output":"c","message":"d"}"#);
        assert_eq!(block.body, "c");
        let block = parse_transcript_line(r#"{"type":"note","message":"d"}"#);
        assert_eq!(block.body, "d");
    }

    #[test]
    fn a_typed_line_without_a_body_field_has_an_empty_body() {
        let block = parse_transcript_line(r#"{"type":"note"}"#);
        assert_eq!(block.body, "");
    }

    #[test]
    fn a_long_body_is_cut_with_the_omitted_count() {
        let long = "x".repeat(BODY_LIMIT + 100);
        let block = parse_transcript_line(&long);
        assert!(block.body.ends_with("… 100 characters omitted"));
    }

    #[test]
    fn a_body_at_the_limit_is_not_cut() {
        let exact = "y".repeat(BODY_LIMIT);
        assert_eq!(parse_transcript_line(&exact).body, exact);
    }

    #[test]
    fn the_limit_counts_characters_not_bytes() {
        // 4000 two-byte `é`s are exactly 4000 characters: not cut.
        let chars = "é".repeat(BODY_LIMIT);
        let block = parse_transcript_line(&format!(r#"{{"type":"t","text":"{chars}"}}"#));
        assert_eq!(block.body, chars);
    }

    #[test]
    fn collapse_merges_consecutive_text_blocks() {
        let blocks = collapse(vec![
            parse_transcript_line("one"),
            parse_transcript_line("two"),
            parse_transcript_line(r#"{"type":"note","title":"n"}"#),
            parse_transcript_line("three"),
        ]);
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].body, "one\ntwo");
        assert_eq!(blocks[0].raw, "one\ntwo");
        assert_eq!(blocks[1].kind, "note");
        assert_eq!(blocks[2].body, "three");
    }

    #[test]
    fn collapse_keeps_every_other_block_in_place() {
        let blocks = collapse(vec![
            parse_transcript_line(r#"{"type":"a","text":"1"}"#),
            parse_transcript_line(r#"{"type":"b","text":"2"}"#),
            parse_transcript_line("c"),
        ]);
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].kind, "a");
        assert_eq!(blocks[1].kind, "b");
        assert_eq!(blocks[2].kind, "text");
    }

    #[test]
    fn collapse_merges_empty_text_lines_then_real_text() {
        // The first empty line contributes no break (the merge only
        // joins non-empty bodies with '\n'), so the result is "real".
        let blocks = collapse(vec![
            parse_transcript_line(""),
            parse_transcript_line("real"),
        ]);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].body, "real");
    }

    #[test]
    fn blocks_parses_a_batch_and_collapses_it() {
        let lines = vec![
            "first".to_string(),
            r#"{"type":"note","title":"t"}"#.to_string(),
            "second".to_string(),
        ];
        let blocks = blocks(&lines);
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].body, "first");
        assert_eq!(blocks[1].kind, "note");
        assert_eq!(blocks[2].body, "second");
    }

    #[test]
    fn run_log_names_match_their_run_and_issue() {
        assert!(run_log_name_matches(
            "20261210T205655Z-run11-spiral-i7.log",
            11,
            7
        ));
        assert!(!run_log_name_matches(
            "20261210T205655Z-run11-spiral-i7.log",
            1,
            7
        ));
        assert!(!run_log_name_matches(
            "20261210T205655Z-run11-spiral-i71.log",
            11,
            7
        ));
        assert!(!run_log_name_matches("other.log", 11, 7));
    }

    // -------------------------------------------------------------
    // Issue #1565: chunked incremental rendering.

    /// A text that fits the target is one chunk.
    #[test]
    fn text_within_the_target_chunks_as_one_piece() {
        let text = "a".repeat(1000);
        assert_eq!(
            chunk_span_text(&text, CHUNK_TARGET_BYTES),
            vec![SpanChunk {
                start: 0,
                end: 1000
            }]
        );
    }

    /// The chunks cover the whole text, in order, with no gap or
    /// overlap - the property the rich-parse cache depends on.
    #[test]
    fn chunks_cover_the_text_exactly() {
        let text: String = (0..300_000)
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect();
        let chunks = chunk_span_text(&text, 64 * 1024);
        assert!(chunks.len() > 1);
        assert_eq!(chunks[0].start, 0);
        assert_eq!(chunks[chunks.len() - 1].end, text.len());
        for pair in chunks.windows(2) {
            assert_eq!(pair[0].end, pair[1].start, "chunks must tile the text");
        }
        let rejoined: String = chunks
            .iter()
            .map(|c| &text[c.start..c.end])
            .collect::<String>();
        assert_eq!(rejoined, text);
    }

    /// Chunks end at line breaks when breaks are in reach, so a fence
    /// marker never splits mid-line.
    #[test]
    fn chunks_prefer_line_breaks() {
        let text: String = (0..100).map(|i| format!("line {i}\n")).collect::<String>();
        let chunks = chunk_span_text(&text, 200);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            let slice = &text[chunk.start..chunk.end];
            assert!(slice.ends_with('\n') || chunk.end == text.len());
            // No chunk starts mid-line.
            assert!(chunk.start == 0 || text.as_bytes()[chunk.start - 1] == b'\n');
        }
    }

    /// A 5 MB single line with no whitespace still chunks without
    /// splitting a code point (the regression test the issue asks
    /// for).
    #[test]
    fn a_five_megabyte_single_line_never_splits_a_code_point() {
        // Multibyte payload: every third character is three bytes.
        let mut text = String::with_capacity(5 * 1024 * 1024);
        let mut pushed = 0usize;
        while pushed < 5 * 1024 * 1024 {
            text.push('界');
            pushed += 3;
        }
        let chunks = chunk_span_text(&text, CHUNK_TARGET_BYTES);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            // Both ends are code point starts.
            let start_ok = chunk.start == 0 || text.as_bytes()[chunk.start] & 0xC0 != 0x80;
            let end_ok = chunk.end == text.len() || text.as_bytes()[chunk.end] & 0xC0 != 0x80;
            assert!(start_ok, "chunk start splits a code point");
            assert!(end_ok, "chunk end splits a code point");
        }
        // And chunking 5 MB is linear: bounded by construction here.
    }

    /// The visible window is arithmetic: bounded, no layout. The
    /// timing check lives in the app's tests (the core is pure - no
    /// clock); here the window is computed for a large span and the
    /// iteration itself must not blow up.
    #[test]
    fn the_visible_window_is_bounded_and_ordered() {
        let text = "l\n".repeat(100_000);
        let chunks = chunk_span_text(&text, CHUNK_TARGET_BYTES);
        for offset in (0..text.len()).step_by(65536) {
            let window = visible_chunk_window(&chunks, offset, 40 * 1024);
            assert!(!window.is_empty());
            assert!(window.start <= window.end);
            assert!(window.end <= chunks.len());
        }
        // A window near the end clamps.
        let window = visible_chunk_window(&chunks, text.len() - 10, 40 * 1024);
        assert!(window.end <= chunks.len());
    }

    /// An empty chunk list answers an empty window.
    #[test]
    fn an_empty_chunk_list_has_an_empty_window() {
        assert_eq!(visible_chunk_window(&[], 0, 100), 0..0);
    }

    /// A zero-height viewport still names one chunk.
    #[test]
    fn a_zero_height_viewport_names_one_chunk() {
        let text = "a".repeat(300_000);
        let chunks = chunk_span_text(&text, 64 * 1024);
        let window = visible_chunk_window(&chunks, 70_000, 0);
        assert_eq!(window.len(), 1);
    }
}
