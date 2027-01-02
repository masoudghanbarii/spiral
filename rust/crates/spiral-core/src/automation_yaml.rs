//! spiral_core::automation_yaml - a minimal, dependency-free YAML subset
//! reader/writer for automation documents (issue #101). ADR-0001 D13
//! forbids third-party YAML crates, so the declarative layer owns a small
//! block-style parser instead: nested mappings, block sequences, flow
//! sequences/maps, comments, and the scalar forms Spiral needs.
//!
//! The one hard requirement is *fidelity* (issue #101, handoff step 2):
//! `parse → serialize → parse` must be an identity for every document the
//! schema accepts. Explicit `0`, explicit `false`, explicit `null` and an
//! absent key are four different documents and stay four different
//! documents - that is why zero and false are never collapsed and why an
//! absent key is the *absence* of the key, never a default.

use serde::{Deserialize, Serialize};
use std::fmt;

/// A YAML value, in document order (mappings never reorder keys).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Yaml {
    /// `null`, `~`, or an empty value.
    Null,
    /// `true` / `false` - distinct from `0` and from `"true"` (issue #101).
    Bool(bool),
    /// An integer scalar - `0` stays an integer, not a bool (issue #101).
    Int(i64),
    /// A float scalar - `1.5`, `-0.25`, `1e3`.
    Float(f64),
    /// A string scalar (plain, single- or double-quoted).
    Str(String),
    /// A sequence (block `- ` or flow `[...]`).
    Seq(Vec<Yaml>),
    /// A mapping, keys in document order.
    Map(Vec<(String, Yaml)>),
}

impl Yaml {
    /// The map at this value, or an error naming the key path that is not
    /// a mapping.
    pub fn as_map(&self) -> Option<&Vec<(String, Yaml)>> {
        match self {
            Yaml::Map(entries) => Some(entries),
            _ => None,
        }
    }

    /// The sequence at this value.
    pub fn as_seq(&self) -> Option<&Vec<Yaml>> {
        match self {
            Yaml::Seq(items) => Some(items),
            _ => None,
        }
    }

    /// The string at this value.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Yaml::Str(s) => Some(s),
            _ => None,
        }
    }

    /// Whether this is a scalar (never a map or seq).
    pub fn is_scalar(&self) -> bool {
        !matches!(self, Yaml::Seq(_) | Yaml::Map(_))
    }

    /// The value at `key`, when this is a mapping that carries it.
    pub fn get(&self, key: &str) -> Option<&Yaml> {
        match self {
            Yaml::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// The `key` value of a mapping, as a scalar string (`Null` becomes
    /// `""`); scalars keep their canonical spelling.
    pub fn scalar_text(&self, key: &str) -> String {
        match self.get(key) {
            Some(Yaml::Str(s)) => s.clone(),
            Some(Yaml::Bool(b)) => b.to_string(),
            Some(Yaml::Int(i)) => i.to_string(),
            Some(Yaml::Float(f)) => format_float(*f),
            _ => String::new(),
        }
    }

    /// The `key` value of a mapping as a bool, with `default` when the key
    /// is absent or null. An explicit `false` stays `false` (issue #101).
    pub fn scalar_bool(&self, key: &str, default: bool) -> bool {
        match self.get(key) {
            Some(Yaml::Bool(b)) => *b,
            _ => default,
        }
    }
}

/// A parse or fidelity error, with the 1-based line where it happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YamlError {
    /// What went wrong, phrased for an operator.
    pub message: String,
    /// The 1-based source line, when known.
    pub line: Option<usize>,
}

impl fmt::Display for YamlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            Some(line) => write!(f, "line {}: {}", line, self.message),
            None => write!(f, "{}", self.message),
        }
    }
}

impl std::error::Error for YamlError {}

fn err(message: impl Into<String>, line: usize) -> YamlError {
    YamlError {
        message: message.into(),
        line: Some(line),
    }
}

// ------------------------------------------------------------------ parser

