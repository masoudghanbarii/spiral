//! The commands run in the window's terminal, one block each: what was
//! typed, what it printed and how it ended.
//!
//! Pure: the shell runs the command and hands its lines back.

use serde::{Deserialize, Serialize};

use crate::redact::redact;
use crate::run_log::{Card, Tone};

/// How much of one command's output is kept, and how many blocks.
const LINES: usize = 2_000;
const BLOCKS: usize = 200;
/// Starts the line in which the shell says how a command ended and where.
const ENDED: char = '\u{1e}';

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Block {
    command: String,
    branch: Option<String>,
    lines: Vec<String>,
    /// Lines that left at the front.
    cut: usize,
    /// When it started, in milliseconds.
    started: u64,
    end: Option<End>,
    /// The person marked it, to come back to.
    bookmarked: bool,
}

/// Where a search found its words: a block, as a place in
/// [`TerminalBlocks::cards`], and the line of its card. `None` is the command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hit {
    pub block: usize,
    pub line: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct End {
    milliseconds: u64,
    how: How,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum How {
    Exit(i32),
    Stopped,
    /// It never ran, or was lost.
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminalBlocks {
    blocks: Vec<Block>,
    /// Blocks that left at the front.
    dropped: u64,
    /// The folder the next command runs in, once a command has moved it.
    folder: Option<String>,
    /// Counts the commands, so a stopped one's late lines are told apart.
    turn: u64,
    /// The selected blocks, first and last, counted from the first ever run.
    picked: Option<(u64, u64)>,
    /// The name the person gave this Terminal.
    name: Option<String>,
}

/// The shell script around one command. The command is `$1`, so none of its
/// words are read as part of the script. The last line tells the exit code
/// and the folder, which the next command starts in.
pub const SCRIPT: &str = "exec 2>&1\n\
     trap 'code=$?; printf \"\\n\\036%s\\036%s\\n\" \"$code\" \"$PWD\"' EXIT\n\
     eval \"$1\"";

impl TerminalBlocks {
    /// What goes to disk: keys and tokens are struck out.
    pub fn for_disk(&self) -> Self {
        let mut kept = self.clone();
        kept.picked = None;
        for block in &mut kept.blocks {
            block.command = redact(&block.command);
            for line in &mut block.lines {
                *line = redact(line);
            }
        }
        kept
    }

    /// Make blocks read from disk ready to go on: a command that was still
    /// running ended with the app, and a folder that is gone (`there` says)
    /// is not where the next one runs.
    pub fn restored(&mut self, there: impl Fn(&str) -> bool) {
        self.picked = None;
        self.folder = self.folder.take().filter(|folder| there(folder));
        if let Some(block) = self.blocks.last_mut().filter(|block| block.end.is_none()) {
            block.end = Some(End {
                milliseconds: 0,
                how: How::Stopped,
            });
        }
    }

    /// Put the blocks of `newer`, run after these, behind them.
    pub fn followed_by(&mut self, newer: TerminalBlocks) {
        self.blocks.extend(newer.blocks);
        let over = self.blocks.len().saturating_sub(BLOCKS);
        self.blocks.drain(..over);
        self.dropped += newer.dropped + over as u64;
        self.turn += newer.turn;
        self.picked = None;
        self.folder = newer.folder.or(self.folder.take());
        self.name = newer.name.or(self.name.take());
    }

    pub fn running(&self) -> bool {
        self.blocks.last().is_some_and(|block| block.end.is_none())
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Run the next command where a new Terminal would.
    pub fn forget_folder(&mut self) {
        self.folder = None;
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
            bookmarked: false,
        });
        self.turn += 1;
        // What is asked about next is the new command.
        self.picked = None;
        Some(self.turn)
    }

    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub fn rename(&mut self, name: &str) {
        let name = name.trim();
        self.name = (!name.is_empty()).then(|| name.to_string());
    }

    /// The selected blocks, as places in [`Self::cards`].
    pub fn picked(&self) -> Option<std::ops::RangeInclusive<usize>> {
        let (first, last) = self.picked?;
        let end = self.dropped + self.blocks.len() as u64;
        if last < self.dropped || first >= end {
            return None;
        }
        let at = |one: u64| (one.max(self.dropped) - self.dropped) as usize;
        Some(at(first)..=at(last.min(end - 1)))
    }

    /// Select the block before or after the selection; with none selected,
    /// the newest. Stops at both ends. `false` when there is no block.
    pub fn pick_step(&mut self, back: bool) -> bool {
        let Some(newest) = self.blocks.len().checked_sub(1) else {
            return false;
        };
        let at = match self.picked() {
            None => newest,
            Some(picked) if back => picked.start().saturating_sub(1),
            Some(picked) => (picked.end() + 1).min(newest),
        };
        let at = self.dropped + at as u64;
        self.picked = Some((at, at));
        true
    }

    /// A click on the block at `at` in [`Self::cards`]: it alone is
    /// selected, and a second click lets it go.
    pub fn pick(&mut self, at: usize) {
        if at >= self.blocks.len() {
            return;
        }
        let at = self.dropped + at as u64;
        self.picked = (self.picked != Some((at, at))).then_some((at, at));
    }

    /// Select every block. `false` when there is none.
    pub fn pick_all(&mut self) -> bool {
        let end = self.dropped + self.blocks.len() as u64;
        self.picked = (!self.blocks.is_empty()).then(|| (self.dropped, end - 1));
        self.picked.is_some()
    }

    /// `false` when nothing was selected.
    pub fn unpick(&mut self) -> bool {
        self.picked.take().is_some()
    }

    /// The command and the output of each selected block, oldest first.
    pub fn picked_text(&self) -> Vec<(&str, String)> {
        self.picked().map_or_else(Vec::new, |picked| {
            self.blocks[picked]
                .iter()
                .map(|block| (block.command.as_str(), block.lines.join("\n")))
                .collect()
        })
    }

    /// Mark the selected blocks, or take the mark off when all have it.
    /// `None` with nothing selected; else whether they are marked now.
    pub fn toggle_bookmark(&mut self) -> Option<bool> {
        let picked = self.picked()?;
        let blocks = self.blocks.get_mut(picked)?;
        let mark = !blocks.iter().all(|block| block.bookmarked);
        for block in blocks {
            block.bookmarked = mark;
        }
        Some(mark)
    }

    /// Select the marked block before or after the selection, around the
    /// ends. `false` when none is marked.
    pub fn pick_bookmark(&mut self, back: bool) -> bool {
        let marked: Vec<usize> = (0..self.blocks.len())
            .filter(|at| self.blocks[*at].bookmarked)
            .collect();
        let picked = self.picked();
        let next = match back {
            true => marked
                .iter()
                .rev()
                .find(|at| picked.as_ref().is_none_or(|picked| *at < picked.start()))
                .or(marked.last()),
            false => marked
                .iter()
                .find(|at| picked.as_ref().is_none_or(|picked| *at > picked.end()))
                .or(marked.first()),
        };
        let Some(&at) = next else {
            return false;
        };
        let at = self.dropped + at as u64;
        self.picked = Some((at, at));
        true
    }

    /// The commands and lines that hold `words`, whatever their case, oldest
    /// first: in every block, or `within` the places given.
    pub fn find(&self, words: &str, within: Option<std::ops::RangeInclusive<usize>>) -> Vec<Hit> {
        let words = words.to_lowercase();
        if words.is_empty() {
            return Vec::new();
        }
        let holds = |line: &str| line.to_lowercase().contains(&words);
        let mut hits = Vec::new();
        for (block, one) in self.blocks.iter().enumerate() {
            if within.as_ref().is_some_and(|all| !all.contains(&block)) {
                continue;
            }
            if holds(&one.command) {
                hits.push(Hit { block, line: None });
            }
            // The card counts the lines that left as its first.
            let first = usize::from(one.cut > 0);
            for (at, line) in one.lines.iter().enumerate() {
                if holds(line) {
                    let line = Some(first + at);
                    hits.push(Hit { block, line });
                }
            }
        }
        hits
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
        self.picked = None;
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
        if self.bookmarked {
            meta.insert_str(0, "★ bookmarked · ");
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
    fn blocks_are_selected_one_by_one_or_all() {
        let mut blocks = TerminalBlocks::default();
        assert!(!blocks.pick_step(true) && !blocks.pick_all());
        for (turn, line) in (1..).zip(["a", "b", "c"]) {
            blocks.start(line, None, 0);
            blocks.end(turn, Ok(()), 0);
        }
        assert_eq!(blocks.picked(), None);
        assert!(blocks.pick_step(true));
        assert_eq!(blocks.picked(), Some(2..=2), "the newest first");
        blocks.pick_step(true);
        blocks.pick_step(true);
        blocks.pick_step(true);
        assert_eq!(blocks.picked(), Some(0..=0), "it stops at the oldest");
        blocks.pick_step(false);
        assert_eq!(blocks.picked_text(), [("b", String::new())]);
        assert!(blocks.pick_all());
        assert_eq!(blocks.picked(), Some(0..=2));
        assert!(blocks.unpick() && !blocks.unpick());
        blocks.pick_all();
        blocks.start("d", None, 0);
        assert_eq!(
            blocks.picked(),
            None,
            "a new command is what is asked about"
        );
        blocks.pick_all();
        blocks.clear();
        assert_eq!(blocks.picked(), None);
        blocks.rename("  build ");
        assert_eq!(blocks.name(), Some("build"));
        blocks.rename("");
        assert_eq!(blocks.name(), None);
    }

    #[test]
    fn a_marked_block_is_shown_and_gone_back_to() {
        let mut blocks = TerminalBlocks::default();
        for (turn, line) in (1..).zip(["a", "b", "c"]) {
            blocks.start(line, None, 0);
            blocks.end(turn, Ok(()), 0);
        }
        assert_eq!(blocks.toggle_bookmark(), None, "nothing is selected");
        assert!(!blocks.pick_bookmark(true), "nothing is marked");
        blocks.pick_step(true);
        assert_eq!(blocks.toggle_bookmark(), Some(true));
        assert!(blocks.cards(0)[2].meta.starts_with("★ bookmarked · "));
        blocks.pick_step(true);
        blocks.pick_step(true);
        assert_eq!(blocks.toggle_bookmark(), Some(true));
        assert!(blocks.pick_bookmark(false));
        assert_eq!(blocks.picked(), Some(2..=2));
        assert!(blocks.pick_bookmark(false), "around the end");
        assert_eq!(blocks.picked(), Some(0..=0));
        assert!(blocks.pick_bookmark(true));
        assert_eq!(blocks.picked(), Some(2..=2));
        assert_eq!(blocks.toggle_bookmark(), Some(false));
        assert!(!blocks.cards(0)[2].meta.contains('★'));
    }

    #[test]
    fn a_search_finds_commands_and_lines_in_all_blocks_or_some() {
        let mut blocks = TerminalBlocks::default();
        blocks.start("echo Needle", None, 0);
        blocks.hear(1, &lines(&["a needle", "hay"]), 0);
        blocks.end(1, Ok(()), 0);
        blocks.start("yes", None, 0);
        blocks.hear(2, &vec!["needle".to_string(); LINES + 1], 0);
        let hit = |block, line| Hit { block, line };
        assert_eq!(
            blocks.find("NEEDLE", Some(0..=0)),
            [hit(0, None), hit(0, Some(0))]
        );
        let all = blocks.find("needle", None);
        assert_eq!(all.len(), LINES + 2);
        assert_eq!(
            all[2],
            hit(1, Some(1)),
            "after the line that says what left"
        );
        assert!(blocks.find("", None).is_empty());
        assert!(blocks.find("absent", None).is_empty());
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
