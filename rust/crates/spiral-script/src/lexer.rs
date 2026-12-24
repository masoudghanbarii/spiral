//! spiral_script::lexer — the script's token stream (issue #201).
//!
//! One pass over the source's bytes: decimal numbers, single and
//! double quoted strings (with the JavaScript escape set, line
//! continuations and `\uXXXX`), `//` and `/* … */` comments,
//! ASCII identifiers, and the dialect's punctuation with the
//! JavaScript two-char foldings (`==` reads as `===`'s alias,
//! `!=` as `!==`'s). A backtick in the source is a lex error: the
//! dialect has no template literals, and refusing them here means a
//! script can never read as if it had one.

/// One token.
#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    /// A number, always an integral or decimal IEEE double (the
    /// dialect's `HexInteger` and `BigInt` are nothing).
    Num(f64),
    /// A string literal, its escapes resolved (unquoted form).
    Str(String),
    /// An identifier or reserved word (the parser sorts which).
    Ident(String),
    /// One punctuation.
    Punct(Punct),
    /// The stream's end (every `lex` result finishes with one).
    Eof,
}

/// One punctuation the dialect speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Punct {
    /// `;`
    Semi,
    /// `,`
    Comma,
    /// `(`
    OpenParen,
    /// `)`
    CloseParen,
    /// `{`
    OpenBrace,
    /// `}`
    CloseBrace,
    /// `[`
    OpenBracket,
    /// `]`
    CloseBracket,
    /// `:`
    Colon,
    /// `?`
    Question,
    /// `.`
    Dot,
    /// `=`
    Assign,
    /// `===` (the parser accepted `==` folded here too)
    TripleEq,
    /// `!==` (with `!=` folded here)
    TripleNe,
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// `>`
    Gt,
    /// `>=`
    Ge,
    /// `+`
    Plus,
    /// `-`
    Minus,
    /// `*`
    Star,
    /// `/`
    Slash,
    /// `%`
    Percent,
    /// `&&`
    AndAnd,
    /// `||`
    OrOr,
    /// `!`
    Bang,
}

/// A lex error: where and why.
#[derive(Debug, Clone, PartialEq)]
pub struct LexError {
    /// The byte offset the problem sits at.
    pub at: usize,
    /// The reason (the runner surfaces it verbatim in the span).
    pub reason: String,
}

impl std::fmt::Display for LexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "byte {}: {}", self.at, self.reason)
    }
}

/// The helper every refusal goes through (`at` names the offending
/// byte, `reason` names it for the operator).
fn err(at: usize, reason: impl Into<String>) -> LexError {
    LexError {
        at,
        reason: reason.into(),
    }
}

/// Lex the whole source, ending with [`Token::Eof`].
pub fn lex(source: &str) -> Result<Vec<Token>, LexError> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        match byte {
            // Whitespace between tokens; the dialect's `newline`
            // inside a statement is plain separator (no automatic
            // semicolon — the dialect speaks its semicolons).
            b' ' | b'\t' | b'\r' | b'\n' => {
                i += 1;
            }
            // A line comment runs to the line's end.
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            // A block comment runs to its `*/`.
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let open = i;
                i += 2;
                let mut closed = false;
                while i + 1 < bytes.len() {
                    if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return Err(err(
                        open,
                        "a block comment needs its closing (unterminated block comment)",
                    ));
                }
            }
            b'"' | b'\'' => {
                let (text, next) = lex_string(bytes, i)?;
                tokens.push(Token::Str(text));
                i = next;
            }
            b'0'..=b'9' => {
                let (number, next) = lex_number(bytes, i)?;
                tokens.push(Token::Num(number));
                i = next;
            }
            b'A'..=b'Z' | b'a'..=b'z' | b'_' | b'$' => {
                let start = i;
                while i < bytes.len()
                    && matches!(bytes[i], b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'$')
                {
                    i += 1;
                }
                tokens.push(Token::Ident(source[start..i].to_string()));
            }
            // A backtick in the source is a template literal's:
            // the dialect has none, and refusing here is loud.
            b'`' => {
                return Err(err(
                    i,
                    "template literals (`backtick strings`) are not part of the script \
                     dialect; quote the string with single or double quotes",
                ))
            }
            _ => {
                match punct_at(bytes, i) {
                    Some((punct, width)) => {
                        tokens.push(Token::Punct(punct));
                        i += width;
                    }
                    // Not punctuation: name the character. Outside a
                    // string, a non-ASCII byte (or any ASCII letter
                    // the dialect does not speak in a number's
                    // position) refuses.
                    None => {
                        let spelled = source[i..]
                            .chars()
                            .next()
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| byte.to_string());
                        return Err(err(
                            i,
                            format!("the character {spelled:?} is not part of the script dialect"),
                        ));
                    }
                }
            }
        }
    }
    tokens.push(Token::Eof);
    Ok(tokens)
}

