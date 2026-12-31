//! spiral_core::cmd_safety - the command execution safety layer (issue
//! #285). A run has hung on its own poll: an agent that waits for a
//! background job by searching the process table for a name matches the
//! search text in its own command line, finds itself, and waits forever.
//! This module is the guard's contract, in pure logic (ADR-0001 D2: no
//! I/O, no clock, no process spawning - the shell lives elsewhere):
//!
//!   * **[CommandVerdict]/[inspect]** - one command, one verdict: allow,
//!     reject (with the reason and the safe alternatives) or rewrite (to
//!     a provably self-match-free form, or wrapped in the finite command
//!     deadline). A self-match is *proved*, never guessed: a plain-literal
//!     search token that occurs exactly once in the command line can be
//!     bracket-guarded (`foo` → `[f]oo`) so the pattern can no longer
//!     match the poller's own argv; a token that occurs more than once
//!     (or still matches after the rewrite) cannot be fixed mechanically
//!     and is rejected, pointing at the completion handles instead.
//!   * **[wrap_deadline]/[DEFAULT_COMMAND_DEADLINE_SECS]** - the finite
//!     wall-clock bound every blocking command carries (`timeout <n> sh
//!     -c '…'`), so even a safe pattern that hangs for another reason
//!     still ends.
//!   * **completion handles are the safe alternative** - `wait $!`, PID
//!     files + `kill -0`, sentinel files: commands the guard never flags
//!     (the recognition tests pin this), the signal that completed work
//!     need not run again.
//!   * **[scan_transcript]/[guard_spans_for_attempt]** - the run
//!     transcript's shell commands, scanned verdict by verdict, and the
//!     `command_safety_intervention` spans the trace store gets for every
//!     intervention (issue #285's trace requirement), so a safety rule a
//!     run met is evidence, not folklore.
//!   * **[contract_block]** - the prompt-side half of the layer: the
//!     rules the agent reads before it issues a single command, with the
//!     run's configured deadline spelt in. Prevention and recording -
//!     one module, one deadline source.

use crate::span::{span_id, ItemRef, Span, Stage};
use crate::transcript::{parse_transcript_line, Block};
use serde_json::{json, Map};

/// The finite wall-clock deadline a command carries when nothing else was
/// configured (issue #285): five minutes, sized so a wait the agent
/// already wraps itself still fits and a hung poll ends long before a
/// whole run attempt would.
pub const DEFAULT_COMMAND_DEADLINE_SECS: u64 = 300;

/// The kind the trace store records for every intervention the guard
/// makes or sees (issue #285).
pub const INTERVENTION_KIND: &str = "command_safety_intervention";

/// The span source the intervention spans stamp (issue #285).
pub const COMMAND_SAFETY_SOURCE: &str = "cmd_guard";

/// The transcript step titles the guard scans for shell commands: the
/// parser names a JSON line after its `tool` field, and `bash` is the
/// shell a run's agent speaks. Only these are commands; prose never is.
const COMMAND_TOOLS: &[&str] = &["bash"];

/// The most findings one attempt's scan may yield (issue #285's bounded
/// record): a transcript gone pathological cannot flood the trace store -
/// the rest is dropped, count first.
pub const MAX_FINDINGS_PER_ATTEMPT: usize = 25;

/// The most self-match rewrite passes one command may take (issue #285):
/// each pass guards one more search occurrence, and the count of searches
/// in one command line is small; the bound keeps a pathological command
/// from cycling forever.
const MAX_REWRITE_PASSES: usize = 8;

/// One command's fate under the guard (issue #285). `Allow` means no
/// rule fired - including every recognized completion-handle wait. The
/// other two carry the human-readable reason the span records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandVerdict {
    /// No rule fired; the command may run as it stands.
    Allow,
    /// The command cannot be made safe mechanically and must not run:
    /// `reason` names the rule and the safe alternatives (job handles,
    /// PID files, sentinel files, the deadline).
    Reject {
        /// Why the command was refused.
        reason: String,
    },
    /// The command was rewritten to a safe equivalent: `reason` is the
    /// rule, `command` the replacement the dispatcher runs instead.
    Rewrite {
        /// Why the command was rewritten.
        reason: String,
        /// The safe equivalent.
        command: String,
    },
}

impl CommandVerdict {
    /// Whether this verdict intervened (anything but allow).
    pub fn intervened(&self) -> bool {
        !matches!(self, CommandVerdict::Allow)
    }

    /// The verdict's reason, when it intervened.
    pub fn reason(&self) -> Option<&str> {
        match self {
            CommandVerdict::Allow => None,
            CommandVerdict::Reject { reason } | CommandVerdict::Rewrite { reason, .. } => {
                Some(reason)
            }
        }
    }

    /// The rewritten command, exactly when the verdict is a rewrite.
    pub fn replacement(&self) -> Option<&str> {
        match self {
            CommandVerdict::Rewrite { command, .. } => Some(command),
            _ => None,
        }
    }
}

// --------------------------------------------------------------- verdict

/// Judge one shell command the way the layer judges every one (issue
/// #285). One command may trip both rules at once - a self-matching poll
/// inside a deadline-less loop - so the checks compose: the self-match
/// pass runs to its fixpoint first (each pass guards one more search
/// occurrence), and the deadline pass judges the (possibly rewritten)
/// result. Every intervening reason joined lands on the one verdict.
pub fn inspect(command: &str) -> CommandVerdict {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return CommandVerdict::Allow;
    }
    if writes_canon(trimmed) {
        return CommandVerdict::Reject {
            reason: CANON_REFUSAL.to_string(),
        };
    }
    let mut current = trimmed.to_string();
    let mut reasons: Vec<String> = Vec::new();
    for _ in 0..MAX_REWRITE_PASSES {
        let mut intervened = false;
        for occurrence in search_occurrences(&current) {
            match occurrence.verdict_for(&current) {
                CommandVerdict::Reject { reason } => return CommandVerdict::Reject { reason },
                CommandVerdict::Rewrite { reason, command } => {
                    reasons.push(reason);
                    current = command;
                    intervened = true;
                    break;
                }
                CommandVerdict::Allow => continue,
            }
        }
        if !intervened {
            break;
        }
    }
    let reason = if reasons.is_empty() {
        None
    } else {
        Some(reasons.join("; "))
    };
    with_deadline(&current, DEFAULT_COMMAND_DEADLINE_SECS, reason)
}