/// Parse one YAML document (the subset `serialize` emits, plus the plain
/// block/flow forms an operator would hand-write).
pub fn parse(text: &str) -> Result<Yaml, YamlError> {
    let mut lines = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        if raw.trim_start_matches(' ').starts_with('\t') {
            return Err(err("tabs are not allowed for indentation", index + 1));
        }
        let line = strip_comment(raw);
        if line.trim().is_empty() {
            continue;
        }
        if line.trim() == "---" {
            // A document-start marker before any content is fine; a second
            // one is a multi-document stream, which this reader refuses.
            if line.trim_start() == line.trim() && lines.is_empty() {
                continue;
            }
            return Err(err("multi-document streams are not supported", index + 1));
        }
        let indent = line.len() - line.trim_start().len();
        if line.trim_start().starts_with('\t') {
            return Err(err("tabs are not allowed for indentation", index + 1));
        }
        if line.trim_start().starts_with('\t') {
            return Err(err("tabs are not allowed for indentation", index + 1));
        }
        lines.push(Line {
            indent,
            number: index + 1,
            text: line.trim().to_string(),
        });
    }
    if lines.is_empty() {
        return Ok(Yaml::Null);
    }
    let mut reader = Reader { lines, pos: 0 };
    let first_indent = reader.lines[0].indent;
    let value = parse_block(&mut reader, first_indent, 0)?;
    if reader.pos < reader.lines.len() {
        let bad = &reader.lines[reader.pos];
        return Err(err(
            format!("unexpected content at indentation {}", bad.indent),
            bad.number,
        ));
    }
    Ok(value)
}

struct Line {
    indent: usize,
    number: usize,
    text: String,
}

struct Reader {
    lines: Vec<Line>,
    pos: usize,
}

fn parse_block(reader: &mut Reader, indent: usize, depth: usize) -> Result<Yaml, YamlError> {
    if depth > 64 {
        let bad = &reader.lines[reader.pos.min(reader.lines.len() - 1)];
        return Err(err("document nests too deeply", bad.number));
    }
    let Some(line) = reader.lines.get(reader.pos) else {
        return Ok(Yaml::Null);
    };
    if line.text.starts_with("- ") || line.text == "-" {
        parse_seq(reader, indent, depth)
    } else {
        parse_map(reader, indent, depth)
    }
}
fn parse_seq(reader: &mut Reader, indent: usize, depth: usize) -> Result<Yaml, YamlError> {
    let mut items = Vec::new();
    while let Some(line) = reader.lines.get(reader.pos) {
        if line.indent != indent {
            if line.indent < indent {
                break;
            }
            return Err(err("sequence item is indented inconsistently", line.number));
        }
        let body = if line.text == "-" {
            String::new()
        } else if let Some(rest) = line.text.strip_prefix("- ") {
            rest.to_string()
        } else {
            break;
        };
        reader.pos += 1;
        if body.is_empty() {
            // The item's content, if any, is the next deeper block.
            if reader
                .lines
                .get(reader.pos)
                .map(|next| next.indent > indent)
                .unwrap_or(false)
            {
                items.push(parse_block(
                    reader,
                    reader.lines[reader.pos].indent,
                    depth + 1,
                )?);
            } else {
                items.push(Yaml::Null);
            }
            continue;
        }
        // A compact item: `- key: value` or `- scalar`. When the body is a
        // mapping opener its remaining keys may sit as siblings on the next
        // lines, deeper than the dash by at least two.
        let item_indent = indent + (line.text.len() - body.len());
        items.push(parse_item(
            reader,
            &body,
            item_indent,
            depth + 1,
            line.number,
        )?);
    }
    Ok(Yaml::Seq(items))
}

/// Parse one sequence item: either a scalar or a mapping whose first key
/// came after the dash and whose other keys are neighbouring lines.
fn parse_item(
    reader: &mut Reader,
    body: &str,
    item_indent: usize,
    depth: usize,
    line_number: usize,
) -> Result<Yaml, YamlError> {
    match split_key(body, line_number)? {
        Some((key, rest)) => {
            let mut entries = Vec::new();
            push_entry(
                reader,
                &mut entries,
                key,
                rest,
                item_indent,
                line_number,
                depth,
            )?;
            // Sibling keys of this item sit at `item_indent` (or deeper
            // plain lines while the item's first key was indented).
            while let Some(next) = reader.lines.get(reader.pos) {
                if next.indent != item_indent || next.text.starts_with("- ") || next.text == "-" {
                    break;
                }
                let (key, rest) = match split_key(&next.text, next.number)? {
                    Some(pair) => pair,
                    None => break,
                };
                reader.pos += 1;
                push_entry(
                    reader,
                    &mut entries,
                    key,
                    rest,
                    item_indent,
                    next.number,
                    depth,
                )?;
            }
            Ok(Yaml::Map(entries))
        }
        None => {
            // Flow collection or scalar.
            parse_flow_or_scalar(body, line_number)
        }
    }
}

