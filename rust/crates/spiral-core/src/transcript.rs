//! spiral_core::transcript — the agent run's transcript as pure blocks
//! (ADR-0001 A4, issue #30). A run log is the agent's JSON output, one
//! JSON object per line, with non-JSON lines occurring too. This module
//! turns the lines into [`Block`]s (what the Run tab lists, one block per
//! step), merges the consecutive non-JSON (`text`) chatter into one block
//! each ([`collapse`]), cuts oversized bodies to the [`BODY_LIMIT`] with
//! an honest omitted count ([`cap_body`]), and matches run-log file names
//! ([`run_log_name_matches`]). Everything takes data and returns data.
//!
//! Pure: no I/O, no clock, no process spawning (ADR-0001 D2) — the file
//! lives behind `spiral-store`, the words live here.

use serde_json::Value;

/// The largest [`Block::body`] a viewer sees (ADR-0001 A4): 4000
/// characters, counted per Unicode scalar value. Everything past it
/// becomes the omitted note [`cap_body`] appends.
pub const BODY_LIMIT: usize = 4000;

/// One block of the run view (ADR-0001 A4): what the agent did in one
/// step, in the words [`parse_transcript_line`] chose.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Block {
    /// The step's dialect, from the JSON line's `type` field — or `text`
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
    /// The exact source line, uncapped — the block's identity, kept for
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
/// - any other line — not JSON, JSON that is not an object (an array, a
///   number, a bare string), or an object without a string `type` —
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