/// Why a canon write is refused (issue #5220).
const CANON_REFUSAL: &str = "the canon is written by people: an agent run never runs \
     `spiral canon add` or writes `memory/canon.jsonl`";

/// Whether a command adds to the canon, by the CLI or through its file. A
/// deterrent read off the command's text, not a boundary.
fn writes_canon(command: &str) -> bool {
    let words: Vec<&str> = command
        .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ';' | '&' | '|' | '(' | ')'))
        .filter(|word| !word.is_empty())
        .collect();
    let adds = words.windows(2).any(|pair| pair == ["canon", "add"]) && command.contains("spiral");
    let names_file = command.contains("canon.jsonl");
    let writes = command.contains('>')
        || words.iter().any(|word| {
            let name = word.rsplit('/').next().unwrap_or(word);
            matches!(
                name,
                "tee"
                    | "cp"
                    | "mv"
                    | "rm"
                    | "ln"
                    | "dd"
                    | "sed"
                    | "truncate"
                    | "install"
                    | "python"
                    | "python3"
                    | "perl"
                    | "ruby"
                    | "node"
            )
        });
    adds || (names_file && writes)
}

/// The deadline half of [`inspect`], on any command: an already-`timeout`
///-prefixed command passes; a `while`/`until` loop that sleeps without a
/// bound is wrapped (a self-match there is impossible by construction, a
/// hang is not); everything else runs as it stands. `reason` is the
/// self-match reason a rewrite already produced, joined when both rules
/// fired.
fn with_deadline(command: &str, deadline_secs: u64, reason: Option<String>) -> CommandVerdict {
    if starts_with_timeout(command) || !is_unbounded_poll_loop(command) {
        return match reason {
            Some(reason) => CommandVerdict::Rewrite {
                reason,
                command: command.to_string(),
            },
            None => CommandVerdict::Allow,
        };
    }
    let wrapped = wrap_deadline(command, deadline_secs);
    let deadline_reason = format!(
        "unbounded poll loop wrapped with the {deadline_secs}s command deadline \
         - waiting must end on its own: use `wait $!`, a PID file with \
         `kill -0`, or a sentinel file"
    );
    let reason = match reason {
        Some(self_match) => format!("{self_match}; {deadline_reason}"),
        None => deadline_reason,
    };
    CommandVerdict::Rewrite {
        reason,
        command: wrapped,
    }
}

// ------------------------------------------------------------ self-match

/// One process-table search the guard found in a command line (issue
/// #285): the verbatim pattern token and where it sits, plus whether the
/// search reads full command lines (`pgrep`/`pkill -f` - the only mode
/// where the poller's own argv is in scope; a plain `pgrep name` matches
/// process *names*, and the poller's name is `pgrep` or the shell's,
/// never the pattern).
struct SearchOccurrence {
    /// The verbatim pattern token as written, quotes included - what a
    /// rewrite splices out.
    raw: String,
    /// The token's byte range in the command line.
    range: (usize, usize),
    /// Whether the search reads full command lines (the `-f` mode).
    full_cmdline: bool,
}

impl SearchOccurrence {
    /// The pattern the tool matches - the token with its quotes stripped.
    fn pattern(&self) -> &str {
        strip_quotes(&self.raw)
    }

    /// This occurrence's verdict against the whole command line: a
    /// provable self-match is rewritten when the bracket guard provably
    /// ends it, refused when it cannot, and allowed when the pattern was
    /// already self-safe or too unproven (a regex, a variable, a pattern
    /// file - nothing to prove anything against) to judge.
    fn verdict_for(&self, command: &str) -> CommandVerdict {
        let pattern = self.pattern();
        // An already-guarded pattern (`'[f]oo'`) carries its own defence;
        // the one failure it can still meet is the class matching some
        // plain occurrence elsewhere in the same line (`[f]oo` … echo
        // foo). Everything unprovable passes: inventing a refusal from a
        // `.` or a `$PAT` would be a false positive, not a guard.
        if let Some((class_char, rest)) = single_char_class_guard(pattern) {
            return if class_matches(class_char, rest, command) {
                CommandVerdict::Reject {
                    reason: self.reject_reason(command),
                }
            } else {
                CommandVerdict::Allow
            };
        }
        if !is_plain_literal(pattern) || !self.provable_scope(command) {
            return CommandVerdict::Allow;
        }
        let count = literal_count(pattern, command);
        if count <= 1 {
            // One occurrence - the search token itself - or none (the
            // written form carries escapes the shell strips before the
            // tool ever sees them): judged by the bracket-guard rewrite
            // below, or already unmatched.
            return self.occurrence_verdict(command);
        }
        CommandVerdict::Reject {
            reason: self.reject_reason(command),
        }
    }

    /// The verdict for a plain-literal pattern that occurs at most once -
    /// the search token itself: bracket-guard it and prove the guarded
    /// form no longer matches the command line; if the proof fails the
    /// command is a reject, not a guess.
    fn occurrence_verdict(&self, command: &str) -> CommandVerdict {
        let pattern = self.pattern();
        let count = literal_count(pattern, command);
        if count == 0 {
            return CommandVerdict::Allow;
        }
        let Some(guarded) = bracket_guard(pattern) else {
            return CommandVerdict::Reject {
                reason: self.reject_reason(command),
            };
        };
        let Some((class_char, rest)) = single_char_class_guard(&guarded) else {
            return CommandVerdict::Reject {
                reason: self.reject_reason(command),
            };
        };
        let mut rewritten = String::with_capacity(command.len() + guarded.len() + 2);
        rewritten.push_str(&command[..self.range.0]);
        // Quoted: a bare `[f]oo` would glob against the working
        // directory and the guard could glob away its own defence.
        rewritten.push('\'');
        rewritten.push_str(&guarded);
        rewritten.push('\'');
        rewritten.push_str(&command[self.range.1..]);
        if class_matches(class_char, rest, &rewritten) {
            return CommandVerdict::Reject {
                reason: self.reject_reason(command),
            };
        }
        CommandVerdict::Rewrite {
            reason: format!(
                "self-matching {} search rewritten to the bracket guard \
                 `'{guarded}'` - the guarded form cannot match its own command \
                 line; prefer a completion handle (job `wait $!`, PID file with \
                 `kill -0`, sentinel file)",
                family(self.full_cmdline)
            ),
            command: rewritten,
        }
    }