fn parse_map(reader: &mut Reader, indent: usize, depth: usize) -> Result<Yaml, YamlError> {
    let mut entries: Vec<(String, Yaml)> = Vec::new();
    while let Some(line) = reader.lines.get(reader.pos) {
        if line.indent < indent {
            break;
        }
        if line.indent > indent {
            return Err(err("mapping entry is indented inconsistently", line.number));
        }
        if line.text.starts_with("- ") || line.text == "-" {
            break;
        }
        let (key, rest) = match split_key(&line.text, line.number)? {
            Some(pair) => pair,
            None => {
                return Err(err(
                    "expected `key: value`, found a bare scalar",
                    line.number,
                ));
            }
        };
        let number = line.number;
        reader.pos += 1;
        push_entry(reader, &mut entries, key, rest, indent, number, depth)?;
    }
    Ok(Yaml::Map(entries))
}

/// Store one `key: rest` entry, reading a nested block when `rest` is
/// empty. `nxt_indent` is where sibling keys of this mapping live.
fn push_entry(
    reader: &mut Reader,
    entries: &mut Vec<(String, Yaml)>,
    key: String,
    rest: String,
    indent: usize,
    line: usize,
    depth: usize,
) -> Result<(), YamlError> {
    if rest.is_empty() {
        let next = reader.lines.get(reader.pos);
        // A key may own: a deeper block (map or sequence, the common
        // shape), a sequence at the SAME indent (`key:` then `- item`
        // at the parent's indent), or nothing (null).
        let deeper = next.map(|next| next.indent > indent).unwrap_or(false);
        let seq_same = next
            .map(|next| next.indent == indent && (next.text.starts_with("- ") || next.text == "-"))
            .unwrap_or(false);
        let value = if deeper {
            parse_block(reader, reader.lines[reader.pos].indent, depth + 1)?
        } else if seq_same {
            parse_seq(reader, indent, depth)?
        } else {
            Yaml::Null
        };
        entries.push((key, value));
        return Ok(());
    }
    let value = parse_flow_or_scalar(&rest, line)?;
    // An inline value owns its whole node; sibling keys continue at the
    // mapping's own indent (checked by parse_map / parse_item).
    entries.push((key, value));
    Ok(())
}

/// Split `key: rest` at the first top-level `: `. `None` when the text has
/// no mapping key at all (a scalar or a flow collection).
fn split_key(text: &str, line: usize) -> Result<Option<(String, String)>, YamlError> {
    let (key, rest) = match text.chars().next() {
        Some('[' | '{') => return Ok(None),
        Some(quote @ ('"' | '\'')) => {
            let Some(end) = closing_quote(text, quote) else {
                return Err(err("unterminated quoted scalar", line));
            };
            let Some(rest) = text[end..].trim_start().strip_prefix(':') else {
                return Ok(None);
            };
            (unquoted_text(&text[..end], line)?, rest)
        }
        _ => {
            let colon = text
                .match_indices(':')
                .map(|(at, _)| at)
                .find(|at| matches!(text.as_bytes().get(at + 1), None | Some(b' ')));
            let Some(colon) = colon else {
                return Ok(None);
            };
            (text[..colon].trim().to_string(), &text[colon + 1..])
        }
    };
    if key.is_empty() {
        return Err(err("empty mapping key", line));
    }
    Ok(Some((key, rest.trim_start().to_string())))
}

/// The byte after the quote that closes the one `text` opens with.
fn closing_quote(text: &str, quote: char) -> Option<usize> {
    let mut chars = text.char_indices().skip(1).peekable();
    while let Some((at, c)) = chars.next() {
        if quote == '"' && c == '\\' {
            chars.next();
        } else if c == quote {
            let doubled = quote == '\'' && chars.peek().is_some_and(|(_, next)| *next == quote);
            if !doubled {
                return Some(at + 1);
            }
            chars.next();
        }
    }
    None
}

