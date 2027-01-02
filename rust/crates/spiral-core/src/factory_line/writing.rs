//! Writing in the factory file: where the caret stands in its text, what a
//! key does to it, and what the text is made of. Pure.

use std::ops::Range;

use crate::automation_yaml::without_comment;

/// Where the next letter goes, and where the selection began. Both are
/// places in the text's bytes, always between two characters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Caret {
    pub at: usize,
    pub anchor: usize,
    /// The column ↑ and ↓ hold on to over shorter lines.
    column: Option<usize>,
}

/// Where a key takes the caret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Move {
    Left,
    Right,
    WordLeft,
    WordRight,
    /// This many lines up, or down.
    Up(usize),
    Down(usize),
    LineStart,
    LineEnd,
    Start,
    End,
}

/// What a key does to the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    Type(String),
    /// A new line, as far in as this one.
    Enter,
    Indent,
    Outdent,
    /// Take out the selection, or everything from the caret to there.
    Erase(Move),
}

/// The two spaces the file is indented by.
const STEP: &str = "  ";

impl Caret {
    pub fn new(at: usize, anchor: usize) -> Caret {
        Caret {
            at,
            anchor,
            column: None,
        }
    }

    pub fn selection(&self) -> Range<usize> {
        self.at.min(self.anchor)..self.at.max(self.anchor)
    }

    /// Bring the caret back into a text that changed under it.
    pub fn fit(&mut self, text: &str) {
        for at in [&mut self.at, &mut self.anchor] {
            *at = (*at).min(text.len());
            while !text.is_char_boundary(*at) {
                *at -= 1;
            }
            if text[..*at].ends_with('\r') && text[*at..].starts_with('\n') {
                *at -= 1;
            }
        }
    }

    /// `stretch` keeps the other end of the selection where it is.
    pub fn go(&mut self, text: &str, to: Move, stretch: bool) {
        let selection = self.selection();
        let (at, column) = match to {
            // Without ⇧, ← and → leave a selection at its own end.
            Move::Left if !stretch && !selection.is_empty() => (selection.start, None),
            Move::Right if !stretch && !selection.is_empty() => (selection.end, None),
            Move::Up(_) | Move::Down(_) => {
                let column = self.column.unwrap_or_else(|| column_of(text, self.at));
                (reach(text, self.at, to, column), Some(column))
            }
            _ => (reach(text, self.at, to, 0), None),
        };
        self.at = at;
        self.column = column;
        if !stretch {
            self.anchor = at;
        }
    }

    /// The word at `at`, or with `line` the whole line.
    pub fn take(&mut self, text: &str, at: usize, line: bool) {
        let whole = line_at(text, at);
        let range = if line {
            whole.start..next(text, whole.end).max(whole.end)
        } else {
            let kind = |at: usize| text[at..].chars().next().map(is_word);
            let here = kind(at).filter(|_| at < whole.end);
            let mut range = at..at;
            while range.start > whole.start && kind(back(text, range.start)) == here {
                range.start = back(text, range.start);
            }
            while range.end < whole.end && kind(range.end) == here {
                range.end = next(text, range.end);
            }
            range
        };
        *self = Caret::new(range.end, range.start);
    }

    /// The text after `key`, with the caret moved to match.
    pub fn press(&mut self, text: &str, key: &Key) -> String {
        match key {
            Key::Type(typed) if typed.contains('\n') => {
                // Pasted lines end as this file's do.
                let typed = typed.replace("\r\n", "\n").replace('\n', ending_of(text));
                self.put(text, self.selection(), &typed)
            }
            Key::Type(typed) => self.put(text, self.selection(), typed),
            Key::Enter => {
                let from = self.selection().start;
                let line = line_at(text, from);
                let before = &text[line.start..from];
                let deep = before.len() - before.trim_start_matches(' ').len();
                let ending = ending_of(text);
                let typed = format!("{ending}{}", " ".repeat(deep));
                self.put(text, self.selection(), &typed)
            }
            Key::Indent if !text[self.selection()].contains('\n') => {
                self.put(text, self.selection(), STEP)
            }
            Key::Indent | Key::Outdent => self.shift(text, *key == Key::Indent),
            Key::Erase(to) => {
                let mut range = self.selection();
                if range.is_empty() {
                    let there = reach(text, self.at, *to, 0);
                    range = there.min(self.at)..there.max(self.at);
                }
                self.put(text, range, "")
            }
        }
    }