/// The punctuation one window starts, with the width its spelling
/// runs: the three-character foldings first (`===`, `!==`), then the
/// two-character ones (`==` and `!=` fold onto the strict pair, the
/// relationals carry their `=`, the logics double), then the
/// single-character ones.
fn punct_at(bytes: &[u8], i: usize) -> Option<(Punct, usize)> {
    match (bytes.get(i), bytes.get(i + 1), bytes.get(i + 2)) {
        (Some(b'='), Some(b'='), Some(b'=')) => Some((Punct::TripleEq, 3)),
        (Some(b'!'), Some(b'='), Some(b'=')) => Some((Punct::TripleNe, 3)),
        (Some(b'='), Some(b'='), _) => {
            // The loose `==` folds onto the strict `===`: the dialect
            // writes the strict one, accepts the alias.
            Some((Punct::TripleEq, 2))
        }
        (Some(b'!'), Some(b'='), _) => Some((Punct::TripleNe, 2)),
        (Some(b'<'), Some(b'='), _) => Some((Punct::Le, 2)),
        (Some(b'>'), Some(b'='), _) => Some((Punct::Ge, 2)),
        (Some(b'&'), Some(b'&'), _) => Some((Punct::AndAnd, 2)),
        (Some(b'|'), Some(b'|'), _) => Some((Punct::OrOr, 2)),
        (Some(b'='), _, _) => Some((Punct::Assign, 1)),
        (Some(b'!'), _, _) => Some((Punct::Bang, 1)),
        (Some(b'<'), _, _) => Some((Punct::Lt, 1)),
        (Some(b'>'), _, _) => Some((Punct::Gt, 1)),
        (single, _, _) => single.copied().and_then(single_punct).map(|p| (p, 1)),
    }
}

/// The single-character punctuation.
fn single_punct(byte: u8) -> Option<Punct> {
    match byte {
        b';' => Some(Punct::Semi),
        b',' => Some(Punct::Comma),
        b'(' => Some(Punct::OpenParen),
        b')' => Some(Punct::CloseParen),
        b'{' => Some(Punct::OpenBrace),
        b'}' => Some(Punct::CloseBrace),
        b'[' => Some(Punct::OpenBracket),
        b']' => Some(Punct::CloseBracket),
        b':' => Some(Punct::Colon),
        b'?' => Some(Punct::Question),
        b'.' => Some(Punct::Dot),
        b'+' => Some(Punct::Plus),
        b'-' => Some(Punct::Minus),
        b'*' => Some(Punct::Star),
        b'/' => Some(Punct::Slash),
        b'%' => Some(Punct::Percent),
        _ => None,
    }
}