    /// The refusal's shared shape (issue #285): the rule, the proof and
    /// the safe alternatives.
    fn reject_reason(&self, command: &str) -> String {
        let pattern = self.pattern();
        let count = literal_count(pattern, command);
        format!(
            "self-matching {} search: the search text `{pattern}` occurs {count} \
             times in this command line, so the poll matches its own invocation \
             and waits forever, and no mechanical rewrite can provably fix it; \
             wait on a completion handle instead (`wait $!`, a PID file with \
             `kill -0`, a sentinel file)",
            family(self.full_cmdline)
        )
    }

    /// Whether the occurrence's pattern can be *proven* against the
    /// command line: a search glued to a pipe or alternation
    /// (`grep foo|xargs`, `pgrep foo|bar`) has a pattern the tokenizer
    /// cannot pin - it passes unjudged; the deadline pass still bounds
    /// whatever it waits on. (Inverted greps never reach here: [`grep_after`]
    /// drops them before an occurrence exists.)
    fn provable_scope(&self, command: &str) -> bool {
        if self.raw.contains('|') {
            return false;
        }
        let glued_before = command[..self.range.0]
            .chars()
            .next_back()
            .is_some_and(|c| c == '|');
        let glued_after = command[self.range.1..]
            .chars()
            .next()
            .is_some_and(|c| c == '|');
        !(glued_before || glued_after)
    }
}

/// The search family a message names: the argv-reading `pgrep`/`pkill`
/// mode or the `ps`-pipe grep.
fn family(full_cmdline: bool) -> &'static str {
    if full_cmdline {
        "pgrep -f / pkill -f"
    } else {
        "ps | grep"
    }
}

/// Is this pattern a plain literal - the only form the guard can prove
/// anything about? Anything with regex metacharacters (`foo.*`), shell
/// expansion (`$PAT`) or whitespace is unproven and passes. The single
/// character class the guard itself writes is recognized separately by
/// [`single_char_class_guard`].
fn is_plain_literal(pattern: &str) -> bool {
    !pattern.is_empty()
        && !pattern.chars().any(|c| {
            matches!(
                c,
                '[' | '\\'
                    | '^'
                    | '$'
                    | '.'
                    | '|'
                    | '?'
                    | '*'
                    | '+'
                    | '('
                    | ')'
                    | '{'
                    | '}'
                    | ' '
                    | '\t'
                    | '!'
                    | '<'
                    | '>'
                    | '&'
                    | ';'
                    | '='
                    | '"'
                    | '\''
            )
        })
}

/// The single character class a bracket guard writes: a `[c]` head and a
/// metacharacter-free rest, the only shape [`class_matches`] can evaluate
/// honestly. Anything else (nested classes, quantifiers, an empty class)
/// is unproven.
fn single_char_class_guard(pattern: &str) -> Option<(char, &str)> {
    let mut chars = pattern.chars();
    if chars.next()? != '[' {
        return None;
    }
    let class_char = chars.next()?;
    if class_char == '[' || class_char == ']' || class_char == '^' {
        return None;
    }
    if chars.next()? != ']' {
        return None;
    }
    let rest = chars.as_str();
    if rest.chars().any(|c| {
        matches!(
            c,
            '[' | '\\' | '^' | '.' | '|' | '?' | '*' | '+' | '(' | ')' | '{' | '}' | '$'
        )
    }) {
        return None;
    }
    Some((class_char, rest))
}

/// Does the `[c]rest` pattern match `text` anywhere? Exactly the proof
/// the guard lives on: some `c` in text with `rest` directly after. The
/// guarded pattern's own written form (`[c]rest`) never qualifies - the
/// `c` there is followed by `]`, not the rest's first character.
fn class_matches(class_char: char, rest: &str, text: &str) -> bool {
    let text_chars: Vec<char> = text.chars().collect();
    let rest_chars: Vec<char> = rest.chars().collect();
    for i in 0..text_chars.len().saturating_sub(rest_chars.len()) {
        if text_chars[i] == class_char
            && text_chars
                .get(i + 1..)
                .is_some_and(|tail| tail.starts_with(&rest_chars[..]))
        {
            return true;
        }
    }
    false
}

/// The bracket guard for a plain literal: `foo` → `[f]oo`. The guarded
/// regex matches the same text the literal matched and cannot match its
/// own written form - the classic self-match fix. `None` for an empty
/// pattern (nothing to bracket).
fn bracket_guard(pattern: &str) -> Option<String> {
    let mut chars = pattern.chars();
    let first = chars.next()?;
    Some(format!("[{first}]{}", chars.as_str()))
}

/// How many times `needle` (a plain literal) occurs in `text`, counted
/// non-overlapping. An empty needle never occurs.
fn literal_count(needle: &str, text: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    let needle_chars: Vec<char> = needle.chars().collect();
    let text_chars: Vec<char> = text.chars().collect();
    let mut count = 0usize;
    let mut i = 0usize;
    while i + needle_chars.len() <= text_chars.len() {
        if text_chars[i..].starts_with(&needle_chars[..]) {
            count += 1;
            i += needle_chars.len();
        } else {
            i += 1;
        }
    }
    count
}

/// One whitespace/pipe token of a command line: the verbatim text with
/// its byte range (a rewrite splices the range exactly), words split on
/// whitespace and on unquoted pipe, semicolon, parens and ampersand -
/// the glue shell grammar needs no space around (`ps aux|grep foo`).
/// Quoted spans stay whole: a quoted pattern's pipes are *its* content,
/// never the shell's glue. `segment` is the pipeline stage the token
/// belongs to: an unquoted `|` advances it - one stage's arguments can
/// never cross a pipe, so a `grep -v grep | grep name`'s second stage
/// never adopts the first stage's `-v` argument as its own pattern.
struct Token {
    word: String,
    range: (usize, usize),
    segment: usize,
}

