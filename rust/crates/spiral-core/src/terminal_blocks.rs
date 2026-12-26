//! The commands run in the window's terminal, one block each: what was
//! typed, what it printed and how it ended.
//!
//! Pure: the shell runs the command and hands its lines back.

use crate::run_log::{Card, Tone};

/// How much of one command's output is kept, and how many blocks.
const LINES: usize = 2_000;
const BLOCKS: usize = 200;
/// Starts the line in which the shell says how a command ended and where.
const ENDED: char = '\u{1e}';

#[derive(Debug, Clone, PartialEq)]
struct Block {
    command: String,
    branch: Option<String>,
    lines: Vec<String>,
    /// Lines that left at the front.
    cut: usize,
    /// When it started, in milliseconds.
    started: u64,
    end: Option<End>,
}

#[derive(Debug, Clone, PartialEq)]
struct End {
    milliseconds: u64,
    how: How,
}

#[derive(Debug, Clone, PartialEq)]
enum How {
    Exit(i32),
    Stopped,
    /// It never ran, or was lost.
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct TerminalBlocks {
    blocks: Vec<Block>,
    /// Blocks that left at the front.
    dropped: u64,
    /// The folder the next command runs in, once a command has moved it.
    folder: Option<String>,
    /// Counts the commands, so a stopped one's late lines are told apart.
    turn: u64,
}

/// The shell script around one command. The command is `$1`, so none of its
/// words are read as part of the script. The last line tells the exit code
/// and the folder, which the next command starts in.
pub const SCRIPT: &str = "exec 2>&1\n\
     trap 'code=$?; printf \"\\n\\036%s\\036%s\\n\" \"$code\" \"$PWD\"' EXIT\n\
     eval \"$1\"";

impl TerminalBlocks {
    pub fn running(&self) -> bool {
        self.blocks.last().is_some_and(|block| block.end.is_none())
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    pub fn folder(&self) -> Option<&str> {
        self.folder.as_deref()
    }

    /// Start a command. `None` while one runs, or when there is none.
    pub fn start(&mut self, command: &str, branch: Option<String>, now: u64) -> Option<u64> {
        let command = command.trim();
        if self.running() || command.is_empty() {
            return None;
        }
        if self.blocks.len() == BLOCKS {
            self.blocks.remove(0);
            self.dropped += 1;
        }
        self.blocks.push(Block {
            command: command.to_string(),
            branch,
            lines: Vec::new(),
            cut: 0,
            started: now,
            end: None,
        });
        self.turn += 1;
        Some(self.turn)
    }

    fn open(&mut self, turn: u64) -> Option<&mut Block> {
        if turn != self.turn {
            return None;
        }
        self.blocks.last_mut().filter(|block| block.end.is_none())
    }

    /// Take in what the command of `turn` printed.
    pub fn hear(&mut self, turn: u64, lines: &[String], now: u64) {
        let mut folder = None;
        let Some(block) = self.open(turn) else {
            return;
        };
        for line in lines {
            if let Some((code, at)) = line
                .strip_prefix(ENDED)
                .and_then(|rest| rest.split_once(ENDED))
            {
                // The script starts this line afresh, which leaves an empty
                // one behind output that ended its own.
                if block.lines.last().is_some_and(String::is_empty) {
                    block.lines.pop();
                }
                block.end = Some(End {
                    milliseconds: now.saturating_sub(block.started),
                    how: How::Exit(code.parse().unwrap_or(-1)),
                });
                folder = Some(at.to_string());
                break;
            }
            block.lines.push(plain(line));
        }
        let extra = block.lines.len().saturating_sub(LINES);
        block.lines.drain(..extra);
        block.cut += extra;
        self.folder = folder.or(self.folder.take());
    }

    /// The command's process is gone. It counts only when the command has
    /// not said itself how it ended.
    pub fn end(&mut self, turn: u64, result: Result<(), String>, now: u64) {
        if let Some(block) = self.open(turn) {
            block.end = Some(End {
                milliseconds: now.saturating_sub(block.started),
                how: match result {
                    Ok(()) => How::Exit(0),
                    Err(reason) => How::Failed(reason),
                },
            });
        }
    }

    pub fn stop(&mut self, now: u64) {
        if let Some(block) = self.open(self.turn) {
            block.end = Some(End {
                milliseconds: now.saturating_sub(block.started),
                how: How::Stopped,
            });
        }
    }

    /// Forget every block that ended.
    pub fn clear(&mut self) {
        let before = self.blocks.len();
        self.blocks.retain(|block| block.end.is_none());
        self.dropped += (before - self.blocks.len()) as u64;
    }

    /// The newest block's command and output.
    pub fn latest(&self) -> Option<(&str, String)> {
        let block = self.blocks.last()?;
        Some((&block.command, block.lines.join("\n")))
    }

    pub fn cards(&self, now: u64) -> Vec<Card> {
        self.blocks.iter().map(|block| block.card(now)).collect()
    }
}

impl Block {
    fn card(&self, now: u64) -> Card {
        let mut lines: Vec<(Tone, String)> = Vec::new();
        if self.cut > 0 {
            lines.push((Tone::Muted, format!("… {} earlier lines", self.cut)));
        }
        lines.extend(self.lines.iter().map(|line| (Tone::Plain, line.clone())));
        let (tone, mut meta) = match &self.end {
            None => {
                let time = crate::desk::duration(now.saturating_sub(self.started) / 1000);
                (Tone::Live, format!("⚡ running · {time}"))
            }
            Some(end) => {
                let time = took(end.milliseconds);
                match &end.how {
                    How::Exit(0) => (Tone::Good, format!("{time} · exit 0")),
                    How::Exit(code) => (Tone::Bad, format!("{time} · exit {code}")),
                    How::Stopped => (Tone::Muted, format!("{time} · stopped")),
                    How::Failed(reason) => {
                        lines.push((Tone::Bad, reason.clone()));
                        (Tone::Bad, "did not run".to_string())
                    }
                }
            }
        };
        if let Some(branch) = self.branch.as_ref().filter(|_| self.end.is_some()) {
            meta.push_str(&format!(" · ⎇ {branch}"));
        }
        Card {
            title: self.command.clone(),
            meta,
            tone,
            lines,
            markdown: false,
        }
    }
}

/// `2.4s` under a minute, `03:12` above it.
fn took(milliseconds: u64) -> String {
    if milliseconds < 60_000 {
        format!("{:.1}s", milliseconds as f64 / 1000.0)
    } else {
        crate::desk::duration(milliseconds / 1000)
    }
}

/// A line without the codes that color it or move the cursor. Of a line
/// written over itself, the last writing counts.
fn plain(line: &str) -> String {
    let line = line.trim_end_matches('\r');
    let line = line.rsplit('\r').next().unwrap_or(line);
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // A control sequence ends at its first letter.
                Some('[') => while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
                // A title ends at a bell or an escape.
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' {
                            break;
                        }
                        if c == '\u{1b}' {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &[&str]) -> Vec<String> {
        text.iter().map(|line| line.to_string()).collect()
    }