/// One string literal, the opening quote already under the index:
/// the escapes the dialect speaks resolve (`\\ \' \" \` \$ \n \r \t
/// \b \f \0 \uXXXX`), a `\` before the line's newline continues the
/// string across it, any other ASCII escape stands for its own
/// character, non-ASCII characters move through as data, and a
/// surrogate half refuses (a lone half is no string).
fn lex_string(bytes: &[u8], start: usize) -> Result<(String, usize), LexError> {
    let quote = bytes[start];
    let mut text = String::new();
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            // The string's end.
            quote_byte if quote_byte == quote => {
                return Ok((text, i + 1));
            }
            // An escape.
            b'\\' => {
                let Some(next) = bytes.get(i + 1) else {
                    return Err(err(
                        start,
                        "a string literal needs its closing quote (it ends at the \
                         source's end, still open)",
                    ));
                };
                i += 2;
                match next {
                    b'\'' => text.push('\''),
                    b'"' => text.push('"'),
                    b'\\' => text.push('\\'),
                    b'`' => text.push('`'),
                    b'$' => text.push('$'),
                    b'n' => text.push('\n'),
                    b'r' => text.push('\r'),
                    b't' => text.push('\t'),
                    b'b' => text.push('\u{8}'),
                    b'f' => text.push('\u{c}'),
                    b'0' => text.push('\0'),
                    // The line continuation: the escape folds the
                    // backslash and the newline away (and a `\
                    // \r\n` pair with it).
                    b'\n' => {}
                    b'\r' => {
                        if bytes.get(i) == Some(&b'\n') {
                            i += 1;
                        }
                    }
                    b'u' => {
                        // The check reaches to `i + 4 > len`: the
                        // four hex digits need all four bytes on
                        // hand.
                        if i + 4 > bytes.len() {
                            return Err(err(i - 2, "a \\u escape needs four hex digits"));
                        }
                        let digits = &bytes[i..(i + 4).min(bytes.len())];
                        let spelled = std::str::from_utf8(digits)
                            .map_err(|_| err(i - 2, "a \\u escape needs four hex digits"))?;
                        let value = u32::from_str_radix(spelled, 16)
                            .map_err(|_| err(i - 2, "a \\u escape needs four hex digits"))?;
                        if (0xD800..0xE000).contains(&value) {
                            return Err(err(
                                i - 2,
                                format!("a \\u escape cannot name a surrogate half (\\u{spelled})"),
                            ));
                        }
                        text.push(
                            char::from_u32(value)
                                .ok_or_else(|| err(i - 2, "a \\u escape names no character"))?,
                        );
                        i += 4;
                    }
                    // Any other ASCII escape is its own character
                    // (the dialect's identity escapes).
                    b' ' | b'!' | b'#' | b'%' | b'&' | b'(' | b')' | b'*' | b'+' | b',' | b'-'
                    | b'.' | b'/' | b':' | b';' | b'<' | b'=' | b'>' | b'?' | b'@' | b'['
                    | b']' | b'^' | b'_' | b'{' | b'|' | b'}' | b'~' => text.push(*next as char),
                    // The remaining lowercase/uppercase letters that
                    // are not the dialect's named escapes read the
                    // same way.
                    _ if next.is_ascii_graphic() => text.push(*next as char),
                    // A control byte after a backslash is not an
                    // escape the dialect reads.
                    other => {
                        return Err(err(
                            i - 2,
                            format!(
                                "the escape {} is not a string escape the dialect reads",
                                (*other as char).escape_default()
                            ),
                        ));
                    }
                }
            }
            // A raw newline inside a string is the unclosed-string
            // JavaScript never allows past.
            b'\n' => {
                return Err(err(
                    i,
                    "a string literal ends before the newline (the dialect speaks \
                     no multi-line strings; escape it with \\n)",
                ));
            }
            b'\r' => {
                return Err(err(
                    i,
                    "a string literal ends before the newline (the dialect speaks \
                     no multi-line strings; escape it with \\r)",
                ));
            }
            // Everything else is data; the bytes are UTF-8's lead
            // and continuation bytes, and the source is `&str` all
            // along, so ASCII-byte walking plus `push` on char
            // boundaries is right. Non-ASCII never starts an
            // escape, never ends a string.
            _ => {
                let spelled = std::str::from_utf8(&bytes[i..])
                    .map(|rest| rest.chars().next().unwrap().to_string())
                    .unwrap_or_else(|_| String::new());
                if spelled.is_empty() {
                    return Err(err(i, "the string's bytes are not valid UTF-8"));
                }
                text.push_str(&spelled);
                i += spelled.len();
            }
        }
    }
    Err(err(
        start,
        "a string literal needs its closing quote (the source ended while it was \
         open)",
    ))
}

/// One numeric literal: digits, an optional fraction `.digits`, an
/// optional exponent `e[+-]digits`. No leading `.` (that is the
/// member- access punctuation's), no `0x` (the dialect's numbers are
/// decimal).
fn lex_number(bytes: &[u8], start: usize) -> Result<(f64, usize), LexError> {
    let mut i = start;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    // A fraction only when a digit actually follows the dot (so
    // `12.method` reads member access, not a number).
    if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(|d| d.is_ascii_digit()) {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    // The exponent, `e` or `E`, with its optional sign.
    if matches!(bytes.get(i), Some(b'e') | Some(b'E')) {
        let mark = i;
        i += 1;
        if matches!(bytes.get(i), Some(b'+') | Some(b'-')) {
            i += 1;
        }
        if !bytes.get(i).is_some_and(|d| d.is_ascii_digit()) {
            return Err(err(
                mark,
                "an exponent needs its digits (1e2, not a bare 1e)",
            ));
        }
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    // Digits jammed against an identifier read wrong (`12abc` is
    // nothing the dialect speaks).
    if bytes
        .get(i)
        .is_some_and(|d| matches!(d, b'A'..=b'Z' | b'a'..=b'z' | b'_' | b'$'))
    {
        return Err(err(
            i,
            "a numeric literal is followed by identifier characters (put a space \
             between the number and the name, and hexadecimal 0x.. is not the \
             dialect)",
        ));
    }
    let text = std::str::from_utf8(&bytes[start..i])
        .map_err(|_| err(start, "the numeric literal's bytes are not UTF-8"))?;
    let number: f64 = text.parse().map_err(|_| {
        err(
            start,
            format!("the numeric literal {text:?} is out of range"),
        )
    })?;
    Ok((number, i))
}

#[cfg(test)]
mod tests;
