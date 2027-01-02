//! spiral_core::pattern — a small, dependency-free regular-expression
//! matcher for tool-approval rules and credential scrubbing (issue #3370).
//!
//! ADR-0001 D13 pins the allowed third-party crates to `serde`,
//! `serde_json` and `toml` (plus the Phase 5 signing pair), so the `regex`
//! crate cannot be pulled in. This module compiles a practical regex
//! subset — `^`, `$`, `.`, character classes `[a-z]` / `[^a-z]`, escapes
//! (`\d`, `\w`, `\s`, and their negations, plus escaped punctuation),
//! grouping `( ... )`, alternation `|`, quantifiers `*`, `+`, `?`,
//! `{m}`, `{m,}`, `{m,n}` (greedy and non-greedy `?` suffix), and a
//! leading `(?i)` case-insensitive flag — into an AST and matches it
//! left-to-right without backtracking into catastrophic states (a step
//! budget bounds every search).
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning.

#[derive(Debug, Clone, PartialEq)]
enum Ast {
    Empty,
    Byte(u8),
    Any,
    Class {
        ranges: Vec<(u8, u8)>,
        negated: bool,
    },
    Start,
    End,
    Seq(Vec<Ast>),
    Alt(Vec<Ast>),
    Repeat {
        node: Box<Ast>,
        min: usize,
        max: Option<usize>,
        greedy: bool,
    },
}

impl Ast {
    fn merge_literal_runs(&self) -> Vec<Vec<u8>> {
        // Merge adjacent single-byte literals inside sequences for longer needles.
        fn collect(node: &Ast, out: &mut Vec<Vec<u8>>) {
            match node {
                Ast::Seq(nodes) => {
                    let mut cur: Vec<u8> = Vec::new();
                    for n in nodes {
                        if let Ast::Byte(b) = n {
                            cur.push(*b);
                        } else {
                            if !cur.is_empty() {
                                out.push(std::mem::take(&mut cur));
                            }
                            collect(n, out);
                        }
                    }
                    if !cur.is_empty() {
                        out.push(cur);
                    }
                }
                Ast::Alt(branches) => {
                    for b in branches {
                        collect(b, out);
                    }
                }
                Ast::Repeat { node, min, .. } if *min > 0 => collect(node, out),
                _ => {}
            }
        }
        let mut runs = Vec::new();
        collect(self, &mut runs);
        runs
    }
}

/// A compiled pattern.
#[derive(Debug, Clone)]
pub struct Pattern {
    root: Ast,
    case_insensitive: bool,
    anchors: Vec<Vec<u8>>,
    /// Literal strings such that EVERY match contains at least one of
    /// them (`may_match` tests `.any`) — used as a fast pre-filter so
    /// non-secret text never enters backtracking at all.
    required_anchors: Vec<String>,
    /// Bytes that can start a match and whether the root can match empty.
    first_set: [bool; 256],
    nullable: bool,
    expr: String,
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    case_insensitive: bool,
}

