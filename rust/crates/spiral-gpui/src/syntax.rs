//! The command line's colors and its underline under a command that is not
//! there. Pure: the window says which commands there are.

use std::ops::Range;

/// What a stretch of the line is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    Command,
    Flag,
    Quoted,
    Operator,
    /// A command word that names nothing that can run.
    Unknown,
}

/// The words a shell runs itself.
const BUILTINS: &str = ". : [ alias bg break builtin case cd command continue declare do done \
    echo elif else esac eval exec exit export false fc fg fi for function getopts hash help \
    history if jobs kill let local popd printf pushd pwd read readonly return select set shift \
    source test then time times trap true type typeset ulimit umask unalias unset until wait \
    while { } ! [[";

pub fn builtin(word: &str) -> bool {
    BUILTINS.split_whitespace().any(|one| one == word)
}

/// Mark the line by byte ranges, in order and apart. `colors` paints the
/// words; `known` is asked about each command word when there is one to ask.
pub fn marks(
    line: &str,
    colors: bool,
    known: Option<&dyn Fn(&str) -> bool>,
) -> Vec<(Range<usize>, Mark)> {
    let mut marks = Vec::new();
    // The next word names a command.
    let mut heads = true;
    let mut chars = line.char_indices().peekable();
    while let Some((from, first)) = chars.next() {
        if first.is_whitespace() {
            continue;
        }
        let mut to = from + first.len_utf8();
        if matches!(first, '|' | '&' | ';' | '<' | '>') {
            while let Some((at, more)) =
                chars.next_if(|(_, next)| matches!(next, '|' | '&' | ';' | '<' | '>'))
            {
                to = at + more.len_utf8();
            }
            heads = !matches!(first, '<' | '>');
            if colors {
                marks.push((from..to, Mark::Operator));
            }
            continue;
        }
        let mut quote = matches!(first, '"' | '\'').then_some(first);
        let quoted = quote.is_some();
        while let Some(&(at, next)) = chars.peek() {
            match quote {
                Some(open) if next == open => quote = None,
                Some(_) => {}
                None if next.is_whitespace() || "|&;<>".contains(next) => break,
                None if matches!(next, '"' | '\'') => quote = Some(next),
                None => {}
            }
            chars.next();
            to = at + next.len_utf8();
        }
        let word = &line[from..to];
        let mark = if heads && !quoted {
            // `NAME=value` stands before the command it is set for.
            if word.contains('=') {
                None
            } else {
                heads = false;
                // What the shell expands cannot be looked up.
                let plain = !word.contains(['$', '~', '`', '(', '*', '\\', '"', '\'']);
                match known {
                    Some(known) if plain && !builtin(word) && !known(word) => Some(Mark::Unknown),
                    _ => colors.then_some(Mark::Command),
                }
            }
        } else {
            heads = false;
            match quoted {
                true => colors.then_some(Mark::Quoted),
                false => (colors && word.starts_with('-')).then_some(Mark::Flag),
            }
        };
        if let Some(mark) = mark {
            marks.push((from..to, mark));
        }
    }
    marks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(line: &str, colors: bool) -> Vec<(&str, Mark)> {
        let known = |word: &str| word == "git" || word == "grep";
        let marks = marks(line, colors, Some(&known));
        marks.into_iter().map(|(at, m)| (&line[at], m)).collect()
    }

    #[test]
    fn commands_flags_quotes_and_operators_are_told_apart() {
        use Mark::*;
        assert_eq!(
            said("A=1 git log -n 'a | b' | gerp x", true),
            [
                ("git", Command),
                ("-n", Flag),
                ("'a | b'", Quoted),
                ("|", Operator),
                ("gerp", Unknown),
            ]
        );
        assert_eq!(said("gti status && cd x", false), [("gti", Unknown)]);
        assert_eq!(said("$EDITOR a; ~/run é", false), []);
    }
}
