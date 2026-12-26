//! The fields' editor (issue #3947): one line of text with a caret and a
//! selection. Pure: a key, a text and where its caret stands return what
//! moved and what changed; typing and erasing take the selection as what
//! they replace. The shell owns the per-field history and the clipboard;
//! the painters draw the caret and the selection.
//!
//! Positions are character counts, so a caret steps past a `λ` as past any
//! Latin letter, and every position is clamped into the text.

/// One key over a field's line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// A typed character.
    Char(char),
    /// ← and →.
    Left,
    Right,
    /// ⌥← and ⌥→.
    WordLeft,
    WordRight,
    /// ⌘←, ⌘→, Home and End.
    LineStart,
    LineEnd,
    /// ⌫, ⌥⌫ and ⌘⌫.
    Backspace,
    BackspaceWord,
    BackspaceToStart,
    /// Forward-delete and ⌥⌦.
    Delete,
    DeleteWord,
    /// ⌘A, ⌘X and ⌘C.
    SelectAll,
    Cut,
    Copy,
    /// ⌘Z and ⇧⌘Z. The shell keeps the history; the editor only names
    /// the key, and the caller routes it.
    Undo,
    Redo,
}

/// What one key left the field; [`Turn::None`] leaves the key to the
/// caller's own shortcuts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Turn {
    /// Not the editor's key.
    None,
    /// The caret or the selection moved; `clipboard` carries the words ⌘C
    /// took, where it took any.
    Moved {
        caret: usize,
        anchor: usize,
        clipboard: Option<String>,
    },
    /// The text changed; `clipboard` carries the words ⌘X took.
    Changed {
        text: String,
        caret: usize,
        anchor: usize,
        clipboard: Option<String>,
    },
}

/// The selection's ends, in order.
fn ends(caret: usize, anchor: usize) -> (usize, usize) {
    (caret.min(anchor), caret.max(anchor))
}

/// The characters of `text` from one position to the next.
fn span(text: &str, from: usize, to: usize) -> String {
    text.chars()
        .skip(from)
        .take(to.saturating_sub(from))
        .collect()
}

/// Whether a character is one a word stands on, for the ⌥ keys.
fn word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Where ⌥← steps to: back over the run's spaces, then over its word.
fn word_left(text: &str, at: usize) -> usize {
    let characters: Vec<char> = text.chars().collect();
    let mut at = at.min(characters.len());
    while at > 0 && characters[at - 1].is_whitespace() {
        at -= 1;
    }
    while at > 0 && word_char(characters[at - 1]) {
        at -= 1;
    }
    at
}

/// Where ⌥→ steps to: on over the run's spaces, then over its word.
fn word_right(text: &str, at: usize) -> usize {
    let characters: Vec<char> = text.chars().collect();
    let mut at = at.min(characters.len());
    while at < characters.len() && characters[at].is_whitespace() {
        at += 1;
    }
    while at < characters.len() && word_char(characters[at]) {
        at += 1;
    }
    at
}

const NO_CLIPBOARD: Option<String> = None;