#[derive(Debug, Clone)]
enum ParseError {
    Message(&'static str),
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn parse_alt(&mut self) -> Result<Ast, ParseError> {
        let mut branches = vec![self.parse_seq()?];
        while self.peek() == Some(b'|') {
            self.bump();
            branches.push(self.parse_seq()?);
        }
        Ok(if branches.len() == 1 {
            branches.pop().unwrap_or(Ast::Empty)
        } else {
            Ast::Alt(branches)
        })
    }

    fn parse_seq(&mut self) -> Result<Ast, ParseError> {
        let mut nodes = Vec::new();
        while let Some(b) = self.peek() {
            if b == b')' || b == b'|' {
                break;
            }
            nodes.push(self.parse_repeat()?);
        }
        Ok(match nodes.len() {
            0 => Ast::Empty,
            1 => nodes.pop().unwrap_or(Ast::Empty),
            _ => Ast::Seq(nodes),
        })
    }

    fn parse_repeat(&mut self) -> Result<Ast, ParseError> {
        let atom = self.parse_atom()?;
        let (min, max) = match self.peek() {
            Some(b'*') => {
                self.bump();
                (0, None)
            }
            Some(b'+') => {
                self.bump();
                (1, None)
            }
            Some(b'?') => {
                self.bump();
                (0, Some(1))
            }
            Some(b'{') => {
                let save = self.pos;
                self.bump();
                let mut digits = Vec::new();
                while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    digits.push(self.bump().unwrap_or_default());
                }
                if digits.is_empty() {
                    self.pos = save;
                    return Ok(atom);
                }
                let min: usize = std::str::from_utf8(&digits)
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .ok_or(ParseError::Message("invalid repeat count"))?;
                let max = match self.peek() {
                    Some(b'}') => Some(min),
                    Some(b',') => {
                        self.bump();
                        let mut d2 = Vec::new();
                        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                            d2.push(self.bump().unwrap_or_default());
                        }
                        if d2.is_empty() {
                            None
                        } else {
                            Some(
                                std::str::from_utf8(&d2)
                                    .ok()
                                    .and_then(|s| s.parse::<usize>().ok())
                                    .ok_or(ParseError::Message("invalid repeat max"))?,
                            )
                        }
                    }
                    _ => return Err(ParseError::Message("unclosed repeat brace")),
                };
                if self.bump() != Some(b'}') {
                    return Err(ParseError::Message("unclosed repeat brace"));
                }
                if max.is_some_and(|m| m < min) {
                    return Err(ParseError::Message("repeat max smaller than min"));
                }
                (min, max)
            }
            _ => return Ok(atom),
        };
        let greedy = if self.peek() == Some(b'?') {
            self.bump();
            false
        } else {
            true
        };
        Ok(Ast::Repeat {
            node: Box::new(atom),
            min,
            max,
            greedy,
        })
    }

    fn parse_atom(&mut self) -> Result<Ast, ParseError> {
        match self.bump() {
            Some(b'(') => {
                // Support non-capturing `(?:...)` as well as `(?i)` mid-pattern.
                if self.peek() == Some(b'?') {
                    self.bump();
                    match self.bump() {
                        Some(b':') => {}
                        Some(b'i') if self.peek() == Some(b')') => {
                            self.bump();
                            self.case_insensitive = true;
                            return Ok(Ast::Empty);
                        }
                        _ => return Err(ParseError::Message("unsupported group flag")),
                    }
                }
                let inner = self.parse_alt()?;
                if self.bump() != Some(b')') {
                    return Err(ParseError::Message("unclosed group"));
                }
                Ok(inner)
            }
            Some(b'[') => self.parse_class(),
            Some(b'.') => Ok(Ast::Any),
            Some(b'^') => Ok(Ast::Start),
            Some(b'$') => Ok(Ast::End),
            Some(b'\\') => self.parse_escape(false),
            Some(b')') => Err(ParseError::Message("unmatched closing parenthesis")),
            Some(b) => Ok(Ast::Byte(fold_byte(b, self.case_insensitive))),
            None => Err(ParseError::Message("unexpected end of pattern")),
        }
    }

    fn parse_escape(&mut self, in_class: bool) -> Result<Ast, ParseError> {
        let ci = self.case_insensitive;
        let b = self
            .bump()
            .ok_or(ParseError::Message("trailing backslash"))?;
        let class = |ranges: Vec<(u8, u8)>| Ast::Class {
            ranges,
            negated: false,
        };
        Ok(match b {
            b'd' => class(vec![(b'0', b'9')]),
            b'D' => Ast::Class {
                ranges: vec![(b'0', b'9')],
                negated: true,
            },
            b'w' => class(vec![(b'a', b'z'), (b'A', b'Z'), (b'0', b'9'), (b'_', b'_')]),
            b'W' => Ast::Class {
                ranges: vec![(b'a', b'z'), (b'A', b'Z'), (b'0', b'9'), (b'_', b'_')],
                negated: true,
            },
            b's' => class(vec![
                (b' ', b' '),
                (b'\t', b'\t'),
                (b'\n', b'\n'),
                (b'\r', b'\r'),
            ]),
            b'S' => Ast::Class {
                ranges: vec![(b' ', b' '), (b'\t', b'\t'), (b'\n', b'\n'), (b'\r', b'\r')],
                negated: true,
            },
            b'n' => Ast::Byte(b'\n'),
            b'r' => Ast::Byte(b'\r'),
            b't' => Ast::Byte(b'\t'),
            b'/' if !in_class => Ast::Byte(b'/'),
            other => Ast::Byte(fold_byte(other, ci)),
        })
    }

    fn parse_class(&mut self) -> Result<Ast, ParseError> {
        let mut negated = false;
        if self.peek() == Some(b'^') {
            self.bump();
            negated = true;
        }
        let mut ranges: Vec<(u8, u8)> = Vec::new();
        let mut first = true;
        loop {
            let Some(b) = self.peek() else {
                return Err(ParseError::Message("unclosed character class"));
            };
            if b == b']' && !first {
                self.bump();
                break;
            }
            first = false;
            self.bump();
            let lo = if b == b'\\' {
                match self.parse_escape(true)? {
                    Ast::Byte(c) => c,
                    Ast::Class {
                        ranges: r,
                        negated: sub_neg,
                    } => {
                        if sub_neg {
                            ranges.extend(invert_ranges(&r));
                        } else {
                            ranges.extend(r);
                        }
                        continue;
                    }
                    _ => return Err(ParseError::Message("bad class escape")),
                }
            } else {
                fold_byte(b, self.case_insensitive)
            };
            if self.peek() == Some(b'-') && self.bytes.get(self.pos + 1).is_some_and(|c| *c != b']')
            {
                self.bump();
                let hi_b = self.bump().ok_or(ParseError::Message("bad class range"))?;
                let hi = if hi_b == b'\\' {
                    match self.parse_escape(true)? {
                        Ast::Byte(c) => c,
                        _ => return Err(ParseError::Message("bad class range escape")),
                    }
                } else {
                    fold_byte(hi_b, self.case_insensitive)
                };
                ranges.push((lo.min(hi), lo.max(hi)));
            } else {
                ranges.push((lo, lo));
            }
        }
        if self.case_insensitive && !negated {
            let mut extra = Vec::new();
            for &(lo, hi) in &ranges {
                if lo.is_ascii_lowercase() || hi.is_ascii_lowercase() {
                    let up_lo = lo.to_ascii_uppercase();
                    let up_hi = hi.to_ascii_uppercase();
                    extra.push((up_lo, up_hi));
                }
            }
            ranges.extend(extra);
        }
        Ok(Ast::Class { ranges, negated })
    }
}