/// Strip a trailing `# comment`, honouring quotes. `#` must start a token
/// (be at the line start or after a space) to be a comment.
fn strip_comment(raw: &str) -> String {
    without_comment(raw).to_string()
}

/// `raw` up to its comment. A quote opens only where a value starts, so the
/// apostrophe of `don't` is a letter.
pub(crate) fn without_comment(raw: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut closed = false;
    let mut before = ' ';
    // Whether a value may start here, and whether it is inside `[ ]`.
    let (mut starts, mut listed) = (true, false);
    for (at, c) in raw.char_indices() {
        if let Some(open) = quote {
            match c {
                _ if escaped => escaped = false,
                '\\' if open == '"' => escaped = true,
                _ if c == open => (quote, closed) = (None, true),
                _ => {}
            }
            before = c;
            continue;
        }
        // Two single quotes in a row are one, and the text goes on.
        let doubled = closed && c == '\'' && before == '\'';
        // `{"key":"value"}`: after a quoted key the colon needs no space.
        let keyed = closed && listed && c == ':';
        // The colon may stand apart from the key it closes.
        closed &= listed && c.is_whitespace();
        if doubled {
            quote = Some(c);
        } else if c.is_whitespace() {
            starts |= matches!(before, ':');
        } else if c == '#' && before.is_whitespace() {
            return &raw[..at];
        } else if starts && matches!(c, '"' | '\'') {
            (quote, starts) = (Some(c), false);
        } else if starts && matches!(c, '[' | '{') {
            listed = true;
        } else {
            let dash = starts && c == '-';
            starts = dash || keyed || (listed && matches!(c, ',' | '[' | '{'));
        }
        before = c;
    }
    raw
}

/// Parse an inline value: a flow sequence, a flow mapping or a scalar.
fn parse_flow_or_scalar(text: &str, line: usize) -> Result<Yaml, YamlError> {
    let trimmed = text.trim();
    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        let (value, used) = parse_flow(trimmed, line)?;
        if used < trimmed.chars().count() {
            return Err(err("unexpected text after the closing bracket", line));
        }
        return Ok(value);
    }
    if let Some(quote @ ('"' | '\'')) = trimmed.chars().next() {
        if closing_quote(trimmed, quote) != Some(trimmed.len()) {
            return Err(err("unexpected text around a quoted scalar", line));
        }
        return unquote(trimmed, line);
    }
    Ok(scalar(trimmed))
}

/// Parse one flow collection (`[...]` / `{...}`), returning the value and
/// how many characters were consumed.
fn parse_flow(text: &str, line: usize) -> Result<(Yaml, usize), YamlError> {
    let chars: Vec<char> = text.chars().collect();
    let (value, used) = flow_at(&chars, 0, line)?;
    Ok((value, used))
}

fn flow_at(chars: &[char], start: usize, line: usize) -> Result<(Yaml, usize), YamlError> {
    if start >= chars.len() {
        return Err(err("unterminated flow collection", line));
    }
    let opener = chars[start];
    let closer = match opener {
        '[' => ']',
        '{' => '}',
        _ => return Err(err("flow collection must start with [ or {", line)),
    };
    let mut index = start + 1;
    let mut items = Vec::new();
    let mut entries: Vec<(String, Yaml)> = Vec::new();
    loop {
        while index < chars.len() && chars[index].is_whitespace() {
            index += 1;
        }
        if index >= chars.len() {
            return Err(err("unterminated flow collection", line));
        }
        if chars[index] == closer {
            index += 1;
            break;
        }
        let value;
        if opener == '{' {
            // `key: value` - the colon may be adjacent to the key.
            let mut end = index;
            let mut in_single = false;
            let mut in_double = false;
            while end < chars.len() {
                match chars[end] {
                    '\'' if !in_double => in_single = !in_single,
                    '"' if !in_single => in_double = !in_double,
                    ':' if !in_single && !in_double => break,
                    _ => {}
                }
                end += 1;
            }
            if end >= chars.len() {
                return Err(err("unterminated flow mapping entry", line));
            }
            let key_text: String = chars[index..end].iter().collect();
            let key = key_text.trim();
            let key = match key.chars().next() {
                Some('"') | Some('\'') => unquoted_text(key, line)?,
                _ => key.to_string(),
            };
            index = end + 1;
            while index < chars.len() && chars[index].is_whitespace() {
                index += 1;
            }
            let (v, used) = flow_scalar_at(chars, index, line)?;
            value = v;
            index += used;
            entries.push((key, value.clone()));
        } else {
            let (v, used) = flow_scalar_at(chars, index, line)?;
            value = v;
            index += used;
            items.push(value.clone());
        }
        while index < chars.len() && chars[index].is_whitespace() {
            index += 1;
        }
        match chars.get(index) {
            Some(',') => index += 1,
            Some(&c) if c == closer => {
                index += 1;
                break;
            }
            _ => {
                return Err(err(
                    "expected `,` or the closing bracket in flow collection",
                    line,
                ))
            }
        }
    }
    let value = if opener == '[' {
        Yaml::Seq(items)
    } else {
        Yaml::Map(entries)
    };
    Ok((value, index - start))
}

