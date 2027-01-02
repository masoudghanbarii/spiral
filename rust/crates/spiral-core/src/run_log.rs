//! One run's log as blocks: what the agent said, ran and changed.
//!
//! The issue agent writes one JSON object per line (opencode's `--format
//! json`) between a few plain lines of its own. A [`RunLog`] folds those
//! lines in; [`cards`] is what the conversation screen and the Inspector's
//! "Latest block" paint.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::redact::redact;

/// A run can write thousands of blocks; the newest ones are kept.
pub const MAX_BLOCKS: usize = 400;
/// The newest lines of one block that are kept.
const MAX_LINES: usize = 40;
const MAX_LINE_CHARS: usize = 400;
/// A run that wrote nothing for this long is quiet, not broken: a local
/// model can think for minutes.
const QUIET_SECONDS: u64 = 300;

/// How one line or card reads; the shell picks the color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tone {
    #[default]
    Plain,
    Muted,
    Good,
    Bad,
    /// The one card that is moving now.
    Live,
}

/// One block card, ready to paint.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Card {
    pub title: String,
    pub meta: String,
    pub tone: Tone,
    pub lines: Vec<(Tone, String)>,
    /// The agent said this in Markdown: the painter reads its bold, its
    /// inline code, its lists and its fenced blocks ([`reply_markdown`]).
    pub markdown: bool,
}