fn invert_ranges(ranges: &[(u8, u8)]) -> Vec<(u8, u8)> {
    let mut sorted = ranges.to_vec();
    sorted.sort_unstable();
    let mut out = Vec::new();
    let mut cursor: u32 = 0;
    for &(lo, hi) in &sorted {
        let lo = u32::from(lo);
        let hi = u32::from(hi);
        if lo > cursor {
            out.push(((cursor & 0xFF) as u8, ((lo - 1) & 0xFF) as u8));
        }
        cursor = cursor.max(hi + 1);
    }
    if cursor <= 255 {
        out.push((cursor as u8, 255));
    }
    out
}

/// Compute `(nullable, first_bytes)` for an AST node. Used to skip start
/// positions that cannot possibly begin a match in O(1) per byte.
fn first_info(node: &Ast, ci: bool) -> (bool, [bool; 256]) {
    let mut set = [false; 256];
    match node {
        Ast::Empty | Ast::Start | Ast::End => (true, set),
        Ast::Byte(b) => {
            let folded = fold_byte(*b, ci);
            set[folded as usize] = true;
            if ci {
                set[folded.to_ascii_uppercase() as usize] = true;
                set[folded.to_ascii_lowercase() as usize] = true;
            }
            (false, set)
        }
        Ast::Any => {
            for b in 0u16..=255 {
                if b != b'\n' as u16 {
                    set[b as usize] = true;
                }
            }
            (false, set)
        }
        Ast::Class { ranges, negated } => {
            for b in 0u16..=255 {
                if class_matches(ranges, *negated, b as u8, ci) {
                    set[b as usize] = true;
                }
            }
            (false, set)
        }
        Ast::Seq(nodes) => {
            let mut nullable_all = true;
            for n in nodes {
                let (nul, s) = first_info(n, ci);
                for i in 0..256 {
                    if s[i] {
                        set[i] = true;
                    }
                }
                if !nul {
                    nullable_all = false;
                    break;
                }
            }
            (nullable_all, set)
        }
        Ast::Alt(branches) => {
            let mut any_nullable = false;
            for b in branches {
                let (nul, s) = first_info(b, ci);
                any_nullable = any_nullable || nul;
                for i in 0..256 {
                    if s[i] {
                        set[i] = true;
                    }
                }
            }
            (any_nullable, set)
        }
        Ast::Repeat { node, min, .. } => {
            let (nul, s) = first_info(node, ci);
            (*min == 0 || nul, s)
        }
    }
}

