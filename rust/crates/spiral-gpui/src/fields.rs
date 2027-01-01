//! The text fields' caret, selection and edits (issue #3947).
//!
//! Every keyed field - the searches, the prompt and the command line -
//! carries one [`Edit`]: where the caret stands, what span it selects,
//! and the edits ⌘Z can put back. The positions count characters, not
//! bytes, so a field holds any text the keyboard can type; one edit
//! covers one key.

use gpui::{App, ClipboardItem, Keystroke};

use crate::menus::Command;

/// Where the caret stands and what a field's edits can undo.
#[derive(Default, Clone)]
pub struct Edit {
    /// The caret, in characters from the start of the text.
    pub caret: usize,
    /// The selection's other end, in characters; equals `caret` while
    /// nothing is selected.
    pub anchor: usize,
    undo: Vec<Shot>,
    redo: Vec<Shot>,
}

/// One state of a field, worth returning to with undo.
#[derive(Clone)]
struct Shot {
    text: String,
    caret: usize,
    anchor: usize,
}

/// The most edits ⌘Z can reach. Old ones fall off the far end.
const HISTORY: usize = 100;

/// The text as characters, for slicing positions in.
fn chars_of(text: &str) -> Vec<char> {
    text.chars().collect()
}

/// The text without the characters in `[start, end)`.
fn without(chars: &[char], start: usize, end: usize) -> String {
    chars[..start].iter().chain(chars[end..].iter()).collect()
}

impl Edit {
    /// An edit whose caret stands at the end of the text.
    pub fn at_end(text: &str) -> Self {
        let end = text.chars().count();
        Self {
            caret: end,
            anchor: end,
            ..Self::default()
        }
    }

    /// The caret, kept inside a text of `length` characters: a field's
    /// text can also change from elsewhere - a command that ran, a
    /// search the core reset.
    pub fn clamp_to(&mut self, length: usize) {
        self.caret = self.caret.min(length);
        self.anchor = self.anchor.min(length);
    }

    /// Whether a span of the text is selected.
    pub fn selected(&self) -> bool {
        self.caret != self.anchor
    }

    /// The selection, small end first.
    pub fn selection(&self) -> (usize, usize) {
        (self.caret.min(self.anchor), self.caret.max(self.anchor))
    }

    /// The selected characters, empty when nothing is selected.
    pub fn selection_in(&self, text: &str) -> String {
        if !self.selected() {
            return String::new();
        }
        let (start, end) = self.selection();
        chars_of(text)[start..end].iter().collect()
    }

    /// Move the caret and, with `extend`, stretch-or-shrink the
    /// selection with it.
    pub fn move_caret(&mut self, to: usize, extend: bool) {
        self.caret = to;
        if !extend {
            self.anchor = to;
        }
    }

    /// Select the whole text. `false` when the text is empty or already
    /// is selected whole.
    pub fn select_all(&mut self, text: &str) -> bool {
        let len = text.chars().count();
        let whole =
            (self.caret == len && self.anchor == 0) || (self.caret == 0 && self.anchor == len);
        if len == 0 || whole {
            return false;
        }
        self.caret = len;
        self.anchor = 0;
        true
    }

    /// Stand the caret where a click on the line landed (`at`, in
    /// characters), taking any selection back (issue #6874). `false`
    /// when it already stands there alone.
    pub fn place(&mut self, text: &str, at: usize) -> bool {
        let at = at.min(text.chars().count());
        if !self.selected() && self.caret == at {
            return false;
        }
        self.move_caret(at, false);
        true
    }