/// The string value of one key of a JSON object — `None` when the key is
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
/// dashes and ends with `-i<issue>.log` — the daemon names its run logs
/// `<timestamp>-run<run>-<slug>-i<issue>.log`, so
/// `20261210T205655Z-run11-spiral-i7.log` matches run 11, issue 7 and
/// not run 1 (the dash after `run1` is part of `run11`). Pure.
pub fn run_log_name_matches(file_name: &str, run: u64, issue: u64) -> bool {
    file_name.contains(&format!("-run{run}-")) && file_name.ends_with(&format!("-i{issue}.log"))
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
        assert_eq!(
            block.raw,
            r#"{"type":"tool_use","tool":"edit","text":"patched"}"#
        );
    }

    #[test]
    fn a_json_object_without_a_type_is_a_text_block_of_the_whole_line() {
        let line = r#"{"name":"no marker here"}"#;
        let block = parse_transcript_line(line);
        assert_eq!(block.kind, TEXT);
        assert_eq!(block.title, "");
        assert_eq!(block.body, line, "the line, not the object's inner text");
        assert_eq!(block.raw, line);
    }

    #[test]
    fn a_plain_text_line_is_a_text_block_of_itself() {
        let block = parse_transcript_line("compiling rust/workspaces");
        assert_eq!(block.kind, TEXT);
        assert_eq!(block.title, "");
        assert_eq!(block.body, "compiling rust/workspaces");
        assert_eq!(block.raw, "compiling rust/workspaces");
    }

    #[test]
    fn json_that_is_not_an_object_is_a_text_block() {
        // An array, a number, a bare JSON string: typed blocks come from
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
        // value.
        let block = parse_transcript_line(r#"{"type":"t","tool":3,"name":"words"}"#);
        assert_eq!(block.title, "words");
    }

    #[test]
    fn body_follows_the_key_order_text_content_output_message_error() {
        // All six: `text` wins.
        let block = parse_transcript_line(
            r#"{"type":"t","error":"sixth","message":"fifth","output":"fourth","content":"third","text":"first"}"#,
        );
        assert_eq!(block.body, "first");

        // Without `text`, `content` is the first string value.
        let block = parse_transcript_line(
            r#"{"type":"t","error":"fifth","message":"fourth","output":"third","content":"second"}"#,
        );
        assert_eq!(block.body, "second");

        // Only `error` remains: still the body.
        let block = parse_transcript_line(r#"{"type":"t","error":"last"}"#);
        assert_eq!(block.body, "last");
    }

    #[test]
    fn a_typed_line_without_a_body_field_has_an_empty_body() {
        let block = parse_transcript_line(r#"{"type":"step","tool":"bash"}"#);
        assert_eq!(block.body, "");
    }

    #[test]
    fn a_long_body_is_cut_with_the_omitted_count() {
        let body = "x".repeat(BODY_LIMIT + 7);
        let block = parse_transcript_line(&format!(r#"{{"type":"t","text":"{body}"}}"#));
        let body = block.body;
        assert_eq!(
            body.chars().count(),
            BODY_LIMIT + "\n… 7 characters omitted".chars().count()
        );
        assert!(body.starts_with(&"x".repeat(BODY_LIMIT)));
        assert!(body.ends_with("\n… 7 characters omitted"));
    }

    #[test]
    fn a_body_at_the_limit_is_not_cut() {
        let body = "y".repeat(BODY_LIMIT);
        let block = parse_transcript_line(&format!(r#"{{"type":"t","text":"{body}"}}"#));
        assert_eq!(block.body, body, "exactly the limit: no note, no cut");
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
        let blocks = vec![
            parse_transcript_line("one"),
            parse_transcript_line("two"),
            parse_transcript_line("three"),
        ];
        let collapsed = collapse(blocks);
        assert_eq!(collapsed.len(), 1, "three lines of chatter, one block");
        assert_eq!(collapsed[0].kind, TEXT);
        assert_eq!(collapsed[0].title, "");
        assert_eq!(collapsed[0].body, "one\ntwo\nthree");
        assert_eq!(collapsed[0].raw, "one\ntwo\nthree");
    }

    #[test]
    fn collapse_keeps_every_other_block_in_place() {
        // Two steps with a run of chatter between them: the chatter
        // merges to one text block, the steps stay put.
        let lines = [
            r#"{"type":"tool_use","tool":"bash"}"#,
            "stdout one",
            "stdout two",
            r#"{"type":"tool_result","output":"words"}"#,
            r#"{"type":"tool_use","tool":"bash"}"#,
        ];
        let collapsed = collapse(
            lines
                .iter()
                .map(|line| parse_transcript_line(line))
                .collect(),
        );
        assert_eq!(collapsed.len(), 4, "text runs merged between steps");
        assert_eq!(
            collapsed
                .iter()
                .map(|block| block.kind.clone())
                .collect::<Vec<_>>(),
            ["tool_use", "text", "tool_result", "tool_use"]
        );
        assert_eq!(collapsed[0].title, "bash");
        assert_eq!(collapsed[3].title, "bash", "later blocks are untouched");
    }

    #[test]
    fn collapse_merges_empty_text_lines_then_real_text() {
        let blocks = vec![
            parse_transcript_line(""),
            parse_transcript_line(""),
            parse_transcript_line("words"),
        ];
        let collapsed = collapse(blocks);
        assert_eq!(collapsed.len(), 1);
        assert_eq!(
            collapsed[0].body, "words",
            "empty lines add nothing at the head"
        );
        // The limit holds after a merge too, with an honest omitted
        // count: 4000 kept characters, the 9 merged past it (\n +
        // "overflow") noted.
        let long = vec![
            parse_transcript_line(&"a".repeat(BODY_LIMIT)),
            parse_transcript_line("overflow"),
        ];
        let collapsed = collapse(long);
        assert_eq!(collapsed.len(), 1);
        assert!(
            collapsed[0].body.ends_with("\n… 9 characters omitted"),
            "{}",
            collapsed[0].body.chars().count()
        );
    }

    #[test]
    fn blocks_parses_a_batch_and_collapses_it() {
        let lines = vec!["start".to_string(), "continue".to_string()];
        let blocks = blocks(&lines);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].body, "start\ncontinue");
    }

    #[test]
    fn run_log_names_match_their_run_and_issue() {
        // The acceptance case: run 11, issue 7 — and no other run.
        let name = "20261210T205655Z-run11-spiral-i7.log";
        assert!(run_log_name_matches(name, 11, 7));
        assert!(
            !run_log_name_matches(name, 1, 7),
            "run1 must not match run11"
        );
        assert!(
            !run_log_name_matches(name, 11, 1),
            "the issue part must match too"
        );
        assert!(!run_log_name_matches(name, 1, 1));

        assert!(run_log_name_matches(
            "20261211T080000Z-run3-other-i2.log",
            3,
            2
        ));
        assert!(!run_log_name_matches(
            "20261211T080000Z-run3-other-i2.log",
            31,
            2
        ));
        // Without the `-run<run>-` core, never a match.
        assert!(!run_log_name_matches("run11-spiral-i7.log", 11, 7));
        // Not a matching extension, never a match.
        assert!(!run_log_name_matches(
            "20261210T205655Z-run11-spiral-i7.log.txt",
            11,
            7
        ));
    }
}