/// One flow-item scalar or nested collection.
fn flow_scalar_at(chars: &[char], start: usize, line: usize) -> Result<(Yaml, usize), YamlError> {
    if start >= chars.len() {
        return Err(err("a flow item is missing", line));
    }
    match chars[start] {
        '[' | '{' => flow_at(chars, start, line),
        '\'' | '"' => {
            let quote = chars[start];
            let mut end = start + 1;
            while end < chars.len() {
                if quote == '\'' && chars[end] == '\'' {
                    if chars.get(end + 1) == Some(&'\'') {
                        end += 2;
                        continue;
                    }
                    break;
                }
                if quote == '"' && chars[end] == '\\' {
                    end += 2;
                    continue;
                }
                if chars[end] == quote {
                    break;
                }
                end += 1;
            }
            if end >= chars.len() {
                return Err(err("unterminated quoted string", line));
            }
            let text: String = chars[start..=end].iter().collect();
            Ok((unquote(&text, line)?, end + 1 - start))
        }
        _ => {
            let mut end = start;
            // A colon ends a word only before a space: `scope:github-pr` is one.
            while end < chars.len() && !matches!(chars[end], ',' | ']' | '}') {
                if chars[end] == ':' && chars.get(end + 1).is_none_or(|c| *c == ' ') {
                    break;
                }
                end += 1;
            }
            let text: String = chars[start..end].iter().collect();
            Ok((scalar(text.trim()), end - start))
        }
    }
}

/// Unquote a quoted scalar and unescape it, as text (for mapping keys).
fn unquoted_text(text: &str, line: usize) -> Result<String, YamlError> {
    match unquote(text, line)? {
        Yaml::Str(s) => Ok(s),
        _ => Ok(String::new()),
    }
}

/// Unquote a quoted scalar and unescape it.
fn unquote(text: &str, line: usize) -> Result<Yaml, YamlError> {
    let first = text
        .chars()
        .next()
        .ok_or_else(|| err("empty scalar", line))?;
    debug_assert!(first == '\'' || first == '"');
    // By bytes: both quotes are one byte, whatever stands between them.
    let body = text
        .strip_prefix(first)
        .and_then(|rest| rest.strip_suffix(first))
        .ok_or_else(|| err("unterminated quoted scalar", line))?;
    if first == '\'' {
        return Ok(Yaml::Str(body.replace("''", "'")));
    }
    let mut out = String::new();
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('\\') => out.push('\\'),
            Some('"') => out.push('"'),
            Some(other) => {
                return Err(err(format!("unknown escape `\\{other}`"), line));
            }
            None => return Err(err("unterminated escape", line)),
        }
    }
    Ok(Yaml::Str(out))
}

/// Typify a plain scalar: bool, int, float, null, or string.
fn scalar(text: &str) -> Yaml {
    match text {
        "" | "null" | "Null" | "NULL" | "~" => return Yaml::Null,
        "true" | "True" | "TRUE" => return Yaml::Bool(true),
        "false" | "False" | "FALSE" => return Yaml::Bool(false),
        _ => {}
    }
    if let Ok(i) = text.parse::<i64>() {
        return Yaml::Int(i);
    }
    if let Ok(f) = text.parse::<f64>() {
        if looks_like_float(text) {
            return Yaml::Float(f);
        }
    }
    Yaml::Str(text.to_string())
}