    /// Select the word a double click landed on (`at`, in characters),
    /// the whole run of letters and numbers holding the click (issue
    /// #6874). A click on the space between or after words selects
    /// nothing, the way editors answer; a click past the words takes
    /// the last one. `false` when the selection stays as it stands.
    pub fn select_word(&mut self, text: &str, at: usize) -> bool {
        let chars = chars_of(text);
        let at = at.min(chars.len());
        let inside = at < chars.len() && chars[at].is_alphanumeric();
        let past = chars.last().is_some_and(|end| end.is_alphanumeric()) && at == chars.len();
        if !inside && !past {
            return false;
        }
        let (mut start, mut end) = match inside {
            true => (at, at + 1),
            false => (at, at),
        };
        while start > 0 && chars[start - 1].is_alphanumeric() {
            start -= 1;
        }
        while end < chars.len() && chars[end].is_alphanumeric() {
            end += 1;
        }
        if self.caret == end && self.anchor == start {
            return false;
        }
        self.caret = end;
        self.anchor = start;
        true
    }

    /// Remember the text as it stands, before one key undoes.
    pub fn observe(&mut self, text: &str) {
        self.undo.push(Shot {
            text: text.to_string(),
            caret: self.caret,
            anchor: self.anchor,
        });
        if self.undo.len() > HISTORY {
            self.undo.remove(0);
        }
        self.redo.clear();
    }
}

/// How far one key moves the caret.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// One character toward the line's start (−1) or end (1).
    One(isize),
    /// One word toward the start or the end.
    Word(isize),
    /// The line's start (−1) or its end (1), as ⌘← and ⌘→ run.
    Edge(isize),
}

impl Step {
    /// The move a key asks for: ← and → by one, with ⌥ by a word, with
    /// ⌘ to an end. `None` when the key moves nothing.
    pub fn of(key: &str, alt: bool, platform: bool) -> Option<Self> {
        let toward = match key {
            "left" => -1,
            "right" => 1,
            _ => return None,
        };
        Some(match (alt, platform) {
            (true, _) => Self::Word(toward),
            (_, true) => Self::Edge(toward),
            _ => Self::One(toward),
        })
    }
}

impl Edit {
    /// ⌘⌫, ⌥⌫, ⌫, ⌦ and one typed character, over the selection or at the
    /// caret. `false` when the key changes nothing.
    pub fn take(&mut self, text: &mut String, keys: &Keystroke) -> bool {
        match keys.key.as_str() {
            "backspace" if keys.modifiers.platform => self.erase_to_edge(text, -1),
            "backspace" if keys.modifiers.alt => self.erase_word(text).is_some(),
            "backspace" => self.backspace(text),
            "delete" if keys.modifiers.platform => self.erase_to_edge(text, 1),
            "delete" => self.delete(text),
            "space" if !keys.modifiers.control => self.insert(text, " "),
            _ => match &keys.key_char {
                Some(typed) if !keys.modifiers.platform && !keys.modifiers.control => {
                    self.insert(text, typed)
                }
                _ => false,
            },
        }
    }

    /// One Edit-menu command (⌘Z, ⇧⌘Z, ⌘X, ⌘C, ⌘V, ⌘A). `false` when the
    /// text and its selection stay as they were.
    pub fn run(&mut self, command: Command, text: &mut String, cx: &mut App) -> bool {
        let hold = |held: String| {
            let any = !held.is_empty();
            if any {
                cx.write_to_clipboard(ClipboardItem::new_string(held));
            }
            any
        };
        match command {
            Command::Undo => self.undo(text),
            Command::Redo => self.redo(text),
            Command::SelectAll => self.select_all(text),
            Command::Cut => hold(self.cut(text)),
            Command::Copy => {
                hold(self.selection_in(text));
                false
            }
            Command::Paste => match cx.read_from_clipboard().and_then(|item| item.text()) {
                Some(pasted) => self.insert(text, &pasted.replace(['\n', '\r'], " ")),
                None => false,
            },
            _ => false,
        }
    }