/// One key over `text`, with the caret at `caret` and the selection's
/// other end at `anchor`; ⇧ (`extend`) stretches a move into a selection.
pub fn step(text: &str, caret: usize, anchor: usize, key: Key, extend: bool) -> Turn {
    let len = text.chars().count();
    let mut caret = caret.min(len);
    let mut anchor = anchor.min(len);
    // What the text is with a span taken out, the caret at `at`.
    let taken = |from: usize, to: usize, at: usize| Turn::Changed {
        text: format!("{}{}", span(text, 0, from), span(text, to, len)),
        caret: at,
        anchor: at,
        clipboard: NO_CLIPBOARD,
    };
    // The unmoved field: the same text, nothing on the clipboard.
    let still = Turn::Moved {
        caret,
        anchor,
        clipboard: NO_CLIPBOARD,
    };
    // Typing and erasing take the selection as what they act on: words
    // selected stay typed over, and erased whole.
    let mut over: Option<(usize, usize)> = None;
    if anchor != caret {
        let (start, end) = ends(caret, anchor);
        match key {
            Key::Char(_) => {
                caret = start;
                anchor = start;
                over = Some((start, end));
            }
            Key::Backspace
            | Key::BackspaceWord
            | Key::BackspaceToStart
            | Key::Delete
            | Key::DeleteWord => return taken(start, end, start),
            _ => {}
        }
    }
    match key {
        Key::SelectAll => Turn::Moved {
            caret: len,
            anchor: 0,
            clipboard: NO_CLIPBOARD,
        },
        Key::Copy => {
            let (start, end) = ends(caret, anchor);
            if start == end {
                return Turn::None;
            }
            Turn::Moved {
                caret,
                anchor,
                clipboard: Some(span(text, start, end)),
            }
        }
        Key::Cut => {
            let (start, end) = ends(caret, anchor);
            if start == end {
                return Turn::None;
            }
            Turn::Changed {
                text: format!("{}{}", span(text, 0, start), span(text, end, len)),
                caret: start,
                anchor: start,
                clipboard: Some(span(text, start, end)),
            }
        }
        Key::Char(whose) => {
            let (from, to) = over.unwrap_or((caret, caret));
            Turn::Changed {
                text: format!("{}{whose}{}", span(text, 0, from), span(text, to, len)),
                caret: from + 1,
                anchor: from + 1,
                clipboard: NO_CLIPBOARD,
            }
        }
        Key::Left => {
            let to = caret.saturating_sub(1);
            turn_to(anchor, extend, to)
        }
        Key::Right => turn_to(anchor, extend, (caret + 1).min(len)),
        Key::WordLeft => turn_to(anchor, extend, word_left(text, caret)),
        Key::WordRight => turn_to(anchor, extend, word_right(text, caret)),
        Key::LineStart => turn_to(anchor, extend, 0),
        Key::LineEnd => turn_to(anchor, extend, len),
        Key::Backspace => {
            if caret == 0 {
                still
            } else {
                taken(caret - 1, caret, caret - 1)
            }
        }
        Key::BackspaceWord => {
            let to = word_left(text, caret);
            if to == caret {
                still
            } else {
                taken(to, caret, to)
            }
        }
        Key::BackspaceToStart => {
            if caret == 0 {
                still
            } else {
                taken(0, caret, 0)
            }
        }
        Key::Delete => {
            if caret == len {
                still
            } else {
                taken(caret, caret + 1, caret)
            }
        }
        Key::DeleteWord => {
            let to = word_right(text, caret);
            if to == caret {
                still
            } else {
                taken(caret, to, caret)
            }
        }
        // The stack is the caller's: step never folds history.
        Key::Undo | Key::Redo => Turn::None,
    }
}

/// A move: the caret to `to`, with ⇧ stretching the selection's other end.
fn turn_to(anchor: usize, extend: bool, to: usize) -> Turn {
    if extend {
        Turn::Moved {
            caret: to,
            anchor,
            clipboard: NO_CLIPBOARD,
        }
    } else {
        Turn::Moved {
            caret: to,
            anchor: to,
            clipboard: NO_CLIPBOARD,
        }
    }
}