/// New lines of a run's log, as the worker read them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogChunk {
    /// The log file these lines are from.
    pub file: String,
    /// The byte the read started at. Zero starts the log over, also when
    /// the middle of a long log was left out.
    pub from: u64,
    /// The byte the next read starts at.
    pub next: u64,
    /// Whether older lines were left out.
    pub cut: bool,
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum Kind {
    /// The agent's own words.
    Said,
    /// What the person asked.
    Asked,
    /// The issue agent's plain lines.
    Note,
    Ran {
        failed: bool,
        exit: Option<i64>,
        seconds: Option<f64>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Block {
    kind: Kind,
    title: String,
    lines: Vec<String>,
}

/// A run's log, folded.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunLog {
    pub file: String,
    pub next: u64,
    pub cut: bool,
    /// Blocks dropped off the front so far.
    pub dropped: u64,
    /// The run's working folder; a restart moves to a new one.
    pub worktree: Option<String>,
    /// Tokens the newest step read.
    pub context: Option<u64>,
    /// Unix seconds of the newest event.
    pub last_event: Option<u64>,
    blocks: Vec<Block>,
    /// Keep the agent's words whole: a reply is read, a run is skimmed.
    whole_replies: bool,
}

/// A log line that is one of the agent's events.
pub(crate) fn event(line: &str) -> Option<Value> {
    serde_json::from_str::<Value>(line)
        .ok()
        .filter(Value::is_object)
}

impl RunLog {
    /// An empty log for a conversation, which keeps every word.
    pub(crate) fn whole_replies() -> Self {
        RunLog {
            whole_replies: true,
            ..RunLog::default()
        }
    }

    /// The person's own words, as they typed them.
    pub(crate) fn push_asked(&mut self, text: &str) {
        self.blocks.push(Block {
            kind: Kind::Asked,
            title: "you".into(),
            lines: text.lines().map(str::to_string).collect(),
        });
        self.trim();
    }

    pub(crate) fn push_error(&mut self, text: &str) {
        let lines = self.body(text);
        self.blocks.push(Block {
            kind: Kind::Ran {
                failed: true,
                exit: None,
                seconds: None,
            },
            title: "error".into(),
            lines,
        });
        self.trim();
    }

    /// A line of the shell's own, in a card called `title`.
    pub(crate) fn push_note(&mut self, title: &str, text: &str) {
        self.blocks.push(Block {
            kind: Kind::Note,
            title: title.into(),
            lines: vec![text.to_string()],
        });
        self.trim();
    }

    fn trim(&mut self) {
        let extra = self.blocks.len().saturating_sub(MAX_BLOCKS);
        self.blocks.drain(..extra);
        self.dropped += extra as u64;
    }

    /// Fold a chunk in. One that does not continue this log is left out:
    /// it answers a read that was already answered.
    pub fn apply(&mut self, chunk: LogChunk) {
        if chunk.from == 0 {
            *self = RunLog {
                file: chunk.file,
                cut: chunk.cut,
                ..RunLog::default()
            };
        } else if chunk.file != self.file || chunk.from != self.next {
            return;
        }
        self.next = chunk.next;
        for line in &chunk.lines {
            self.push(line);
        }
    }

    pub(crate) fn push(&mut self, line: &str) {
        match event(line) {
            Some(event) => self.push_event(&event),
            None => self.push_plain(&strip_ansi(line)),
        }
        self.trim();
    }

    fn push_plain(&mut self, line: &str) {
        let line = line.trim_end();
        if line.trim().is_empty() {
            return;
        }
        if let Some(path) = line.strip_prefix("worktree /") {
            self.worktree = Some(format!("/{}", path.trim()));
        }
        let text = clip(&redact(line.trim_start_matches("# ")));
        match self.blocks.last_mut() {
            Some(block) if block.kind == Kind::Note => {
                block.lines.push(text);
                keep_newest(&mut block.lines);
            }
            _ => self.blocks.push(Block {
                kind: Kind::Note,
                title: "issue agent".into(),
                lines: vec![text],
            }),
        }
    }

    fn push_event(&mut self, event: &Value) {
        if let Some(ms) = event.get("timestamp").and_then(Value::as_u64) {
            self.last_event = Some(ms / 1000);
        }
        let Some(part) = event.get("part") else {
            // Other agents' events have no parts; an error still matters.
            if let Some(error) = event.get("error") {
                let text = error
                    .as_str()
                    .or_else(|| error.get("message")?.as_str())
                    .map_or_else(|| error.to_string(), str::to_string);
                self.push_error(&text);
            }
            return;
        };
        match part.get("type").and_then(Value::as_str) {
            Some("text") => {
                let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                if !text.trim().is_empty() {
                    let lines = if self.whole_replies {
                        let text = redact(&strip_ansi(text));
                        text.trim_end().lines().map(str::to_string).collect()
                    } else {
                        self.body(text)
                    };
                    self.blocks.push(Block {
                        kind: Kind::Said,
                        title: "agent".into(),
                        lines,
                    });
                }
            }
            Some("tool") => {
                let block = self.tool(part);
                self.blocks.push(block);
            }
            Some("step-finish") => {
                let count = |at: &str| part.pointer(at).and_then(Value::as_u64);
                if let Some(input) = count("/tokens/input") {
                    self.context = Some(input + count("/tokens/cache/read").unwrap_or(0));
                }
            }
            _ => {}
        }
    }

    fn tool(&self, part: &Value) -> Block {
        let text = |at: &str| part.pointer(at).and_then(Value::as_str);
        let tool = text("/tool").unwrap_or("tool");
        let subject = ["command", "path", "filePath", "pattern", "code", "url"]
            .iter()
            .find_map(|key| text(&format!("/state/input/{key}")))
            .unwrap_or("");
        let subject = self.shorten(subject);
        // `cd <worktree> && …` says nothing the Inspector does not.
        let subject = match subject.strip_prefix("cd . && ") {
            Some(command) => command,
            None => &subject,
        };
        let subject = redact(subject);
        let subject = clip(subject.trim().lines().next().unwrap_or(""));
        let title = match (tool, subject.is_empty()) {
            (_, true) => tool.to_string(),
            ("shell" | "bash", false) => subject,
            (_, false) => format!("{tool} {subject}"),
        };
        let failed = text("/state/status") == Some("error");
        let exit = part
            .pointer("/state/metadata/metadata/exit")
            .or_else(|| part.pointer("/state/metadata/exit"))
            .and_then(Value::as_i64);
        let time = |at: &str| part.pointer(at).and_then(Value::as_f64);
        let seconds = time("/state/time/start")
            .zip(time("/state/time/end"))
            .map(|(start, end)| ((end - start) / 1000.0).max(0.0));
        let output = text("/state/output")
            .or_else(|| text("/state/error"))
            .unwrap_or("");
        Block {
            kind: Kind::Ran {
                failed: failed || exit.is_some_and(|code| code != 0),
                exit,
                seconds,
            },
            title,
            lines: self.body(output),
        }
    }

    /// Text as kept lines: secrets out, paths short, the newest lines only.
    fn body(&self, text: &str) -> Vec<String> {
        let text = redact(&self.shorten(&strip_ansi(text)));
        let mut lines: Vec<String> = text.trim_end().lines().map(clip).collect();
        keep_newest(&mut lines);
        lines
    }

    fn shorten(&self, text: &str) -> String {
        let Some(root) = &self.worktree else {
            return text.to_string();
        };
        let mut parts = text.split(root.as_str());
        let mut out = parts.next().unwrap_or("").to_string();
        for part in parts {
            match part.chars().next() {
                Some('/') => out.push_str(&part[1..]),
                // A longer name that only starts like the worktree's.
                Some(c) if c == '-' || c.is_alphanumeric() => {
                    out.push_str(root);
                    out.push_str(part);
                }
                _ => {
                    out.push('.');
                    out.push_str(part);
                }
            }
        }
        out
    }

    /// Whether the log is moving, for the Inspector's "Stream" row.
    pub fn stream(&self, now: u64, live: bool) -> Option<String> {
        let age = now.saturating_sub(self.last_event?);
        let word = match (live, age > QUIET_SECONDS) {
            (false, _) => "ended",
            (true, true) => "quiet",
            (true, false) => "healthy",
        };
        Some(format!("{word} · {} ago", ago(age)))
    }
}

/// `12s`, `4m`, `3h`, `2d`.
pub(crate) fn ago(seconds: u64) -> String {
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m", seconds / 60),
        3600..=86_399 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86_400),
    }
}