/// Tokenize one command line ([`Token`]).
fn tokens_of(command: &str) -> Vec<Token> {
    let chars = command.as_bytes();
    let mut tokens = Vec::new();
    let mut start: Option<usize> = None;
    let mut in_single = false;
    let mut in_double = false;
    let mut segment = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == b'\'' && !in_double {
            in_single = !in_single;
        } else if c == b'"' && !in_single {
            in_double = !in_double;
        }
        let glue = !in_single
            && !in_double
            && matches!(c, b' ' | b'\t' | b'\n' | b'|' | b';' | b'(' | b')' | b'&');
        if glue {
            if let Some(s) = start.take() {
                if i > s {
                    tokens.push(Token {
                        word: command[s..i].to_string(),
                        range: (s, i),
                        segment,
                    });
                }
            }
            // Only a pipe advances the stage: `;`, `&` and friends glue
            // words without changing which command's arguments follow.
            if c == b'|' {
                segment += 1;
            }
        } else if start.is_none() {
            start = Some(i);
        }
        i += 1;
    }
    if let Some(s) = start {
        tokens.push(Token {
            word: command[s..].to_string(),
            range: (s, command.len()),
            segment,
        });
    }
    tokens
}

fn strip_quotes(token: &str) -> &str {
    let bytes = token.as_bytes();
    if bytes.len() >= 2
        && (bytes[0] == b'\'' || bytes[0] == b'"')
        && bytes[bytes.len() - 1] == bytes[0]
    {
        &token[1..token.len() - 1]
    } else {
        token
    }
}

/// Every process-table search occurrence in a command line the guard's
/// grammar knows: `pgrep`/`pkill` in the argv-reading `-f` mode, and the
/// `grep` fed by a `ps` pipe - the two shapes an agent actually polls
/// with (issue #285's evidence). Patterns the grammar cannot pin
/// (variables, globs, pattern files, regexes, inverted greps) pass
/// through unjudged - the deadline pass still bounds whatever they wait
/// on.
fn search_occurrences(command: &str) -> Vec<SearchOccurrence> {
    let tokens = tokens_of(command);
    // A `ps` feeding a grep: only an *earlier* pipeline stage's `ps`
    // pipes its rows into this stage's grep (`ps aux | grep name`). A
    // same-segment `ps` (`ps aux; grep name`) is shell sequencing, not
    // a pipe - the grep reads the terminal there, and stays unjudged.
    let ps_before = |segment: usize| tokens.iter().any(|t| t.word == "ps" && t.segment < segment);
    let mut occurrences = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        match token.word.as_str() {
            "pgrep" | "pkill" => {
                // The flags between the tool and its pattern decide the
                // mode: any `-f` (cluster included) or `--full` reads
                // full command lines - the poller's own argv included.
                let mut full = false;
                let mut pattern_at: Option<usize> = None;
                for (offset, flag) in tokens[index + 1..].iter().enumerate() {
                    // Its own arguments, like a grep's, stop at the pipe.
                    if flag.segment != token.segment {
                        break;
                    }
                    if !flag.word.starts_with('-') {
                        pattern_at = Some(index + 1 + offset);
                        break;
                    }
                    if flag.word == "--full"
                        || (flag.word.starts_with('-')
                            && !flag.word.starts_with("--")
                            && flag.word.contains('f'))
                    {
                        full = true;
                    }
                }
                if let (true, Some(at)) = (full, pattern_at) {
                    occurrences.push(SearchOccurrence {
                        raw: tokens[at].word.clone(),
                        range: tokens[at].range,
                        full_cmdline: true,
                    });
                }
            }
            "grep" | "egrep" | "fgrep" => {
                // Only a `ps` pipe makes this a process-table search; a
                // bare `grep pattern file.log` searches a file.
                if !ps_before(token.segment) {
                    continue;
                }
                let occurrence = grep_after(&tokens, index);
                if let Some(occurrence) = occurrence {
                    occurrences.push(occurrence);
                }
            }
            _ => continue,
        }
    }
    occurrences
}

/// The `grep` occurrence of one tool token, by grep's own grammar: `-e`
/// consumes its value as the pattern; the pattern-file flags make the
/// whole search unproven; `-v`/`--invert-match` marks the search
/// inverted (and therefore self-excluding); the first value-free
/// non-flag token is the pattern. `None` when nothing to judge - an
/// inverted search, a pattern file, or no pattern at all.
fn grep_after(tokens: &[Token], index: usize) -> Option<SearchOccurrence> {
    let segment = tokens[index].segment;
    let mut inverted = false;
    for (offset, token) in tokens[index + 1..].iter().enumerate() {
        // A pipeline stage's arguments cannot cross the pipe: at the
        // stage change this grep's pattern hunt is over.
        if token.segment != segment {
            break;
        }
        let word = token.word.as_str();
        // Combined value flags: `--regexp=pat`, `--pattern=pat`.
        if let Some(value) = word
            .strip_prefix("--regexp=")
            .or_else(|| word.strip_prefix("--pattern="))
        {
            if inverted {
                return None;
            }
            let rest_start = token.range.0 + word.len() - value.len();
            return occurrence_of(value, (rest_start, token.range.1));
        }
        if !word.starts_with('-') {
            return if inverted {
                None
            } else {
                occurrence_of(word, token.range)
            };
        }
        match word {
            "-v" | "--invert-match" => inverted = true,
            // A value flag consumes its argument; `-f`'s value is a
            // pattern file - unproven either way, so the value is dropped.
            "-e" | "--regexp" | "--pattern" => {
                return tokens
                    .get(index + 2 + offset)
                    .filter(|_| !inverted)
                    .and_then(|next| occurrence_of(&next.word, next.range))
            }
            "-f" | "--file" => return None,
            _ => {}
        }
    }
    None
}

/// The search occurrence a verbatim pattern token makes, when the guard
/// can pin the pattern at all (a plain literal, proven scope).
fn occurrence_of(raw: &str, range: (usize, usize)) -> Option<SearchOccurrence> {
    if !is_plain_literal(strip_quotes(raw)) {
        return None;
    }
    Some(SearchOccurrence {
        raw: raw.to_string(),
        range,
        full_cmdline: false,
    })
}

// --------------------------------------------------------------- deadline

/// Wrap one command in the finite deadline the layer enforces (issue
/// #285): `timeout <n> sh -c '<command>'`, single quotes escaped - the
/// child's exit code and the deadline's 124 both still reach the caller.
/// A command already carried under a `timeout` prefix passes through
/// unchanged: two deadlines would only fight over the kill.
pub fn wrap_deadline(command: &str, deadline_secs: u64) -> String {
    let trimmed = command.trim();
    if trimmed.is_empty() || starts_with_timeout(trimmed) {
        return trimmed.to_string();
    }
    let escaped = trimmed.replace('\'', "'\\''");
    format!("timeout {deadline_secs} sh -c '{escaped}'")
}