/// Literal runs of `Byte` nodes sitting directly in a root `Seq` with
/// minimum repetition count 1 — every match of the pattern MUST contain
/// at least one of these runs. Never collects inside `Alt` (where another
/// branch may not contain it) or optional repeats.
/// `Some(alts)` means every non-empty match of `node` contains at least
/// one string of `alts` as a contiguous substring. Used to pre-filter
/// candidate text with fast `str::contains` before backtracking.
fn anchor_alternatives(node: &Ast) -> Option<Vec<Vec<u8>>> {
    match node {
        Ast::Byte(b) => Some(vec![vec![*b]]),
        Ast::Seq(nodes) => {
            // Direct literal runs of consecutive `Byte` children.
            let mut runs: Vec<Vec<u8>> = Vec::new();
            let mut cur: Vec<u8> = Vec::new();
            for n in nodes {
                if let Ast::Byte(b) = n {
                    cur.push(*b);
                } else if !cur.is_empty() {
                    runs.push(std::mem::take(&mut cur));
                }
            }
            if !cur.is_empty() {
                runs.push(cur);
            }
            runs.retain(|r| r.len() >= 2);
            let mut best: Option<Vec<Vec<u8>>> = None;
            let mut best_min = 0;
            if !runs.is_empty() {
                best_min = runs.iter().map(|r| r.len()).min().unwrap_or(0);
                best = Some(runs);
            }
            // Also consider anchors guaranteed by one child (e.g. an `Alt`
            // of literal keywords inside the sequence).
            for n in nodes {
                if matches!(n, Ast::Byte(_)) {
                    continue;
                }
                if let Some(alts) = anchor_alternatives(n) {
                    if alts.iter().all(|a| a.len() >= 2) {
                        let min_len = alts.iter().map(|a| a.len()).min().unwrap_or(0);
                        if min_len > best_min {
                            best_min = min_len;
                            best = Some(alts);
                        }
                    }
                }
            }
            best
        }
        Ast::Alt(branches) => {
            let mut union = Vec::new();
            for b in branches {
                let alts = anchor_alternatives(b)?;
                union.extend(alts);
            }
            if union.is_empty() {
                None
            } else {
                Some(union)
            }
        }
        Ast::Repeat { node, min, .. } if *min > 0 => anchor_alternatives(node),
        _ => None,
    }
}

fn fold_byte(b: u8, ci: bool) -> u8 {
    if ci {
        b.to_ascii_lowercase()
    } else {
        b
    }
}

struct Ctx {
    steps: usize,
    partial: bool,
    ci: bool,
}

const MAX_STEPS: usize = 500_000;

fn class_matches(ranges: &[(u8, u8)], negated: bool, b: u8, ci: bool) -> bool {
    let mut hit = ranges.iter().any(|&(lo, hi)| b >= lo && b <= hi);
    if !hit && ci {
        let alt = if b.is_ascii_lowercase() {
            b.to_ascii_uppercase()
        } else {
            b.to_ascii_lowercase()
        };
        hit = ranges.iter().any(|&(lo, hi)| alt >= lo && alt <= hi);
    }
    if negated {
        !hit
    } else {
        hit
    }
}

type Cont<'c> = &'c dyn Fn(usize, &mut Ctx) -> bool;

fn match_node(node: &Ast, pos: usize, text: &[u8], cont: Cont<'_>, ctx: &mut Ctx) -> bool {
    if ctx.steps == 0 {
        return false;
    }
    ctx.steps -= 1;
    match node {
        Ast::Empty => cont(pos, ctx),
        Ast::Byte(want) => {
            if pos >= text.len() {
                ctx.partial = true;
                false
            } else if fold_byte(text[pos], ctx.ci) == fold_byte(*want, ctx.ci) {
                cont(pos + 1, ctx)
            } else {
                false
            }
        }
        Ast::Any => {
            if pos >= text.len() {
                ctx.partial = true;
                false
            } else if text[pos] != b'\n' {
                cont(pos + 1, ctx)
            } else {
                false
            }
        }
        Ast::Class { ranges, negated } => {
            if pos >= text.len() {
                ctx.partial = true;
                false
            } else if class_matches(ranges, *negated, text[pos], ctx.ci) {
                cont(pos + 1, ctx)
            } else {
                false
            }
        }
        Ast::Start => {
            if pos == 0 {
                cont(pos, ctx)
            } else {
                false
            }
        }
        Ast::End => {
            if pos == text.len() {
                cont(pos, ctx)
            } else {
                false
            }
        }
        Ast::Seq(nodes) => match_seq(nodes, pos, text, cont, ctx),
        Ast::Alt(branches) => {
            for branch in branches {
                if match_node(branch, pos, text, cont, ctx) {
                    return true;
                }
            }
            false
        }
        Ast::Repeat {
            node,
            min,
            max,
            greedy,
        } => match_repeat(
            node,
            RepeatSpec {
                min: *min,
                max: *max,
                greedy: *greedy,
            },
            0,
            pos,
            text,
            cont,
            ctx,
        ),
    }
}