/// `950`, `13.9k`, `1.2M`, `3.0B`: one decimal, rounded half up in whole
/// numbers. The dashboard's `compactCount` (`spiral-cli/src/page.rs`) is
/// the same rule.
pub fn compact_count(count: u64) -> String {
    if count < 1000 {
        return count.to_string();
    }
    // Tenths of a unit, `step` being a tenth of it.
    let tenths = |step: u64| count / step + u64::from(count % step >= step / 2);
    // A count that rounds to `1000.0` of a unit reads as the next one.
    let (tenths, suffix) = [(100, 'k'), (100_000, 'M')]
        .into_iter()
        .map(|(step, suffix)| (tenths(step), suffix))
        .find(|(tenths, _)| *tenths < 10_000)
        .unwrap_or_else(|| (tenths(100_000_000), 'B'));
    format!("{}.{}{suffix}", tenths / 10, tenths % 10)
}

/// How a run of the agent's words reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Emphasis {
    /// Just words.
    Plain,
    /// `**words**`.
    Bold,
    /// `` `words` ``, as the lines of a fenced block are read too.
    Code,
}

/// One line of what the agent said in Markdown: its runs, and whether the
/// line sits in a fenced block.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReplyLine {
    pub runs: Vec<(Emphasis, String)>,
    pub code: bool,
}

/// A reply said in Markdown, as lines to paint ([`Card::markdown`]): its
/// bold, its inline code, its list markers and its fenced blocks are read,
/// and plain text comes through as it came, to paint as it always did.
pub fn reply_markdown(lines: &[String]) -> Vec<ReplyLine> {
    let mut said = Vec::with_capacity(lines.len());
    let mut fenced = false;
    for line in lines {
        if line.trim_start().starts_with("```") {
            // A fence is how the lines it holds are drawn, not a word of them.
            fenced = !fenced;
            continue;
        }
        if fenced {
            said.push(ReplyLine {
                runs: vec![(Emphasis::Code, line.clone())],
                code: true,
            });
        } else {
            said.push(ReplyLine {
                runs: inline(&bullet(line)),
                code: false,
            });
        }
    }
    said
}