/// Whether a plain scalar is float-shaped at all (so `1e3` parses as float
/// and words like `inf` stay strings).
fn looks_like_float(text: &str) -> bool {
    let body = text.strip_prefix(['+', '-']).unwrap_or(text);
    if body.is_empty() || !body.starts_with(|c: char| c.is_ascii_digit()) {
        return false;
    }
    body.contains('.') || body.contains('e') || body.contains('E')
}

// --------------------------------------------------------------- serializer

/// Serialize a value back to YAML text. Deterministic: keys keep their
/// order, and scalars are quoted exactly when required, so
/// `parse(serialize(parse(doc))) == parse(doc)` for any accepted document.
pub fn serialize(value: &Yaml) -> String {
    let mut out = String::new();
    emit_block(value, 0, &mut out, false);
    out
}

/// Emit `value` as a block at `indent`. `dash_awaiting` means the caller
/// has just written the `-` of a sequence item and the first line must
/// continue inline after it.
fn emit_block(value: &Yaml, indent: usize, out: &mut String, dash_awaiting: bool) {
    let pad = " ".repeat(indent);
    match value {
        Yaml::Map(entries) if !entries.is_empty() => {
            for (index, (key, inner)) in entries.iter().enumerate() {
                if index == 0 {
                    if dash_awaiting {
                        out.push(' ');
                    } else {
                        out.push_str(&pad);
                    }
                } else {
                    out.push_str(&pad);
                }
                out.push_str(&quote_key(key));
                out.push(':');
                emit_after_colon(inner, indent, out);
            }
        }
        Yaml::Seq(items) if !items.is_empty() => {
            for (index, item) in items.iter().enumerate() {
                if index == 0 && dash_awaiting {
                    out.push(' ');
                } else {
                    out.push_str(&pad);
                }
                out.push('-');
                emit_after_dash(item, indent, out);
            }
        }
        scalar => {
            out.push_str(&pad);
            out.push_str(&render_scalar(scalar));
            out.push('\n');
        }
    }
}

/// Emit the value standing after `key: ...`.
fn emit_after_colon(value: &Yaml, indent: usize, out: &mut String) {
    match value {
        Yaml::Map(entries) if !entries.is_empty() => {
            out.push('\n');
            emit_block(value, indent + 2, out, false);
        }
        Yaml::Seq(items) if !items.is_empty() => {
            out.push('\n');
            emit_block(value, indent + 2, out, false);
        }
        Yaml::Map(_) => out.push_str(" {}\n"),
        Yaml::Seq(_) => out.push_str(" []\n"),
        scalar => {
            out.push(' ');
            out.push_str(&render_scalar(scalar));
            out.push('\n');
        }
    }
}

/// Emit one sequence item: the caller has written the dash, and map items
/// continue compactly on the dash's line (`- name: sweep`, keys of the
/// map then align under the first key).
fn emit_after_dash(value: &Yaml, indent: usize, out: &mut String) {
    match value {
        Yaml::Map(entries) if !entries.is_empty() => {
            emit_block(value, indent + 2, out, true);
        }
        Yaml::Seq(items) if !items.is_empty() => {
            emit_block(value, indent + 2, out, true);
        }
        Yaml::Map(_) => out.push_str(" {}\n"),
        Yaml::Seq(_) => out.push_str(" []\n"),
        scalar => {
            out.push(' ');
            out.push_str(&render_scalar(scalar));
            out.push('\n');
        }
    }
}

fn render_scalar(value: &Yaml) -> String {
    match value {
        Yaml::Null => "null".to_string(),
        Yaml::Bool(b) => b.to_string(),
        Yaml::Int(i) => i.to_string(),
        Yaml::Float(f) => format_float(*f),
        Yaml::Str(s) => quote_text(s),
        _ => unreachable!("render_scalar on a collection"),
    }
}

/// Floats render with a decimal point or exponent so a float never reads
/// back as an int (`1` would parse as `Yaml::Int`).
fn format_float(f: f64) -> String {
    if f.is_nan() || f.is_infinite() {
        // Not representable in the subset; degrade to null, never to a lie.
        return "null".to_string();
    }
    let text = format!("{f}");
    if text.contains('.') || text.contains('e') || text.contains('E') {
        // `-0.0` keeps its sign; `1e21` prints as `1e21`.
        if text.parse::<f64>() == Ok(f) {
            return text;
        }
    }
    format!("{f:?}").trim_end_matches("f64").to_string()
}