/// ⌘V: what `words` is pasted over, or where the caret stands.
pub fn paste(text: &str, caret: usize, anchor: usize, words: &str) -> Turn {
    let len = text.chars().count();
    let caret = caret.min(len);
    let anchor = anchor.min(len);
    // One line, as the fields hold line breaks for: spaces.
    let words: String = words
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    if words.is_empty() {
        return Turn::Moved {
            caret,
            anchor,
            clipboard: NO_CLIPBOARD,
        };
    }
    let (start, end) = ends(caret, anchor);
    let at = start + words.chars().count();
    Turn::Changed {
        text: format!("{}{words}{}", span(text, 0, start), span(text, end, len)),
        caret: at,
        anchor: at,
        clipboard: NO_CLIPBOARD,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(text: &str, caret: usize, anchor: usize, key: Key) -> Turn {
        step(text, caret, anchor, key, false)
    }

    fn shifted(text: &str, caret: usize, anchor: usize, key: Key) -> Turn {
        step(text, caret, anchor, key, true)
    }

    /// The steps the hands-on pass took (issue #3947): `dra`, ←, `x`,
    /// then ⌘A and `z`.
    #[test]
    fn a_typo_is_fixed_at_its_caret() {
        assert_eq!(
            typed("dra", 3, 3, Key::Left),
            Turn::Moved {
                caret: 2,
                anchor: 2,
                clipboard: NO_CLIPBOARD,
            }
        );
        assert_eq!(
            typed("dra", 2, 2, Key::Char('x')),
            Turn::Changed {
                text: "drxa".to_string(),
                caret: 3,
                anchor: 3,
                clipboard: NO_CLIPBOARD,
            }
        );
        assert_eq!(
            typed("drxa", 4, 4, Key::SelectAll),
            Turn::Moved {
                caret: 4,
                anchor: 0,
                clipboard: NO_CLIPBOARD,
            }
        );
        assert_eq!(
            typed("drxa", 4, 0, Key::Char('z')),
            Turn::Changed {
                text: "z".to_string(),
                caret: 1,
                anchor: 1,
                clipboard: NO_CLIPBOARD,
            }
        );
    }

    /// The caret walks to the line's ends and by words, and ⇧ stretches
    /// the selection instead of leaving it.
    #[test]
    fn the_caret_walks_and_the_selection_stretches() {
        // At either end a walk stays where it is, and takes the key.
        assert_eq!(
            typed("", 0, 0, Key::Left),
            Turn::Moved {
                caret: 0,
                anchor: 0,
                clipboard: NO_CLIPBOARD,
            }
        );
        assert_eq!(
            typed("", 0, 0, Key::Right),
            Turn::Moved {
                caret: 0,
                anchor: 0,
                clipboard: NO_CLIPBOARD,
            }
        );
        assert_eq!(
            typed("dra x", 3, 3, Key::LineStart),
            Turn::Moved {
                caret: 0,
                anchor: 0,
                clipboard: NO_CLIPBOARD,
            }
        );
        assert_eq!(
            typed("dra x", 3, 3, Key::LineEnd),
            Turn::Moved {
                caret: 5,
                anchor: 5,
                clipboard: NO_CLIPBOARD,
            }
        );
        // ⌥ walks the word runs, spaces first: from the word's end it
        // takes the run it stands before.
        assert_eq!(
            typed("dra  x", 6, 6, Key::WordLeft),
            Turn::Moved {
                caret: 5,
                anchor: 5,
                clipboard: NO_CLIPBOARD,
            }
        );
        assert_eq!(
            typed("dra  x", 5, 5, Key::WordLeft),
            Turn::Moved {
                caret: 0,
                anchor: 0,
                clipboard: NO_CLIPBOARD,
            }
        );
        assert_eq!(
            typed("dra  x", 3, 3, Key::WordRight),
            Turn::Moved {
                caret: 6,
                anchor: 6,
                clipboard: NO_CLIPBOARD,
            }
        );
        // ⇧← stretches from the caret's other end.
        assert_eq!(
            shifted("drxa", 2, 2, Key::Left),
            Turn::Moved {
                caret: 1,
                anchor: 2,
                clipboard: NO_CLIPBOARD,
            }
        );
        assert_eq!(
            shifted("drxa", 2, 1, Key::Left),
            Turn::Moved {
                caret: 1,
                anchor: 1,
                clipboard: NO_CLIPBOARD,
            }
        );
    }

    /// ⌫ erases behind the caret, ⌥⌫ the word's run and ⌘⌫ to the line's
    /// start; at nothing to erase they keep the field as it stands.
    #[test]
    fn erasing_folds_the_run_it_sits_on() {
        assert_eq!(
            typed("drxa", 4, 4, Key::Backspace),
            Turn::Changed {
                text: "drx".to_string(),
                caret: 3,
                anchor: 3,
                clipboard: NO_CLIPBOARD,
            }
        );
        assert_eq!(
            typed("drxa", 0, 0, Key::Backspace),
            Turn::Moved {
                caret: 0,
                anchor: 0,
                clipboard: NO_CLIPBOARD,
            }
        );
        assert_eq!(
            typed("dra  x", 6, 6, Key::BackspaceWord),
            Turn::Changed {
                text: "dra  ".to_string(),
                caret: 5,
                anchor: 5,
                clipboard: NO_CLIPBOARD,
            }
        );
        assert_eq!(
            typed("dra x", 3, 3, Key::BackspaceToStart),
            Turn::Changed {
                text: " x".to_string(),
                caret: 0,
                anchor: 0,
                clipboard: NO_CLIPBOARD,
            }
        );
        // Forward-delete erases ahead of the caret, ⌥⌦ the word's run.
        assert_eq!(
            typed("dra x", 2, 2, Key::Delete),
            Turn::Changed {
                text: "dr x".to_string(),
                caret: 2,
                anchor: 2,
                clipboard: NO_CLIPBOARD,
            }
        );
        assert_eq!(
            typed("dra x", 3, 3, Key::DeleteWord),
            Turn::Changed {
                text: "dra".to_string(),
                caret: 3,
                anchor: 3,
                clipboard: NO_CLIPBOARD,
            }
        );
    }

    /// ⌘X and ⌘C take what stands selected and leave the rest alone; with
    /// nothing selected they leave the field to the caller's shortcuts.
    #[test]
    fn cutting_takes_the_selection_and_copying_does_not_move() {
        assert_eq!(
            typed("drxa", 2, 0, Key::Copy),
            Turn::Moved {
                caret: 2,
                anchor: 0,
                clipboard: Some("dr".to_string()),
            }
        );
        assert_eq!(
            typed("drxa", 2, 0, Key::Cut),
            Turn::Changed {
                text: "xa".to_string(),
                caret: 0,
                anchor: 0,
                clipboard: Some("dr".to_string()),
            }
        );
        assert_eq!(typed("drxa", 2, 2, Key::Copy), Turn::None);
        assert_eq!(typed("drxa", 2, 2, Key::Cut), Turn::None);
        // The caret never walks for a copy.
        assert_eq!(
            typed("drxa", 1, 3, Key::Copy),
            Turn::Moved {
                caret: 1,
                anchor: 3,
                clipboard: Some("rx".to_string()),
            }
        );
    }

    /// Typing and pasting replace the selection; pasted line breaks become
    /// the spaces a one-line field holds them as.
    #[test]
    fn pasting_takes_the_selection_or_the_caret() {
        assert_eq!(
            typed("drxa", 4, 0, Key::Char('q')),
            Turn::Changed {
                text: "q".to_string(),
                caret: 1,
                anchor: 1,
                clipboard: NO_CLIPBOARD,
            }
        );
        assert_eq!(
            paste("drxa", 4, 0, "Z"),
            Turn::Changed {
                text: "Z".to_string(),
                caret: 1,
                anchor: 1,
                clipboard: NO_CLIPBOARD,
            }
        );
        assert_eq!(
            paste("drxa", 0, 0, "sp\niral"),
            Turn::Changed {
                text: "sp iraldrxa".to_string(),
                caret: 7,
                anchor: 7,
                clipboard: NO_CLIPBOARD,
            }
        );
        assert_eq!(
            paste("drxa", 2, 2, ""),
            Turn::Moved {
                caret: 2,
                anchor: 2,
                clipboard: NO_CLIPBOARD,
            }
        );
    }

    /// A caret stands past whole characters, wherever it started from;
    /// stale positions and signs beyond one line read into the line.
    #[test]
    fn positions_clamp_into_the_text() {
        // A caret that outstayed its text reads in from the end.
        assert_eq!(
            typed("drxa", 9, 9, Key::Left),
            Turn::Moved {
                caret: 3,
                anchor: 3,
                clipboard: NO_CLIPBOARD,
            }
        );
        // A pasted selection beyond the text is the end's.
        assert_eq!(
            paste("drxa", 2, 42, "z"),
            Turn::Changed {
                text: "drz".to_string(),
                caret: 3,
                anchor: 3,
                clipboard: NO_CLIPBOARD,
            }
        );
    }

    /// The caret steps past whole characters, so erasing takes a `λ` whole
    /// and never leaves half of one behind.
    #[test]
    fn signs_are_whole_characters() {
        assert_eq!(
            typed("λx", 2, 2, Key::Left),
            Turn::Moved {
                caret: 1,
                anchor: 1,
                clipboard: NO_CLIPBOARD,
            }
        );
        assert_eq!(
            typed("λx", 1, 1, Key::Backspace),
            Turn::Changed {
                text: "x".to_string(),
                caret: 0,
                anchor: 0,
                clipboard: NO_CLIPBOARD,
            }
        );
    }
}