/// `-`, `*` and `+` at the front read as the bullet the frames draw.
fn bullet(line: &str) -> String {
    match line.strip_prefix(['-', '*', '+']) {
        Some(rest) if rest.starts_with(' ') => format!("•{rest}"),
        _ => line.to_string(),
    }
}

/// Read `**bold**` and `` `code` ``. A marker that opens nothing, or one
/// with nothing inside, stays a word of its own; no word is lost.
fn inline(text: &str) -> Vec<(Emphasis, String)> {
    fn said(runs: &mut Vec<(Emphasis, String)>, how: Emphasis, words: &str) {
        if !words.is_empty() {
            runs.push((how, words.to_string()));
        }
    }
    let mut runs = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let Some(at) = rest.find(['`', '*']) else {
            said(&mut runs, Emphasis::Plain, rest);
            break;
        };
        said(&mut runs, Emphasis::Plain, &rest[..at]);
        rest = &rest[at..];
        let pair = match rest.strip_prefix("**") {
            Some(bold) => bold.find("**").map(|end| (Emphasis::Bold, end, bold)),
            None => match rest.strip_prefix('`') {
                Some(code) => code.find('`').map(|end| (Emphasis::Code, end, code)),
                None => None,
            },
        };
        match pair {
            // The words between the marker and its pair are one run.
            Some((how, end, inside)) if end > 0 => {
                said(&mut runs, how, &inside[..end]);
                let closed = waits_len(how);
                rest = &inside[end + closed..];
            }
            // A marker with no pair, or nothing inside: the sign itself
            // is a word, and the rest may still pair.
            _ => {
                said(&mut runs, Emphasis::Plain, &rest[..1]);
                rest = &rest[1..];
            }
        }
    }
    runs
}

/// How many signs its opener keeps: `**` waits for `**`, `` ` `` for `` ` ``.
fn waits_len(how: Emphasis) -> usize {
    if matches!(how, Emphasis::Bold) {
        2
    } else {
        1
    }
}

/// Every kept block as a card. While the run is live its newest card is
/// the one that moves.
pub fn cards(log: &RunLog, live: Option<&str>) -> Vec<Card> {
    let last = log.blocks.len().saturating_sub(1);
    log.blocks
        .iter()
        .enumerate()
        .map(|(at, block)| card(block, live.filter(|_| at == last)))
        .collect()
}

/// The newest thing the run did, for the Inspector: its last lines only.
pub fn latest(log: &RunLog, live: Option<&str>) -> Option<Card> {
    const SHOWN: usize = 3;
    let block = log
        .blocks
        .iter()
        .rev()
        .find(|block| matches!(block.kind, Kind::Ran { .. }))
        .or(log.blocks.last())?;
    let mut card = card(block, live);
    card.lines.retain(|(_, line)| !line.trim().is_empty());
    card.lines.drain(..card.lines.len().saturating_sub(SHOWN));
    for (_, line) in &mut card.lines {
        *line = line.trim_start().to_string();
    }
    Some(card)
}

fn card(block: &Block, live: Option<&str>) -> Card {
    let (tone, mut meta) = match &block.kind {
        Kind::Said | Kind::Asked => (Tone::Plain, String::new()),
        Kind::Note => (Tone::Muted, String::new()),
        Kind::Ran {
            failed,
            exit,
            seconds,
        } => {
            let mut meta: Vec<String> = Vec::new();
            meta.extend(seconds.map(|s| format!("{s:.1}s")));
            match exit {
                Some(code) => meta.push(format!("exit {code}")),
                None if *failed => meta.push("failed".into()),
                None => {}
            }
            let tone = if *failed { Tone::Bad } else { Tone::Good };
            (tone, meta.join(" · "))
        }
    };
    if let Some(elapsed) = live {
        if !meta.is_empty() {
            meta.push_str(" · ");
        }
        meta.push_str(elapsed);
    }
    let line_tone = if block.kind == Kind::Note {
        Tone::Muted
    } else {
        Tone::Plain
    };
    Card {
        title: block.title.clone(),
        meta,
        tone: if live.is_some() { Tone::Live } else { tone },
        markdown: matches!(block.kind, Kind::Said),
        lines: block
            .lines
            .iter()
            .map(|line| (line_tone, line.clone()))
            .collect(),
    }
}