    /// Move the caret by a step, stretching the selection with `extend`.
    pub fn move_by(&mut self, step: Step, extend: bool, text: &str) {
        let chars = chars_of(text);
        let length = chars.len();
        match step {
            Step::Edge(to) => {
                self.move_caret(if to < 0 { 0 } else { length }, extend);
            }
            Step::One(to) => {
                self.clamp_to(length);
                let at = (self.caret as isize + to).clamp(0, length as isize);
                self.move_caret(at as usize, extend);
            }
            Step::Word(to) => {
                // The spaces between, then the word itself, the way ⌥
                // walks the line.
                let mut at = self.caret.min(length);
                if to < 0 {
                    while at > 0 && !chars[at - 1].is_alphanumeric() {
                        at -= 1;
                    }
                    while at > 0 && chars[at - 1].is_alphanumeric() {
                        at -= 1;
                    }
                } else {
                    while at < length && !chars[at].is_alphanumeric() {
                        at += 1;
                    }
                    while at < length && chars[at].is_alphanumeric() {
                        at += 1;
                    }
                }
                self.move_caret(at, extend);
            }
        }
    }

    /// Erase from the selection's back edge to the line's start (`to`
    /// below nothing) or from the selection's front edge to its end
    /// (⌘⌫ and ⌘⌦). `false` when there is nothing to erase.
    pub fn erase_to_edge(&mut self, text: &mut String, to: isize) -> bool {
        let (start, end) = self.selection();
        let (from, upto) = if to < 0 {
            (0, end)
        } else {
            (start, chars_of(text).len())
        };
        if from == upto {
            return false;
        }
        self.observe(text);
        let chars = chars_of(text);
        *text = without(&chars, from, upto);
        self.caret = from;
        self.anchor = from;
        true
    }

    /// Put the last edit back. `false` when there is none.
    pub fn undo(&mut self, text: &mut String) -> bool {
        let mut undoing = std::mem::take(&mut self.undo);
        let Some(shot) = undoing.pop() else {
            self.undo = undoing;
            return false;
        };
        let back = Shot {
            text: std::mem::take(text),
            caret: self.caret,
            anchor: self.anchor,
        };
        self.redo.push(back);
        self.caret = shot.caret;
        self.anchor = shot.anchor;
        *text = shot.text;
        self.undo = undoing;
        true
    }

    /// Put back what undo put back. `false` when there is none.
    pub fn redo(&mut self, text: &mut String) -> bool {
        let mut redoing = std::mem::take(&mut self.redo);
        let Some(shot) = redoing.pop() else {
            self.redo = redoing;
            return false;
        };
        let back = Shot {
            text: std::mem::take(text),
            caret: self.caret,
            anchor: self.anchor,
        };
        self.undo.push(back);
        self.caret = shot.caret;
        self.anchor = shot.anchor;
        *text = shot.text;
        self.redo = redoing;
        true
    }

    /// Put `with` where the selection stands, or at the caret, and move
    /// the caret past what it put in. `false` when it changes nothing.
    pub fn insert(&mut self, text: &mut String, with: &str) -> bool {
        let replaces = self.selected() || !with.is_empty();
        if !replaces {
            return false;
        }
        self.observe(text);
        let chars = chars_of(text);
        let (start, end) = self.selection();
        *text = chars[..start].iter().collect::<String>()
            + with
            + &chars[end..].iter().collect::<String>();
        self.caret = start + with.chars().count();
        self.anchor = self.caret;
        true
    }

    /// Remove the selection, or the one character before the caret.
    /// `false` when there is nothing to remove.
    pub fn backspace(&mut self, text: &mut String) -> bool {
        let (start, end) = self.selection();
        let at = if self.selected() {
            start
        } else if start > 0 {
            start - 1
        } else {
            return false;
        };
        self.observe(text);
        let chars = chars_of(text);
        *text = without(&chars, at, end);
        self.caret = at;
        self.anchor = at;
        true
    }

    /// Remove the one character after the caret, or the selection.
    /// `false` when there is nothing to remove.
    pub fn delete(&mut self, text: &mut String) -> bool {
        let (start, end) = self.selection();
        let to = if self.selected() {
            end
        } else {
            let len = chars_of(text).len();
            if start >= len {
                return false;
            }
            start + 1
        };
        self.observe(text);
        let chars = chars_of(text);
        *text = without(&chars, start, to);
        self.caret = start;
        self.anchor = start;
        true
    }