    fn put(&mut self, text: &str, over: Range<usize>, with: &str) -> String {
        let at = over.start + with.len();
        *self = Caret::new(at, at);
        [&text[..over.start], with, &text[over.end..]].concat()
    }

    /// Move the selected lines a step in, or out.
    fn shift(&mut self, text: &str, deeper: bool) -> String {
        let selection = self.selection();
        let mut out = String::with_capacity(text.len() + 64);
        let (mut from, mut to) = (selection.start, selection.end);
        let mut start = 0;
        for line in text.split_inclusive('\n') {
            let end = start + line.len();
            // A line the selection only reaches the start of is not in it.
            let first = line_at(text, selection.start).start;
            let inside = start == first || (start > first && start < selection.end);
            let spaces = line.len() - line.trim_start_matches(' ').len();
            let cut = if deeper { 0 } else { spaces.min(STEP.len()) };
            let empty = line.trim().is_empty();
            if inside && deeper && !empty {
                out.push_str(STEP);
                from += if start < selection.start || start == first {
                    STEP.len()
                } else {
                    0
                };
                to += STEP.len();
            }
            if inside {
                out.push_str(&line[cut..]);
                let lost = |at: usize| cut.min(at.saturating_sub(start));
                if start == first {
                    from -= lost(selection.start);
                }
                to -= lost(selection.end);
            } else {
                out.push_str(line);
            }
            start = end;
        }
        let back = self.at < self.anchor;
        *self = if back {
            Caret::new(from, to)
        } else {
            Caret::new(to, from)
        };
        self.fit(&out);
        out
    }
}

fn is_word(letter: char) -> bool {
    letter.is_alphanumeric() || letter == '_' || letter == '-'
}

/// The start of the character before `at`; a line ending is one character.
fn back(text: &str, at: usize) -> usize {
    let before = &text[..at];
    let step = match before.ends_with("\r\n") {
        true => 2,
        false => before.chars().next_back().map_or(0, char::len_utf8),
    };
    at - step
}

fn next(text: &str, at: usize) -> usize {
    let rest = &text[at..];
    let step = match rest.starts_with("\r\n") {
        true => 2,
        false => rest.chars().next().map_or(0, char::len_utf8),
    };
    at + step
}

fn ending_of(text: &str) -> &'static str {
    if text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

/// The line around `at`, without its ending.
fn line_at(text: &str, at: usize) -> Range<usize> {
    let start = text[..at].rfind('\n').map_or(0, |end| end + 1);
    let rest = &text[at..];
    let end = rest.find('\n').map_or(text.len(), |end| at + end);
    let end = if text[start..end].ends_with('\r') {
        end - 1
    } else {
        end
    };
    start..end
}

fn column_of(text: &str, at: usize) -> usize {
    text[line_at(text, at).start..at].chars().count()
}

/// The line, from 0, a place is on, and its column in bytes.
pub fn place_of(text: &str, at: usize) -> (usize, usize) {
    let start = line_at(text, at).start;
    let line = text[..start].bytes().filter(|byte| *byte == b'\n').count();
    (line, at - start)
}

fn reach(text: &str, from: usize, to: Move, column: usize) -> usize {
    let line = line_at(text, from);
    match to {
        Move::Left => back(text, from),
        Move::Right => next(text, from),
        Move::WordLeft => {
            let mut at = from;
            let letter = |at: usize| text[back(text, at)..at].chars().next();
            while at > 0 && !letter(at).is_some_and(is_word) {
                at = back(text, at);
            }
            while letter(at).is_some_and(is_word) {
                at = back(text, at);
            }
            at
        }
        Move::WordRight => {
            let mut at = from;
            let letter = |at: usize| text[at..].chars().next();
            while letter(at).is_some_and(|letter| !is_word(letter)) {
                at = next(text, at);
            }
            while letter(at).is_some_and(is_word) {
                at = next(text, at);
            }
            at
        }
        Move::LineStart => {
            // First the text's start, then the line's.
            let words = &text[line.clone()];
            let text_at = line.start + (words.len() - words.trim_start_matches(' ').len());
            if from == text_at {
                line.start
            } else {
                text_at
            }
        }
        Move::LineEnd => line.end,
        Move::Start => 0,
        Move::End => text.len(),
        Move::Up(count) => {
            let mut line = line;
            for _ in 0..count {
                if line.start == 0 {
                    return 0;
                }
                line = line_at(text, line.start - 1);
            }
            at_column(text, line, column)
        }
        Move::Down(count) => {
            let mut line = line;
            for _ in 0..count {
                let after = next(text, line.end);
                if after == line.end {
                    return line.end;
                }
                line = line_at(text, after);
            }
            at_column(text, line, column)
        }
    }
}