fn keep_newest(lines: &mut Vec<String>) {
    let extra = lines.len().saturating_sub(MAX_LINES);
    if extra > 0 {
        // One line of the budget says how much is missing.
        lines.drain(..=extra);
        lines.insert(0, "… earlier lines not shown".into());
    }
}

pub(crate) fn clip(line: &str) -> String {
    let line = line.replace('\t', "    ");
    match line.char_indices().nth(MAX_LINE_CHARS) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line,
    }
}

/// Drop terminal color codes and other escape sequences.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            if c == '\n' || c == '\t' || !c.is_control() {
                out.push(c);
            }
            continue;
        }
        if chars.next() == Some('[') {
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn chunk(from: u64, next: u64, lines: &[String]) -> LogChunk {
        LogChunk {
            file: "run.log".into(),
            from,
            next,
            cut: false,
            lines: lines.to_vec(),
        }
    }

    fn shell(command: &str, output: &str, exit: i64) -> String {
        json!({"type": "tool_use", "timestamp": 5000, "part": {"type": "tool", "tool": "shell",
            "state": {"status": "completed", "input": {"command": command}, "output": output,
                "metadata": {"metadata": {"exit": exit}}, "time": {"start": 1000, "end": 3400}}}})
        .to_string()
    }

    #[test]
    fn a_log_becomes_blocks() {
        let mut log = RunLog::default();
        log.apply(chunk(
            0,
            10,
            &[
                "# run 7 repo o/r issue #3 model x/qwen4".into(),
                "\u{1b}[90mworktree /w/issue-3-1\u{1b}[0m".into(),
                json!({"part": {"type": "text", "text": "Looking."}}).to_string(),
                shell(
                    "cd /w/issue-3-1 && cargo test",
                    "in /w/issue-3-1/src not /w/issue-3-1-2/src\nok",
                    0,
                ),
                json!({"part": {"type": "step-finish",
                    "tokens": {"input": 900, "cache": {"read": 13_000}}}})
                .to_string(),
            ],
        ));
        assert_eq!(log.worktree.as_deref(), Some("/w/issue-3-1"));
        assert_eq!(log.context.map(compact_count).as_deref(), Some("13.9k"));
        let cards = cards(&log, None);
        let titles: Vec<&str> = cards.iter().map(|card| card.title.as_str()).collect();
        assert_eq!(titles, ["issue agent", "agent", "cargo test"]);
        assert_eq!(cards[2].meta, "2.4s · exit 0");
        assert_eq!(cards[2].tone, Tone::Good);
        assert_eq!(cards[2].lines[0].1, "in src not /w/issue-3-1-2/src");
        assert_eq!(log.stream(12, true).as_deref(), Some("healthy · 7s ago"));
        assert_eq!(log.stream(3605, false).as_deref(), Some("ended · 1h ago"));
    }

    #[test]
    fn a_failed_command_and_the_live_card_say_so() {
        let mut log = RunLog::default();
        log.apply(chunk(0, 5, &[shell("make", "boom", 2)]));
        assert_eq!(cards(&log, None)[0].tone, Tone::Bad);
        let live = latest(&log, Some("building · 03:12"));
        assert_eq!(live.as_ref().map(|card| card.tone), Some(Tone::Live));
        assert_eq!(
            live.map(|card| card.meta).as_deref(),
            Some("2.4s · exit 2 · building · 03:12")
        );
    }

    #[test]
    fn a_repeated_or_foreign_chunk_changes_nothing() {
        let mut log = RunLog::default();
        log.apply(chunk(0, 5, &[shell("a", "", 0)]));
        log.apply(chunk(5, 9, &[shell("b", "", 0)]));
        let before = log.clone();
        log.apply(chunk(5, 9, &[shell("b", "", 0)]));
        log.apply(LogChunk {
            file: "other.log".into(),
            ..chunk(9, 12, &[shell("c", "", 0)])
        });
        assert_eq!(log, before);
        assert_eq!(cards(&log, None).len(), 2);
    }

    #[test]
    fn long_logs_keep_the_newest_and_secrets_stay_out() {
        let mut log = RunLog::default();
        let many: Vec<String> = (0..MAX_BLOCKS + 3)
            .map(|n| shell(&format!("run {n}"), "", 0))
            .collect();
        log.apply(chunk(0, 5, &many));
        assert_eq!(log.dropped, 3);
        assert_eq!(cards(&log, None)[0].title, "run 3");

        let token = format!("ghp_{}", "a1B2".repeat(9));
        let long = "line\n".repeat(100) + &token;
        let command = shell(&format!("echo {token}"), &long, 0);
        log.apply(chunk(0, 5, &[command, format!("cut off {token}")]));
        let cards = cards(&log, None);
        assert_eq!(cards[0].lines.len(), MAX_LINES);
        assert!(!format!("{cards:?}").contains(&token));
    }

    fn said_line(text: &str) -> Card {
        let mut log = RunLog::default();
        log.apply(chunk(
            0,
            1,
            &[json!({"part": {"type": "text", "text": text}}).to_string()],
        ));
        cards(&log, None)[0].clone()
    }

    #[test]
    fn the_agents_words_say_they_are_markdown() {
        assert!(said_line("Done.").markdown);
        let mut log = RunLog::default();
        log.apply(chunk(0, 1, &[shell("make", "No rule", 2)]));
        assert!(!cards(&log, None)[0].markdown);
    }

    #[test]
    fn a_replys_bold_and_code_are_read() {
        let reply = reply_markdown(&["Done. **Bold** and `code`.".to_string()]);
        assert_eq!(
            reply,
            [ReplyLine {
                runs: vec![
                    (Emphasis::Plain, "Done. ".into()),
                    (Emphasis::Bold, "Bold".into()),
                    (Emphasis::Plain, " and ".into()),
                    (Emphasis::Code, "code".into()),
                    (Emphasis::Plain, ".".into()),
                ],
                code: false,
            }]
        );
    }

    #[test]
    fn a_replys_lists_and_fences_are_read() {
        let reply = reply_markdown(&[
            "- first".into(),
            "* second".into(),
            "2. third".into(),
            "```rust".into(),
            "let x = 1;".into(),
            "```".into(),
        ]);
        assert_eq!(reply[0].runs, [(Emphasis::Plain, "• first".to_string())]);
        assert_eq!(reply[1].runs, [(Emphasis::Plain, "• second".to_string())]);
        assert_eq!(reply[2].runs, [(Emphasis::Plain, "2. third".to_string())]);
        // The fences are how the block is drawn; its lines are not words.
        assert_eq!(reply.len(), 4);
        assert_eq!(
            reply[3],
            ReplyLine {
                runs: vec![(Emphasis::Code, "let x = 1;".into())],
                code: true,
            }
        );
    }

    #[test]
    fn a_marker_that_opens_nothing_is_just_a_word() {
        let one = |text: &str| {
            reply_markdown(&[text.to_string()])[0]
                .runs
                .iter()
                .map(|(_, words)| words.clone())
                .collect::<Vec<_>>()
                .join("")
        };
        for said in [
            "a ** b", "a ` b", "a `` b", "2 * 3", "a *b*", "**", "``", "**a*", "x ****y",
        ] {
            assert_eq!(one(said), said, "{said} comes through as it came");
        }
    }
}