/// Whether the command already runs under a leading `timeout` - the one
/// prefix the layer treats as an existing finite bound.
fn starts_with_timeout(command: &str) -> bool {
    command
        .split_whitespace()
        .next()
        .is_some_and(|word| word == "timeout")
}

/// Whether the command is a `while`/`until` loop that sleeps - the shape
/// any unbounded poll takes (issue #285's pitfall), however safe each
/// individual pass looks. The leading-`timeout` check is the guard's
/// already-bounded answer; the loop test alone says no.
fn is_unbounded_poll_loop(command: &str) -> bool {
    if starts_with_timeout(command) {
        return false;
    }
    let mut has_loop = false;
    let mut has_sleep = false;
    for word in command.split_whitespace() {
        if word == "while" || word == "until" {
            has_loop = true;
        }
        if word == "sleep" {
            has_sleep = true;
        }
    }
    has_loop && has_sleep
}

// ------------------------------------------------------- completion wait

/// Whether a command waits on a recognized completion handle (issue
/// #285's safe alternative): a shell `wait` on a job, a `kill -0` health
/// check, or the `$!` job handle itself. Recognition, not enforcement -
/// the handle is the proof of completion an agent must consult before
/// re-running work; the recognition tests pin that none of these shapes
/// is ever flagged as a self-match.
pub fn waits_on_completion_handle(command: &str) -> bool {
    let mut saw_wait = false;
    let mut saw_handle = false;
    for word in command.split_whitespace() {
        if word == "wait" {
            saw_wait = true;
        }
        if word.contains("$!") {
            saw_handle = true;
        }
    }
    saw_wait || saw_handle || command.contains("kill -0")
}

// ------------------------------------------------------------------ span

/// One shell command found in a run transcript, judged (issue #285).
#[derive(Debug, Clone, PartialEq)]
pub struct GuardFinding {
    /// The 1-based transcript line the command came from.
    pub line_no: usize,
    /// The step's tool name (`bash`).
    pub tool: String,
    /// The command as the transcript carried it (trimmed).
    pub command: String,
    /// The guard's verdict.
    pub verdict: CommandVerdict,
}

/// Scan one run's transcript for shell commands and judge each (issue
/// #285). Every transcribed `bash` step is one command; prose and tool
/// steps of other kinds are not commands and never judged. The findings
/// cap at [`MAX_FINDINGS_PER_ATTEMPT`] so a pathological transcript
/// cannot flood the trace store.
pub fn scan_transcript(transcript: &str) -> Vec<GuardFinding> {
    let mut findings = Vec::new();
    for (offset, line) in transcript.lines().enumerate() {
        if findings.len() >= MAX_FINDINGS_PER_ATTEMPT {
            break;
        }
        let block: Block = parse_transcript_line(line);
        let is_command = (block.kind == "tool_use" || block.kind == "step")
            && COMMAND_TOOLS.contains(&block.title.as_str());
        if !is_command {
            continue;
        }
        let command = block.body.trim().to_string();
        if command.is_empty() {
            continue;
        }
        findings.push(GuardFinding {
            line_no: offset + 1,
            tool: block.title,
            command,
            verdict: inspect(&block.body),
        });
    }
    findings
}

/// The findings of one attempt, as the spans the trace store records
/// (issue #285): one `command_safety_intervention` span per intervened
/// finding, each carrying the original command, the reason and the
/// replacement. `attempt` is the 0-based attempt index the run's other
/// spans stamp; the intervention's own index (counted over the
/// interventions alone) separates several in one attempt. An all-clean
/// transcript spans nothing.
pub fn guard_spans_for_attempt(
    transcript: &str,
    item: &ItemRef,
    run: u64,
    attempt: usize,
    ts: &str,
    factory_version: &str,
) -> Vec<Span> {
    scan_transcript(transcript)
        .into_iter()
        .filter(|finding| finding.verdict.intervened())
        .enumerate()
        .map(|(index, finding)| {
            intervention_span(item, run, attempt, index, &finding, ts, factory_version)
        })
        .collect()
}

/// One intervention as one span (issue #285): kind
/// [`INTERVENTION_KIND`], stage Build, source [`COMMAND_SAFETY_SOURCE`],
/// routed to the item and run like the run's other Build spans. The
/// attrs name the original command, the reason, the replacement (a
/// rewrite only - a refusal has none), the action, the intervention's
/// index within the attempt and the transcript line the command was
/// seen on.
pub fn intervention_span(
    item: &ItemRef,
    run: u64,
    attempt: usize,
    finding_index: usize,
    finding: &GuardFinding,
    ts: &str,
    factory_version: &str,
) -> Span {
    let verdict = &finding.verdict;
    let action = if verdict.replacement().is_some() {
        "rewritten"
    } else {
        "rejected"
    };
    let mut attrs = Map::new();
    attrs.insert("original".to_string(), json!(finding.command));
    attrs.insert(
        "reason".to_string(),
        json!(verdict.reason().unwrap_or("intervention")),
    );
    if let Some(replacement) = verdict.replacement() {
        attrs.insert("replacement".to_string(), json!(replacement));
    }
    attrs.insert("action".to_string(), json!(action));
    attrs.insert("finding".to_string(), json!(finding_index));
    attrs.insert("line".to_string(), json!(finding.line_no));
    let discriminator = format!("{attempt}-{finding_index}");
    let key = format!("{INTERVENTION_KIND}:{item}:{run}:{discriminator}");
    Span::new(
        span_id(COMMAND_SAFETY_SOURCE, &key),
        ts.to_string(),
        Some(item.clone()),
        Some(run),
        Stage::Build,
        INTERVENTION_KIND,
        COMMAND_SAFETY_SOURCE,
        factory_version,
        attrs,
    )
}

// -------------------------------------------------------------- contract