#[derive(Clone, Copy)]
struct RepeatSpec {
    min: usize,
    max: Option<usize>,
    greedy: bool,
}

fn match_seq(nodes: &[Ast], pos: usize, text: &[u8], cont: Cont<'_>, ctx: &mut Ctx) -> bool {
    if nodes.is_empty() {
        return cont(pos, ctx);
    }
    let rest = &nodes[1..];
    match_node(
        &nodes[0],
        pos,
        text,
        &|next: usize, ctx: &mut Ctx| match_seq(rest, next, text, cont, ctx),
        ctx,
    )
}

fn match_repeat(
    node: &Ast,
    spec: RepeatSpec,
    count: usize,
    pos: usize,
    text: &[u8],
    cont: Cont<'_>,
    ctx: &mut Ctx,
) -> bool {
    if ctx.steps == 0 {
        return false;
    }
    ctx.steps -= 1;
    let can_more = spec.max.is_none_or(|m| count < m);
    let tail = |p: usize, c: &mut Ctx| cont(p, c);
    let more = |p: usize, c: &mut Ctx| {
        if p == pos {
            // Zero-width body: never recurse on the same position.
            return false;
        }
        match_repeat(node, spec, count + 1, p, text, cont, c)
    };
    if spec.greedy {
        if can_more && match_node(node, pos, text, &more, ctx) {
            return true;
        }
        count >= spec.min && tail(pos, ctx)
    } else {
        if count >= spec.min && tail(pos, ctx) {
            return true;
        }
        can_more && match_node(node, pos, text, &more, ctx)
    }
}

impl Pattern {
    /// Compile a pattern string. Returns a human-readable error on a
    /// malformed expression (unclosed bracket/parenthesis, bad range).
    pub fn new(expr: &str) -> Result<Pattern, String> {
        let mut parser = Parser {
            bytes: expr.as_bytes(),
            pos: 0,
            case_insensitive: false,
        };
        if expr.starts_with("(?i)") {
            parser.pos = 4;
            parser.case_insensitive = true;
        }
        let mut root = parser
            .parse_alt()
            .map_err(|ParseError::Message(m)| format!("invalid pattern {expr:?}: {m}"))?;
        if parser.pos != parser.bytes.len() {
            return Err(format!(
                "invalid pattern {expr:?}: unexpected character at offset {}",
                parser.pos
            ));
        }
        if parser.case_insensitive {
            let mut ci_parser = Parser {
                bytes: expr.as_bytes(),
                pos: if expr.starts_with("(?i)") { 4 } else { 0 },
                case_insensitive: true,
            };
            root = ci_parser
                .parse_alt()
                .map_err(|ParseError::Message(m)| format!("invalid pattern {expr:?}: {m}"))?;
        }
        let mut anchors = root.merge_literal_runs();
        anchors.retain(|a| a.len() >= 2);
        anchors.sort_by_key(|a| std::cmp::Reverse(a.len()));
        anchors.dedup();
        let mut anchor_bytes = anchor_alternatives(&root).unwrap_or_default();
        if parser.case_insensitive {
            for a in &mut anchor_bytes {
                a.make_ascii_lowercase();
            }
        }
        anchor_bytes.retain(|a| a.len() >= 2);
        anchor_bytes.sort_by_key(|a| std::cmp::Reverse(a.len()));
        anchor_bytes.dedup();
        let required_anchors: Vec<String> = anchor_bytes
            .into_iter()
            .filter_map(|a| String::from_utf8(a).ok())
            .collect();
        let (nullable, first_set) = first_info(&root, parser.case_insensitive);
        Ok(Pattern {
            root,
            case_insensitive: parser.case_insensitive,
            anchors,
            required_anchors,
            first_set,
            nullable,
            expr: expr.to_string(),
        })
    }

    /// The original pattern expression.
    pub fn as_str(&self) -> &str {
        &self.expr
    }

    /// Literal anchor substrings of this pattern (used to spot the start
    /// of a partial secret split across output chunks).
    pub fn literal_anchors(&self) -> &[Vec<u8>] {
        &self.anchors
    }