    #[test]
    fn a_command_ends_with_its_code_and_moves_the_folder() {
        let mut blocks = TerminalBlocks::default();
        assert_eq!(blocks.start("  ", None, 0), None);
        let turn = blocks.start(" cd src && ls ", Some("master".into()), 1_000);
        assert_eq!(turn, Some(1));
        assert_eq!(blocks.start("ls", None, 1_000), None, "one at a time");
        blocks.hear(1, &lines(&["main.rs", ""]), 2_000);
        assert_eq!(blocks.cards(4_000)[0].meta, "⚡ running · 00:03");
        blocks.hear(1, &lines(&["\u{1e}0\u{1e}/work/src"]), 3_400);
        blocks.end(1, Err("late".into()), 9_000);
        let card = &blocks.cards(9_000)[0];
        assert_eq!(card.title, "cd src && ls");
        assert_eq!(card.meta, "2.4s · exit 0 · ⎇ master");
        assert_eq!(card.tone, Tone::Good);
        assert_eq!(card.lines, [(Tone::Plain, "main.rs".to_string())]);
        assert_eq!(blocks.folder(), Some("/work/src"));
    }

    #[test]
    fn a_failure_a_stop_and_a_lost_command_say_so() {
        let mut blocks = TerminalBlocks::default();
        blocks.start("false", None, 0);
        blocks.hear(1, &lines(&["", "\u{1e}1\u{1e}/work"]), 100);
        blocks.start("sleep 60", None, 0);
        blocks.stop(61_000);
        blocks.hear(2, &lines(&["too late"]), 62_000);
        blocks.start("gone", None, 0);
        blocks.end(3, Err("no shell".into()), 0);
        let cards = blocks.cards(0);
        let said: Vec<_> = cards
            .iter()
            .map(|card| (card.tone, card.meta.as_str(), card.lines.len()))
            .collect();
        assert_eq!(
            said,
            [
                (Tone::Bad, "0.1s · exit 1", 0),
                (Tone::Muted, "01:01 · stopped", 0),
                (Tone::Bad, "did not run", 1),
            ]
        );
        blocks.clear();
        assert!(blocks.is_empty());
        assert_eq!(blocks.dropped(), 3);
    }

    #[test]
    fn colors_and_overwritten_text_do_not_show() {
        assert_eq!(plain("\u{1b}[1;32mok\u{1b}[0m\tdone\r"), "ok    done");
        assert_eq!(plain("10%\r100%"), "100%");
        assert_eq!(plain("\u{1b}]0;title\u{7}text"), "text");
    }

    #[test]
    fn long_output_keeps_its_end() {
        let mut blocks = TerminalBlocks::default();
        blocks.start("yes", None, 0);
        blocks.hear(1, &vec!["y".to_string(); LINES + 5], 0);
        let card = &blocks.cards(0)[0];
        assert_eq!(card.lines.len(), LINES + 1);
        assert_eq!(card.lines[0].1, "… 5 earlier lines");
    }
}
