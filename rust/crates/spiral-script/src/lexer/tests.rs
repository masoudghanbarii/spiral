//! The lexer's unit tests (issue #201).
use super::*;

fn puncts(source: &str) -> Vec<Punct> {
    lex(source)
        .expect("lexes")
        .into_iter()
        .filter_map(|token| match token {
            Token::Punct(p) => Some(p),
            // The identifiers, literals and the stream's end carry
            // no punctuation; the helper reads only punctuation.
            Token::Ident(_) | Token::Num(_) | Token::Str(_) | Token::Eof => None,
        })
        .collect()
}

#[test]
fn lexes_the_dialects_literals() {
    assert_eq!(
        lex("12 3.5 1e-3"),
        Ok(vec![
            Token::Num(12.0),
            Token::Num(3.5),
            Token::Num(0.001),
            Token::Eof
        ])
    );
    assert_eq!(
        lex(r#""a\"b" 'x\ny' "z""#).map(|t| t[..3].to_vec()),
        Ok(vec![
            Token::Str("a\"b".into()),
            Token::Str("x\ny".into()),
            Token::Str("z".into())
        ])
    );
}

#[test]
fn lexes_comments_and_punctuation() {
    assert_eq!(
        puncts("a === b != c <= d && e"),
        vec![Punct::TripleEq, Punct::TripleNe, Punct::Le, Punct::AndAnd]
    );
    // Line and block comments vanish.
    let tokens = lex("1; // trailing\n2 /* mid\nspan */;3").expect("lexes");
    assert_eq!(
        tokens,
        vec![
            Token::Num(1.0),
            Token::Punct(Punct::Semi),
            Token::Num(2.0),
            Token::Punct(Punct::Semi),
            Token::Num(3.0),
            Token::Eof
        ]
    );
}

#[test]
fn backticks_are_a_lex_error() {
    let error = lex("var s = `template`;").expect_err("backticks refused");
    assert!(error.reason.contains("template literals"));
}

#[test]
fn broken_literals_report_offsets() {
    assert!(lex("\"no closer").is_err());
    assert!(lex("'open\nnewline'")
        .expect_err("newline")
        .reason
        .contains("newline"));
    assert!(lex("12abc")
        .expect_err("digits then letters")
        .reason
        .contains("followed by"));
    assert!(lex("var /* open...")
        .expect_err("open block comment")
        .reason
        .contains("unterminated block"));
}

#[test]
fn unicode_moves_and_escapes_resolve() {
    // Non-string: any character outside the ASCII punctuation set is
    // an error with the character named...
    assert!(lex("…").is_err());
    // ...inside strings it is data, whole characters preserved.
    let tokens = lex("\"日本語\" '\\u65e5'").expect("lexes");
    assert_eq!(
        tokens[..2].to_vec(),
        vec![Token::Str("日本語".into()), Token::Str("日".into()),]
    );
    // A surrogate half is refused loudly.
    assert!(lex("\"\u{5c}ud800\"")
        .expect_err("surrogate")
        .reason
        .contains("surrogate"));
}