    /// Remove the selection, or the one word before the caret, spaces
    /// and all, and say what went. `None` when there is nothing to
    /// remove.
    pub fn erase_word(&mut self, text: &mut String) -> Option<String> {
        let (start, end) = self.selection();
        let at = if self.selected() {
            start
        } else {
            let chars = chars_of(text);
            let mut at = start;
            while at > 0 && !chars[at - 1].is_alphanumeric() {
                at -= 1;
            }
            while at > 0 && chars[at - 1].is_alphanumeric() {
                at -= 1;
            }
            at
        };
        if at == end {
            return None;
        }
        self.observe(text);
        let chars = chars_of(text);
        let cut = chars[at..end].iter().collect();
        *text = without(&chars, at, end);
        self.caret = at;
        self.anchor = at;
        Some(cut)
    }

    /// Remove the selection and return what it held, for ⌘X. The field
    /// is unchanged when nothing is selected.
    pub fn cut(&mut self, text: &mut String) -> String {
        let (start, end) = self.selection();
        if !self.selected() {
            return String::new();
        }
        let held = self.selection_in(text);
        self.observe(text);
        let chars = chars_of(text);
        *text = without(&chars, start, end);
        self.caret = start;
        self.anchor = start;
        held
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edited(start: &str, caret: usize, anchor: usize) -> (String, Edit) {
        (
            start.to_string(),
            Edit {
                caret,
                anchor,
                ..Edit::default()
            },
        )
    }

    #[test]
    fn typing_lands_at_the_caret_and_moves_it() {
        let (mut text, mut edit) = edited("dra", 2, 2);
        assert!(edit.insert(&mut text, "x"));
        assert_eq!(text, "drxa");
        assert_eq!((edit.caret, edit.anchor), (3, 3));
    }

    #[test]
    fn arrows_move_the_caret() {
        let (_, mut edit) = edited("dra", 3, 3);
        edit.move_caret(1, false);
        assert_eq!((edit.caret, edit.anchor), (1, 1));
        edit.move_caret(2, true);
        assert_eq!((edit.caret, edit.anchor), (2, 1), "shift stretches");
        edit.move_caret(0, false);
        assert!(!edit.selected());
    }

    #[test]
    fn select_all_gives_one_z() {
        let (mut text, mut edit) = edited("drax", 1, 1);
        assert!(edit.select_all(&text));
        assert_eq!(edit.selection_in(&text), "drax");
        assert!(edit.insert(&mut text, "z"));
        assert_eq!(text, "z");
    }

    #[test]
    fn backspace_removes_the_selection_first() {
        let (mut text, mut edit) = edited("drax", 4, 1);
        assert!(edit.backspace(&mut text));
        assert_eq!(text, "d");
        // Nothing before the caret, nothing goes.
        let (mut empty, mut edit) = edited("", 0, 0);
        assert!(!edit.backspace(&mut empty));
    }

    #[test]
    fn undo_walks_the_edits_back_and_redo_returns_them() {
        let (mut text, mut edit) = edited("dra", 3, 3);
        edit.insert(&mut text, "x");
        edit.insert(&mut text, "y");
        assert_eq!(text, "draxy");
        assert!(edit.undo(&mut text));
        assert_eq!(text, "drax");
        assert!(edit.undo(&mut text));
        assert_eq!(text, "dra");
        assert!(!edit.undo(&mut text), "nothing left to undo");
        assert!(edit.redo(&mut text));
        assert_eq!(text, "drax");
        assert!(edit.redo(&mut text));
        assert_eq!(text, "draxy");
        assert!(!edit.redo(&mut text));
    }

    #[test]
    fn a_new_edit_forgets_the_redo() {
        let (mut text, mut edit) = edited("dra", 3, 3);
        edit.insert(&mut text, "x");
        assert!(edit.undo(&mut text));
        edit.insert(&mut text, "w");
        assert_eq!(text, "draw");
        assert!(!edit.redo(&mut text));
    }

    #[test]
    fn paste_replaces_whatever_stands_selected() {
        let (mut text, mut edit) = edited("drax", 4, 1);
        assert!(edit.insert(&mut text, "zz"));
        assert_eq!(text, "dzz");
        assert_eq!((edit.caret, edit.anchor), (3, 3));
    }

    #[test]
    fn cut_takes_the_selection_and_leaves_the_caret() {
        let (mut text, mut edit) = edited("drax", 1, 4);
        let cut = edit.cut(&mut text);
        assert_eq!(cut, "rax");
        assert_eq!(text, "d");
        assert_eq!((edit.caret, edit.anchor), (1, 1));
        // Undo puts the cut back whole.
        assert!(edit.undo(&mut text));
        assert_eq!(text, "drax");
    }

    #[test]
    fn erase_word_takes_a_word_before_the_caret() {
        let (mut text, mut edit) = edited("say hi four", 11, 11);
        assert!(edit.erase_word(&mut text).is_some());
        assert_eq!(text, "say hi ");
        assert!(edit.erase_word(&mut text).is_some());
        assert_eq!(text, "say ");
        let (mut empty, mut edit) = edited("   ", 0, 0);
        assert!(edit.erase_word(&mut empty).is_none());
    }

    #[test]
    fn a_shrinking_text_keeps_the_caret_inside() {
        let (_, mut edit) = edited("four", 4, 4);
        edit.clamp_to("go".chars().count());
        assert_eq!(edit.caret, 2);
        assert_eq!(edit.anchor, 2, "the clamped selection collapses");
    }

    #[test]
    fn select_all_over_an_empty_field_changes_nothing() {
        let (text, mut edit) = edited("", 0, 0);
        assert!(!edit.select_all(&text));
    }

    #[test]
    fn a_click_stands_the_caret_where_it_landed() {
        let (_, mut edit) = edited("say hi", 6, 6);
        assert!(edit.place(&"say hi", 4));
        assert_eq!((edit.caret, edit.anchor), (4, 4));
        // A click takes whatever stood selected back.
        let (_, mut edit) = edited("say hi", 6, 0);
        assert!(edit.place(&"say hi", 2));
        assert_eq!((edit.caret, edit.anchor), (2, 2));
        // A click past the words lands at the end.
        let (_, mut edit) = edited("say hi", 0, 0);
        assert!(edit.place(&"say hi", 9));
        assert_eq!((edit.caret, edit.anchor), (6, 6));
        // A click where the caret already stands changes nothing.
        let (_, mut edit) = edited("say hi", 4, 4);
        assert!(!edit.place(&"say hi", 4));
    }

    #[test]
    fn a_double_click_takes_the_word_under_the_click() {
        let (_, mut edit) = edited("say hi", 3, 3);
        assert!(edit.select_word("say hi", 2));
        assert_eq!(edit.selection_in("say hi"), "say", "inside the word");
        let (_, mut edit) = edited("say hi", 3, 3);
        assert!(edit.select_word("say hi", 4));
        assert_eq!(edit.selection_in("say hi"), "hi", "the second word");
        let (_, mut edit) = edited("say hi", 3, 3);
        assert!(edit.select_word("say hi", 6));
        assert_eq!(
            edit.selection_in("say hi"),
            "hi",
            "past the words takes the last one"
        );
        let (_, mut edit) = edited("say hi", 3, 3);
        assert!(edit.select_word("say hi", 0));
        assert_eq!(edit.selection_in("say hi"), "say", "the line's first word");
    }

    #[test]
    fn a_double_click_on_the_space_between_words_takes_nothing() {
        let (_, mut edit) = edited("say hi", 3, 3);
        assert!(!edit.select_word("say hi", 3), "the space itself");
        // A selection stands on anyhow: it is not taken back either.
        let (_, mut edit) = edited("say hi", 3, 6);
        assert!(!edit.select_word("say hi", 3));
    }

    #[test]
    fn a_double_click_takes_whole_words_again() {
        let (_, mut edit) = edited("one-here too", 3, 3);
        assert!(edit.select_word("one-here too", 0));
        assert_eq!(edit.selection_in("one-here too"), "one");
        assert!(
            !edit.select_word("one-here too", 1),
            "the word is taken already"
        );
    }
}