fn at_column(text: &str, line: Range<usize>, column: usize) -> usize {
    let mut places = text[line.clone()].char_indices();
    places
        .nth(column)
        .map_or(line.end, |(at, _)| line.start + at)
}

/// Where the caret stands after a text was put in place of another: behind
/// what is new in it.
pub fn after(old: &str, new: &str) -> usize {
    let same = |(one, two): &(char, char)| one == two;
    let head: usize = old
        .chars()
        .zip(new.chars())
        .take_while(same)
        .map(|(letter, _)| letter.len_utf8())
        .sum();
    let tail: usize = old[head..]
        .chars()
        .rev()
        .zip(new[head..].chars().rev())
        .take_while(same)
        .map(|(letter, _)| letter.len_utf8())
        .sum();
    new.len() - tail
}

/// What a piece of a line is, for its color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Key,
    Colon,
    Value,
    Comment,
}

/// A line's pieces, in order and without a gap.
pub fn parts(line: &str) -> Vec<(Range<usize>, Part)> {
    let end = without_comment(line).trim_end().len();
    let dash = line.len() - line.trim_start_matches([' ', '-']).len();
    let body = &line[dash.min(end)..end];
    let dash = dash.min(end);
    let colon = body
        .match_indices(':')
        .map(|(at, _)| at)
        .find(|at| body[at + 1..].is_empty() || body[at + 1..].starts_with(' '))
        .filter(|at| !body[..*at].contains(['"', '\'', '{', '[', '#']));
    let mut out = vec![(0..dash, Part::Value)];
    let from = match colon {
        Some(at) => {
            out.push((dash..dash + at, Part::Key));
            out.push((dash + at..dash + at + 1, Part::Colon));
            dash + at + 1
        }
        None => dash,
    };
    out.push((from..end, Part::Value));
    out.push((end..line.len(), Part::Comment));
    out.retain(|(range, _)| !range.is_empty());
    out
}

/// The most cells the comparison fills; past it a whole stretch is new.
const CELLS: usize = 4_000_000;

/// The lines of `new`, from 0, that `old` does not have, and how many lines
/// of `old` are gone.
pub fn changed(old: &str, new: &str) -> (Vec<usize>, usize) {
    let (old, new): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let head = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let (rest_old, rest_new) = (&old[head..], &new[head..]);
    let pairs = rest_old.iter().rev().zip(rest_new.iter().rev());
    let tail = pairs.take_while(|(a, b)| a == b).count();
    let gone = &rest_old[..rest_old.len() - tail];
    let come = &rest_new[..rest_new.len() - tail];
    let wide = come.len() + 1;
    if gone.len().saturating_mul(come.len()) > CELLS {
        return ((head..head + come.len()).collect(), gone.len());
    }
    // How many lines the rest of both has in common, from each pair on.
    let mut common = vec![0u32; (gone.len() + 1) * wide];
    for (a, one) in gone.iter().enumerate().rev() {
        for (b, two) in come.iter().enumerate().rev() {
            common[a * wide + b] = match one == two {
                true => common[(a + 1) * wide + b + 1] + 1,
                false => common[(a + 1) * wide + b].max(common[a * wide + b + 1]),
            };
        }
    }
    let (mut a, mut b, mut added, mut lost) = (0, 0, Vec::new(), 0);
    while a < gone.len() || b < come.len() {
        let both = a < gone.len() && b < come.len();
        if both && gone[a] == come[b] {
            (a, b) = (a + 1, b + 1);
        } else if b == come.len()
            || (both && common[(a + 1) * wide + b] >= common[a * wide + b + 1])
        {
            (a, lost) = (a + 1, lost + 1);
        } else {
            added.push(head + b);
            b += 1;
        }
    }
    (added, lost)
}