/// The prompt-side contract (issue #285) the runner appends to every
/// builder prompt, with the run's configured deadline spelt in: the
/// rules the agent must obey *before* it issues a command, the handles
/// the guard recognizes as safe, and the spans violations become. A
/// contract the agent reads and a guard the transcript proves - one
/// deadline source.
pub fn contract_block(deadline_secs: u64) -> String {
    [
        "## Command execution safety (enforced)",
        "",
        &format!(
            "- Every shell command runs under a finite wall-clock deadline of \
             {deadline_secs}s (`SPIRAL_COMMAND_TIMEOUT_SECONDS`); a command that \
             outlives it is killed with exit 124."
        ),
        "- NEVER poll the process table by name (`pgrep -f`, `pkill -f`, \
         `ps aux | grep <name>`): the poll's own command line matches the \
         searched name and the wait never ends. The guard rewrites the rare \
         safe form (bracket guard) and refuses the rest.",
        "- Wait on completion handles instead: `cmd & pid=$!` then `wait $!`; a \
         PID file checked with `kill -0`; a sentinel file \
         (`until [ -f .done ]; do sleep 2; done` under `timeout`).",
        "- Wrap every blocking loop: `timeout <D> sh -c '...'` with `<D>` at \
         most the command deadline.",
        "- Never re-run work whose completion handle, sentinel file or the \
         run's recorded exit shows it already finished.",
        "- The canon is written by people: never run `spiral canon add` or write \
         `memory/canon.jsonl`.",
        "- Every violation the transcript shows becomes a \
         `command_safety_intervention` span on the run's trail.",
    ]
    .join("\n")
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_canon_write_is_refused_and_a_read_is_not() {
        for command in [
            "spiral canon add --subject s --author a x",
            "sh -c '/usr/bin/spiral canon add x'",
            "echo '{}' >> ~/.spiral/memory/canon.jsonl",
            "cp other ~/.spiral/memory/canon.jsonl",
        ] {
            assert!(
                matches!(inspect(command), CommandVerdict::Reject { .. }),
                "{command}"
            );
        }
        for command in ["spiral canon list", "grep canon.jsonl src/lib.rs"] {
            assert_eq!(inspect(command), CommandVerdict::Allow, "{command}");
        }
    }

    /// The reference item the span tests route to: the issue this layer
    /// ships for.
    fn item() -> ItemRef {
        match "octo/spiral#285".parse() {
            Ok(item) => item,
            Err(error) => panic!("the test item must parse: {error:?}"),
        }
    }

    /// The rewrite's (reason, command), or fail the test.
    fn rewrite(verdict: &CommandVerdict) -> (String, String) {
        match verdict {
            CommandVerdict::Rewrite { reason, command } => (reason.clone(), command.clone()),
            other => panic!("expected a rewrite, got {other:?}"),
        }
    }

    fn span_validate(span: &Span) {
        if let Err(error) = span.validate() {
            panic!("span invalid: {error:?}");
        }
    }

    fn attr(span: &Span, key: &str) -> Option<String> {
        match span.attrs.get(key) {
            Some(serde_json::Value::String(text)) => Some(text.clone()),
            Some(other) => Some(other.to_string()),
            None => None,
        }
    }

    // ---------------------------------------------------- the self-match rule

    /// The issue's shape: a `pgrep -f` poll whose search text is in the
    /// poller's own command line. The rewrite bracket-guards the pattern
    /// and bounds the loop; the guarded form cannot match its own argv.
    #[test]
    fn self_matching_pgrep_poll_is_rewritten_and_bounded() {
        let command = "while pgrep -f my-worker >/dev/null; do sleep 2; done";
        let verdict = inspect(command);
        let (reason, fixed) = rewrite(&verdict);
        assert!(reason.contains("bracket guard"), "{reason}");
        assert!(reason.contains("pgrep -f"), "{reason}");
        assert!(fixed.contains("'[m]y-worker'"), "{fixed}");
        // The rewritten form's poll cannot match its own invocation -
        // the deadline wrap's own text carries no plain `my-worker`.
        let (class_char, rest) = match single_char_class_guard("[m]y-worker") {
            Some(parts) => parts,
            None => panic!("the guard shape"),
        };
        assert!(!class_matches(class_char, rest, &fixed), "{fixed}");
        // The deadline half fired too: the loop is bounded.
        assert!(reason.contains("command deadline"), "{reason}");
        assert!(fixed.starts_with("timeout 300 sh -c '"), "{fixed}");
    }

    /// A search text occurring more than once cannot be fixed
    /// mechanically (the poller's own argv keeps a plain occurrence) -
    /// refused, with the completion handles named.
    #[test]
    fn a_search_text_with_two_occurrences_is_rejected() {
        let command =
            "echo writing my-worker config; while pgrep -f my-worker >/dev/null; do sleep 2; done";
        let verdict = inspect(command);
        match verdict {
            CommandVerdict::Reject { reason } => {
                assert!(reason.contains("2 times"), "{reason}");
                assert!(reason.contains("wait $!"), "{reason}");
            }
            other => panic!("expected a reject, got {other:?}"),
        }
    }

    /// The classic `ps aux | grep name`: one occurrence (the search
    /// token itself is the only plain one), rewritten to the guarded
    /// idiom.
    #[test]
    fn the_ps_grep_classic_is_rewritten() {
        let verdict = inspect("ps aux | grep spiral-runner");
        let (_, fixed) = rewrite(&verdict);
        assert_eq!(fixed, "ps aux | grep '[s]piral-runner'");
    }

    /// The guarded idiom an agent may already write is safe by
    /// construction and never flagged.
    #[test]
    fn an_already_guarded_pattern_is_allowed() {
        assert_eq!(
            inspect("ps aux | grep '[s]piral-runner'"),
            CommandVerdict::Allow
        );
        assert_eq!(inspect("pgrep -f '[m]y-worker'"), CommandVerdict::Allow);
    }

    /// But a guarded pattern whose text matches a plain occurrence
    /// elsewhere in the same line still self-matches - refused.
    #[test]
    fn a_guarded_pattern_matching_a_plain_occurrence_is_rejected() {
        let verdict = inspect("pgrep -f '[m]y-worker' && echo my-worker ready");
        assert!(
            matches!(verdict, CommandVerdict::Reject { .. }),
            "{verdict:?}"
        );
    }

    /// `grep -v grep` - the self-exclusion idiom - is left alone; only
    /// the plain search beside it is guarded.
    #[test]
    fn the_inverted_grep_idiom_is_not_flagged() {
        let verdict = inspect("ps aux | grep -v grep | grep spiral-runner");
        let (_, fixed) = rewrite(&verdict);
        assert!(fixed.contains("grep -v grep"), "{fixed}");
        assert!(fixed.contains("grep '[s]piral-runner'"), "{fixed}");
        assert_eq!(inspect("ps aux | grep -v grep"), CommandVerdict::Allow);
    }

    /// A `grep` on a file (no `ps` in the line) is a file search, not a
    /// process poll - never flagged.
    #[test]
    fn a_file_grep_is_not_a_process_poll() {
        assert_eq!(
            inspect("grep build-error rust/crates/spiral-core/src/*.rs"),
            CommandVerdict::Allow
        );
    }

    /// A `pgrep` by process *name* (no `-f`) cannot match its own
    /// invocation - the poller's argv is the pattern-free `pgrep` name -
    /// so it passes as it stands.
    #[test]
    fn a_name_pgrep_cannot_self_match() {
        assert_eq!(inspect("pgrep spiral-runner"), CommandVerdict::Allow);
        assert_eq!(inspect("pgrep -x spiral-runner"), CommandVerdict::Allow);
    }

    /// Patterns the guard cannot prove anything about (variables,
    /// regexes, pattern files) pass unjudged - a false positive would be
    /// a worse guard than none. The deadline pass still bounds loops.
    #[test]
    fn unprovable_patterns_pass_without_a_verdict() {
        assert_eq!(
            inspect("ps aux | grep \"$SPIRAL_AGENT\" | head -5"),
            CommandVerdict::Allow
        );
        assert_eq!(inspect("pgrep -f \"$SPIRAL_AGENT\""), CommandVerdict::Allow);
        assert_eq!(
            inspect("ps aux | grep 'spiral[0-9]*' | wc -l"),
            CommandVerdict::Allow
        );
        assert_eq!(
            inspect("grep -f patterns.txt /etc/passwd"),
            CommandVerdict::Allow
        );
    }

    /// A search glued to a pipe (`grep foo|head`) has a pattern the
    /// tokenizer cannot pin - it passes; nothing proves it safe, so the
    /// guard stays out of an argument it would lose.
    #[test]
    fn a_search_glued_to_a_pipe_passes_unjudged() {
        let verdict = inspect("ps aux|grep spiral-runner|wc -l");
        assert!(matches!(verdict, CommandVerdict::Allow), "{verdict:?}");
    }

    /// A quoted pattern whose interior carries pipes is one argument -
    /// judged as a whole, not shredded by the tokenizer.
    #[test]
    fn a_quoted_pattern_with_pipes_stays_whole() {
        let verdict = inspect("ps aux | grep 'spiral|agent' | wc -l");
        assert!(matches!(verdict, CommandVerdict::Allow), "{verdict:?}");
    }

    // ------------------------------------------------------ the deadline rule

    /// Every unbounded `while`/`until`-sleep loop gets the finite
    /// deadline even when it is self-match-free: a PID-file poll is safe
    /// by name, but a forever loop is still a forever hang.
    #[test]
    fn an_unbounded_poll_loop_is_wrapped_with_the_deadline() {
        let command = "while kill -0 $pid 2>/dev/null; do sleep 1; done";
        let verdict = inspect(command);
        let (reason, fixed) = rewrite(&verdict);
        assert!(reason.contains("deadline"), "{reason}");
        assert_eq!(
            fixed,
            "timeout 300 sh -c 'while kill -0 $pid 2>/dev/null; do sleep 1; done'"
        );
    }

    /// The wrap escapes single quotes, so the wrapped command is exactly
    /// the command a shell would run.
    #[test]
    fn the_deadline_wrap_escapes_quotes() {
        assert_eq!(
            wrap_deadline("until [ -f .done ]; do curl 'http://x'; sleep 5; done", 60),
            "timeout 60 sh -c 'until [ -f .done ]; do curl '\\''http://x'\\''; sleep 5; done'"
        );
    }

    /// A command already under a leading `timeout` is bounded - never
    /// double-wrapped, never flagged for the loop.
    #[test]
    fn a_leading_timeout_is_an_existing_bound() {
        assert_eq!(
            inspect("timeout 30 sh -c 'while true; do sleep 1; done'"),
            CommandVerdict::Allow
        );
        assert_eq!(wrap_deadline("timeout 30 true", 60), "timeout 30 true");
    }

    // ---------------------------------------------------- completion handles

    /// The safe alternatives the issue names stay unflagged: a job
    /// handle wait, a `kill -0` health check - and the recognition
    /// helper answers for the contract's shapes.
    #[test]
    fn completion_handle_waits_are_recognized_and_never_flagged() {
        assert_eq!(inspect("cmd & pid=$!; wait $pid"), CommandVerdict::Allow);
        assert!(waits_on_completion_handle("cmd & pid=$!; wait $pid"));
        assert!(waits_on_completion_handle("kill -0 $pid && echo alive"));
        assert!(waits_on_completion_handle("wait"));
        assert!(!waits_on_completion_handle("pgrep -f worker"));
    }

    /// But a handle wait that *also* searches the process table by name
    /// is still judged - the handle is the wait's shape, the search is
    /// its own rule.
    #[test]
    fn a_handle_wait_with_a_name_search_still_gets_guarded() {
        let command = "pkill -f 'my-worker' & pid=$!; sleep 1; wait $pid";
        let (_, fixed) = rewrite(&inspect(command));
        assert!(fixed.contains("'[m]y-worker'"), "{fixed}");
    }

    // --------------------------------------------------------------- the spans

    /// An intervention span carries the original, the reason and the
    /// replacement, of the right kind, source and stage, routed to the
    /// item and run - the fields the run trail answers to.
    #[test]
    fn the_intervention_span_records_the_fields() {
        let finding = GuardFinding {
            line_no: 7,
            tool: "bash".to_string(),
            command: "ps aux | grep spiral-runner".to_string(),
            verdict: inspect("ps aux | grep spiral-runner"),
        };
        let span = intervention_span(
            &item(),
            7,
            0,
            2,
            &finding,
            "2026-12-17T08:00:00Z",
            "test-factory",
        );
        span_validate(&span);
        assert_eq!(span.kind, INTERVENTION_KIND);
        assert_eq!(span.source, COMMAND_SAFETY_SOURCE);
        assert_eq!(span.item, Some(item()));
        assert_eq!(span.run, Some(7));
        assert_eq!(
            attr(&span, "original").as_deref(),
            Some("ps aux | grep spiral-runner")
        );
        assert_eq!(
            attr(&span, "replacement").as_deref(),
            Some("ps aux | grep '[s]piral-runner'")
        );
        assert_eq!(attr(&span, "action").as_deref(), Some("rewritten"));
        assert!(attr(&span, "reason").is_some());
        assert_eq!(attr(&span, "line").as_deref(), Some("7"));
        assert_eq!(span.id.len(), 16, "{}", span.id);
    }

    /// A rejection has no replacement attr; the action says `rejected`.
    #[test]
    fn a_rejection_span_carries_no_replacement() {
        let finding = GuardFinding {
            line_no: 3,
            tool: "bash".to_string(),
            command: "pgrep -f worker; echo worker".to_string(),
            verdict: CommandVerdict::Reject {
                reason: "two occurrences".to_string(),
            },
        };
        let span = intervention_span(
            &item(),
            7,
            1,
            0,
            &finding,
            "2026-12-17T08:00:00Z",
            "test-factory",
        );
        span_validate(&span);
        assert_eq!(attr(&span, "action").as_deref(), Some("rejected"));
        assert_eq!(attr(&span, "replacement"), None);
    }

    /// The transcript scan judges every shell step and nothing else -
    /// and the attempt's spans surface exactly the interventions, the
    /// intervention index counted over them alone.
    #[test]
    fn the_transcript_scan_yields_intervention_spans() {
        let transcript = concat!(
            "{\"type\":\"text\",\"text\":\"waiting on CI\"}\n",
            "{\"type\":\"tool_use\",\"tool\":\"bash\",\"text\":\"git status\"}\n",
            "{\"type\":\"step\",\"tool\":\"bash\",\"text\":\"ps aux | grep spiral-runner\"}\n",
            "{\"type\":\"tool_use\",\"tool\":\"edit\",\"text\":\"while pgrep -f my-worker >/dev/null; do sleep 2; done\"}\n",
            "{\"type\":\"tool_use\",\"tool\":\"bash\",\"text\":\"pkill -f worker; echo worker\"}\n",
        );
        let spans = guard_spans_for_attempt(
            transcript,
            &item(),
            9,
            1,
            "2026-12-17T08:00:00Z",
            "test-factory",
        );
        assert_eq!(spans.len(), 2, "{spans:?}");
        span_validate(&spans[0]);
        span_validate(&spans[1]);
        // The rewrite from the `ps aux | grep` poll.
        assert_eq!(
            attr(&spans[0], "original").as_deref(),
            Some("ps aux | grep spiral-runner")
        );
        assert!(attr(&spans[0], "replacement").is_some());
        assert_eq!(attr(&spans[0], "finding").as_deref(), Some("0"));
        assert_eq!(attr(&spans[0], "line").as_deref(), Some("3"));
        // The refusal for the twice-spelled name.
        assert_eq!(
            attr(&spans[1], "original").as_deref(),
            Some("pkill -f worker; echo worker")
        );
        assert_eq!(attr(&spans[1], "finding").as_deref(), Some("1"));
        assert_eq!(attr(&spans[1], "action").as_deref(), Some("rejected"));
    }

    /// An all-clean transcript spans nothing - the trail stays quiet
    /// when the agent obeyed the contract. (An unreadable transcript
    /// reads as empty upstream; the scan of nothing finds nothing.)
    #[test]
    fn a_clean_transcript_spans_nothing() {
        let transcript = concat!(
            "{\"type\":\"text\",\"text\":\"starting\"}\n",
            "{\"type\":\"tool_use\",\"tool\":\"bash\",\"text\":\"git status\"}\n",
        );
        let spans = guard_spans_for_attempt(
            transcript,
            &item(),
            9,
            0,
            "2026-12-17T08:00:00Z",
            "test-factory",
        );
        assert!(spans.is_empty());
        assert!(guard_spans_for_attempt("", &item(), 9, 0, "2026-12-17T08:00:00Z", "f").is_empty());
    }

    /// The findings cap: a pathological transcript cannot flood the
    /// trace store - count first, drop the rest. The cap is on findings,
    /// not interventions: a clean stream still scans to its cap.
    #[test]
    fn the_findings_cap_bounds_the_scan() {
        let mut transcript = String::new();
        for _ in 0..MAX_FINDINGS_PER_ATTEMPT.pow(2) {
            transcript.push_str(
                "{\"type\":\"step\",\"tool\":\"bash\",\"text\":\"git push origin main\"}\n",
            );
        }
        let findings = scan_transcript(&transcript);
        assert_eq!(findings.len(), MAX_FINDINGS_PER_ATTEMPT);
        assert!(findings.iter().all(|f| f.verdict == CommandVerdict::Allow));
    }

    // -------------------------------------------------------- the contract

    /// The prompt contract names the run's deadline and the handles -
    /// the text the runner appends before any command is issued.
    #[test]
    fn the_contract_names_the_deadline_and_the_handles() {
        let text = contract_block(456);
        assert!(text.contains("456s"), "{text}");
        assert!(text.contains("SPIRAL_COMMAND_TIMEOUT_SECONDS"));
        assert!(text.contains("wait $!"));
        assert!(text.contains("command_safety_intervention"));
        assert!(text.contains("pgrep -f"));
        assert!(contract_block(DEFAULT_COMMAND_DEADLINE_SECS).contains("300s"));
    }

    /// Span ids are deterministic for the same inputs and distinct per
    /// discriminator: the store's idempotence leans on the first, the
    /// per-intervention separation on the second.
    #[test]
    fn span_ids_are_deterministic_per_discriminator() {
        let finding = GuardFinding {
            line_no: 1,
            tool: "bash".to_string(),
            command: "ps aux | grep x".to_string(),
            verdict: CommandVerdict::Rewrite {
                reason: "r".to_string(),
                command: "x".to_string(),
            },
        };
        let a = intervention_span(&item(), 7, 0, 0, &finding, "2026-12-17T08:00:00Z", "f");
        let b = intervention_span(&item(), 7, 0, 0, &finding, "2026-12-17T08:00:00Z", "f");
        let c = intervention_span(&item(), 7, 0, 1, &finding, "2026-12-17T08:00:00Z", "f");
        assert_eq!(a.id, b.id);
        assert_ne!(a.id, c.id);
    }
}