fn quote_key(key: &str) -> String {
    let plain = key
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '@' | ' '));
    let colonish = key.contains(": ") || key.ends_with(':') || key.starts_with('#');
    let looks_scalar = matches!(
        scalar(key),
        Yaml::Bool(_) | Yaml::Int(_) | Yaml::Float(_) | Yaml::Null
    );
    let leads = key == "-" || key.starts_with("- ") || key.trim() != key;
    if plain && !colonish && !looks_scalar && !leads && !key.is_empty() {
        return key.to_string();
    }
    format!("'{}'", key.replace('\'', "''"))
}

/// Quote a string scalar only when plain rendering would read back as
/// something else (empty, a bool/int/float/null, leading specials...).
fn quote_text(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let bare_ok = !matches!(
        scalar(s),
        Yaml::Bool(_) | Yaml::Int(_) | Yaml::Float(_) | Yaml::Null
    ) && !s.starts_with([
        ' ', '&', '*', '-', '?', '!', '|', '>', '%', '@', '`', '"', '\'', '[', ']', '{', '}', ',',
        '#',
    ]) && !s.contains(": ")
        && !s.contains(" #")
        && !s.ends_with(':')
        && !s.contains('\n')
        && !s.contains('\t')
        && s.trim() == s;
    if bare_ok {
        return s.to_string();
    }
    let has_special = s.chars().any(|c| matches!(c, '\'' | '\n' | '\t' | '\\'));
    if has_special {
        // The reader works line by line, so a newline is written `\n`.
        format!(
            "\"{}\"",
            s.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\t', "\\t")
                .replace('\n', "\\n")
        )
    } else {
        format!("'{}'", s.replace('\'', "''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_of_the_automation_shape() {
        let text = "version: 1\nautomations:\n  - name: sweep\n    enabled: true\n    settings:\n      depth: 0\n      dry_run: false\n      label: sweep\n";
        let doc = parse(text).unwrap();
        let rendered = serialize(&doc);
        let again = parse(&rendered)
            .unwrap_or_else(|e| panic!("re-parse failed: {e}\nrendered:\n{rendered}"));
        assert_eq!(doc, again);
    }

    #[test]
    fn zero_false_and_null_stay_distinct() {
        let text = "settings:\n  depth: 0\n  dry_run: false\n  label: '0'\n  gone: null\n";
        let doc = parse(text).unwrap();
        let settings = doc.get("settings").unwrap();
        assert_eq!(settings.get("depth"), Some(&Yaml::Int(0)));
        assert_eq!(settings.get("dry_run"), Some(&Yaml::Bool(false)));
        assert_eq!(settings.get("label"), Some(&Yaml::Str("0".into())));
        assert_eq!(settings.get("gone"), Some(&Yaml::Null));
        assert_eq!(settings.get("absent"), None);
    }

    #[test]
    fn flow_collections_and_comments_parse() {
        let text = "list: [gh, crate] # trailing\nmap: {a: 1, b: two}\n";
        let doc = parse(text).unwrap();
        assert_eq!(
            doc.get("list").unwrap().as_seq().unwrap(),
            &[Yaml::Str("gh".into()), Yaml::Str("crate".into())]
        );
        assert_eq!(
            doc.get("map").unwrap().get("b"),
            Some(&Yaml::Str("two".into()))
        );
        let tight = parse(r##"a: {"k":"x # y"}  # why"##);
        let tight = tight
            .as_ref()
            .ok()
            .and_then(|map| map.get("a")?.get("k")?.as_str());
        assert_eq!(tight, Some("x # y"));
        let apart = parse(r##"a: {"k" :"x # y"}"##);
        assert_eq!(apart.as_ref(), parse(r##"a: {"k": "x # y"}"##).as_ref());
    }

    #[test]
    fn tabs_and_second_documents_are_refused() {
        assert!(parse("a:\n\tb: 1\n").is_err());
        assert!(parse("a: 1\n---\nb: 2\n").is_err());
    }
}