    /// Fast negative pre-filter: false guarantees `find`/`find_all` find
    /// nothing (every match must contain at least one required anchor).
    pub fn may_match(&self, text: &str) -> bool {
        if self.required_anchors.is_empty() {
            return true;
        }
        if self.case_insensitive {
            let lower = text.to_ascii_lowercase();
            return self
                .required_anchors
                .iter()
                .any(|a| lower.contains(a.as_str()));
        }
        self.required_anchors
            .iter()
            .any(|a| text.contains(a.as_str()))
    }

    /// Whether `text` contains a match.
    pub fn is_match(&self, text: &str) -> bool {
        self.may_match(text) && self.find(text).is_some()
    }

    /// Leftmost match byte range `(start, end)`.
    pub fn find(&self, text: &str) -> Option<(usize, usize)> {
        if !self.may_match(text) {
            return None;
        }
        self.find_in(text.as_bytes(), 0)
    }

    fn find_in(&self, text: &[u8], from: usize) -> Option<(usize, usize)> {
        let mut start = from;
        loop {
            if start > text.len() || (start == text.len() && !self.nullable) {
                return None;
            }
            if start < text.len() && !self.nullable {
                let b = text[start];
                let in_set = self.first_set[b as usize]
                    || (self.case_insensitive && self.first_set[b.to_ascii_lowercase() as usize]);
                if !in_set {
                    start += 1;
                    while start < text.len() && (text[start] & 0xC0) == 0x80 {
                        start += 1;
                    }
                    continue;
                }
            }
            let mut ctx = Ctx {
                steps: MAX_STEPS,
                partial: false,
                ci: self.case_insensitive,
            };
            let found = std::cell::Cell::new(usize::MAX);
            let matched = match_node(
                &self.root,
                start,
                text,
                &|end, _ctx| {
                    found.set(end);
                    true
                },
                &mut ctx,
            );
            if matched {
                let end = found.get();
                if end != usize::MAX {
                    return Some((start, end));
                }
            }
            if start == text.len() {
                return None;
            }
            start += 1;
            while start < text.len() && (text[start] & 0xC0) == 0x80 {
                start += 1;
            }
        }
    }

    /// All non-overlapping matches left-to-right, as byte ranges.
    pub fn find_all(&self, text: &str) -> Vec<(usize, usize)> {
        if !self.may_match(text) {
            return Vec::new();
        }
        let bytes = text.as_bytes();
        let mut out = Vec::new();
        let mut pos = 0;
        while pos <= bytes.len() {
            match self.find_in(bytes, pos) {
                Some((s, e)) => {
                    out.push((s, e));
                    pos = if e > s { e } else { s.saturating_add(1) };
                }
                None => break,
            }
        }
        out
    }

    /// Whether `suffix` (non-empty) is a live prefix of a match that has
    /// not completed yet — i.e. more bytes appended to `suffix` could
    /// complete a match.
    pub fn is_partial_prefix(&self, suffix: &[u8]) -> bool {
        if suffix.is_empty() {
            return false;
        }
        let mut ctx = Ctx {
            steps: MAX_STEPS,
            partial: false,
            ci: self.case_insensitive,
        };
        let matched = match_node(&self.root, 0, suffix, &|_end, _ctx| true, &mut ctx);
        ctx.partial && !matched
    }

    /// Longest suffix of `text` that is a live partial match prefix,
    /// searched around this pattern's literal anchors (up to `max_len`
    /// bytes back). Used so a partial secret at a chunk boundary is never
    /// emitted as plain text.
    pub fn trailing_partial_start(&self, text: &[u8], max_len: usize) -> Option<usize> {
        let text_str = std::str::from_utf8(text).ok()?;
        let window = max_len.clamp(16, 128);
        let lower_bound = text.len().saturating_sub(window);
        let mut best: Option<usize> = None;
        for anchor in &self.anchors {
            let Ok(needle) = std::str::from_utf8(anchor) else {
                continue;
            };
            // `match_indices` uses std's fast substring scan instead of a
            // per-byte slice loop.
            for (idx, _) in text_str[lower_bound..].match_indices(needle) {
                let start = lower_bound + idx;
                if best.is_some_and(|b| start >= b) {
                    continue;
                }
                let cand = &text_str[start..];
                if cand.len() >= 2 && self.is_partial_prefix(cand.as_bytes()) {
                    best = Some(start);
                }
            }
        }
        best
    }
}
