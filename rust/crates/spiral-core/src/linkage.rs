//! spiral-core::linkage — the pull-request-to-issue closing-reference
//! enforcement (issue #172).
//!
//! The daemon's publish path must guarantee that every pull request it
//! folds into the pipeline carries a closing reference (`Closes #N`) back
//! to the work item's source issue — otherwise a merged PR leaves the
//! issue open, the state fold never reaches a terminal state, and the
//! fleet metrics count an orphaned item forever. The agent's prompt is
//! not an enforcement mechanism: prompt drift, model fallback and
//! context truncation all produce bodies the reference is missing from
//! or misdirected in.
//!
//! [`enforce_pr_linkage`] is the deterministic step: it reads a PR body
//! and the work item's source issue, and returns the body whose closing
//! reference is guaranteed to name that issue, plus what it had to do:
//!
//!   - a valid (`Closes|Fixes|Resolves … #N`) reference already naming
//!     the source issue leaves the body byte-for-byte unchanged — the
//!     step never duplicates a reference the agent included (pitfall 2);
//!   - a reference naming a different issue `was` is rewritten in place
//!     to the source issue (pitfall 3), the keyword text kept;
//!   - no closing reference (an empty body included) appends one.
//!
//! The rule set is deliberately small and hand-rolled: one of the
//! standard GitHub closing keywords, a `#` and a decimal number on the
//! same line, with whitespace, a colon or a comma between them, and
//! trailing punctuation tolerated (`fixes #99, closes #7.`). Malformed
//! tails (`Closes #abc`, a lone `Closes`, a bare `#N`) are never counted
//! as references — the step appends a fresh, correct one instead of
//! guessing. The first detected reference is the one a correction
//! rewrites; every later one stays (a body may legitimately close other
//! issues too). The source issue is always the work item's own — read
//! from the item reference, never from a record that could go stale.
//!
//! `sha_before`/`sha_after` are hex SHA-256 digests of the original and
//! final bodies — what an audit span stamps instead of full bodies.
//!
//! Pure: strings in, data out. No I/O, no clock, no process spawning.

use sha2::{Digest, Sha256};

/// The lowercased closing keywords GitHub folds into auto-close links
/// (issue #172). Everything else — including a bare `#N` — is not a
/// closing reference.
const KEYWORDS: [&str; 9] = [
    "close", "closes", "closed", "fix", "fixes", "fixed", "resolve", "resolves", "resolved",
];

/// How many attempts a linked-body write goes through before the work
/// item parks (issue #172): the same bounded-shape as the workspace PR
/// creation's retry ceiling — bounded retries, never a silent proceed.
pub const LINKAGE_EDIT_ATTEMPTS: u32 = 3;

/// What [`enforce_pr_linkage`] did to the body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkageAction {
    /// A valid closing reference already named the source issue; the
    /// body came back unchanged.
    Found,
    /// The first closing reference named `was` instead of the source
    /// issue; the step rewrote it in place.
    Corrected {
        /// The issue number the reference carried before the rewrite.
        was: u64,
    },
    /// No valid closing reference was present; the step appended one.
    Appended,
}

impl LinkageAction {
    /// The lowercase form a span's `attrs.action` records (issue #172).
    pub fn name(self) -> &'static str {
        match self {
            LinkageAction::Found => "found",
            LinkageAction::Corrected { .. } => "corrected",
            LinkageAction::Appended => "appended",
        }
    }
}

/// The enforced PR body: what the publish gate writes, what it did, and
/// the two digests an audit span records (issue #172).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Linkage {
    /// The body with the linkage guarantee: a `Closes #N`-shaped
    /// reference to the source issue is present after every outcome.
    pub body: String,
    /// What the enforcement did.
    pub action: LinkageAction,
    /// The hex SHA-256 digest of the original body.
    pub sha_before: String,
    /// The hex SHA-256 digest of the enforced body.
    pub sha_after: String,
}

/// Enforce the closing reference: `body` is the pull request body as it
/// stands, `issue` the work item's source issue — the one a merged PR
/// must close. See the module docs for the rule set.
pub fn enforce_pr_linkage(body: &str, issue: u64) -> Linkage {
    let sha_before = body_sha(body);
    let references = closing_refs(body);
    let (body, action) = if references.iter().any(|(_, number)| *number == issue) {
        (body.to_string(), LinkageAction::Found)
    } else if let Some((offset, was)) = references.first() {
        (
            replace_number(body, *offset, issue),
            LinkageAction::Corrected { was: *was },
        )
    } else {
        let trimmed = body.trim_end();
        let closed = if trimmed.is_empty() {
            format!("Closes #{issue}")
        } else {
            format!("{trimmed}\n\nCloses #{issue}")
        };
        (closed, LinkageAction::Appended)
    };
    Linkage {
        sha_after: body_sha(&body),
        body,
        action,
        sha_before,
    }
}

/// The hex SHA-256 digest of one body — what the audit span stamps
/// (issue #172: digests, never full bodies).
pub fn body_sha(body: &str) -> String {
    hex(&Sha256::digest(body.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

/// One detected closing reference: the byte offset of its `#` and the
/// decimal number after it, in scan order.
type Ref = (usize, u64);

/// Is `c` one of the punctuation marks trimmed around a keyword or a
/// number (the list and label tails: `fixes #99, closes #7.`)?
fn is_sep(c: char) -> bool {
    c == ',' || c == ':' || c == '.'
}

/// The closing references of `body`, in scan order: one per keyword
/// that is followed (on the same line) by a `#` and decimal digits.
/// See the module docs for the exact rule set.
fn closing_refs(body: &str) -> Vec<Ref> {
    let mut references = Vec::new();
    let mut base = 0usize; // byte offset of the line under scan
    for segment in body.split('\n') {
        // `\r\n` endings: the `\r` is stripped from the scan line but
        // carried in the offset advance.
        let line = segment.strip_suffix('\r').unwrap_or(segment);
        let mut pending = false; // a keyword is awaiting its number
        let mut cursor = 0usize; // byte offset of the word under scan
        for word in line.split_whitespace() {
            let start = match line[cursor..].find(word) {
                // The gap between cursor and the word is whitespace
                // only, so the first match is the word itself.
                Some(found) => cursor + found,
                None => cursor,
            };
            cursor = start + word.len();
            let bare = word.trim_matches(is_sep);
            if pending {
                if let Some(number) = number_after_hash(bare) {
                    let leading = word.len() - word.trim_start_matches(is_sep).len();
                    // The ref's offset is its `#`, right after any
                    // leading punctuation.
                    references.push((base + start + leading, number));
                }
                pending = bare.is_empty() || bare.chars().all(is_sep);
            }
            if KEYWORDS.contains(&bare.to_ascii_lowercase().as_str()) {
                pending = true;
            }
        }
        base += segment.len() + 1; // the `\n` the split consumed
    }
    references
}

/// `#172` (with the punctuation a list line trails) → `172`; anything
/// else is not a reference (`#abc`, a bare number, a bare `#`).
fn number_after_hash(word: &str) -> Option<u64> {
    let after_hash = word.strip_prefix('#')?;
    let digits = after_hash
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u64>().ok()
}

/// Rewrite one reference in place: the digits after the `#` at `offset`
/// become `issue`'s decimal form, so `Closes #99` reads `Closes #172`
/// with every other byte — keyword, spacing, punctuation — kept.
fn replace_number(body: &str, offset: usize, issue: u64) -> String {
    let digits_start = offset + 1;
    let bytes = body.as_bytes();
    let mut digits_end = digits_start;
    while digits_end < bytes.len() && bytes[digits_end].is_ascii_digit() {
        digits_end += 1;
    }
    let mut rewritten = String::with_capacity(body.len());
    rewritten.push_str(&body[..digits_start]);
    rewritten.push_str(&issue.to_string());
    rewritten.push_str(&body[digits_end..]);
    rewritten
}

#[cfg(test)]
mod tests {
    use super::*;

    // Regression tests for the pitfalls issue #172 names, numbered as
    // the issue's regression-test list numbers them.

    /// Pitfall 1 (the agent omits the reference): the step appends the
    /// correct one.
    #[test]
    fn a_body_without_a_reference_gets_the_right_one() {
        let out = enforce_pr_linkage("Ship the ingest gate.\n\n- adds the span", 172);
        assert_eq!(out.action, LinkageAction::Appended);
        assert!(out.body.trim_end().ends_with("Closes #172"), "{}", out.body);
        assert_eq!(
            out.body,
            "Ship the ingest gate.\n\n- adds the span\n\nCloses #172"
        );
        assert_ne!(out.sha_before, out.sha_after);
    }

    /// Pitfall 2 (duplicate reference): a body that already carries the
    /// correct reference comes back byte-for-byte identical.
    #[test]
    fn a_correct_reference_is_never_duplicated() {
        let body = "Ship it.\n\nCloses #172";
        let out = enforce_pr_linkage(body, 172);
        assert_eq!(out.action, LinkageAction::Found);
        assert_eq!(out.body, body);
        assert_eq!(out.sha_before, out.sha_after);
    }

    /// Any keyword in the recognized set counts, any case, with the
    /// punctuation GitHub's own links tolerate.
    #[test]
    fn every_standard_keyword_counts_as_a_reference() {
        for body in [
            "fixes #172",
            "Resolved: #172",
            "close #172.",
            "Fixes #172, refs the labels",
            "closes #1, closes #172",
        ] {
            assert_eq!(
                enforce_pr_linkage(body, 172).action,
                LinkageAction::Found,
                "{body}"
            );
        }
    }

    /// A later valid reference to the source issue counts as found even
    /// when an earlier one names another issue.
    #[test]
    fn a_later_reference_to_the_issue_still_counts() {
        let body = "fixes #99 and closes #172";
        assert_eq!(enforce_pr_linkage(body, 172).action, LinkageAction::Found);
    }

    /// Pitfall 3 (wrong issue number): the first reference is rewritten
    /// in place, keyword and punctuation kept, number replaced.
    #[test]
    fn a_reference_to_the_wrong_issue_is_corrected() {
        let body = "Ship it.\n\nfixes #99, refs #7";
        let out = enforce_pr_linkage(body, 172);
        assert_eq!(out.action, LinkageAction::Corrected { was: 99 });
        assert_eq!(out.body, "Ship it.\n\nfixes #172, refs #7");
    }

    /// The correction touches only the rewritten digits: the rest of
    /// the body — spacing and trailing punctuation included — is
    /// unchanged.
    #[test]
    fn a_correction_keeps_the_surrounding_text() {
        let body = "Closes  #41.\nDone.";
        let out = enforce_pr_linkage(body, 172);
        assert_eq!(out.action, LinkageAction::Corrected { was: 41 });
        assert_eq!(out.body, "Closes  #172.\nDone.");
    }

    /// The reference the enforcement reports as found survives CRLF
    /// bodies: a Windows-ending line is scanned without its `\r`.
    #[test]
    fn crlf_bodies_scan_the_reference() {
        let body = "Ship it.\r\nCloses #172\r\n";
        assert_eq!(enforce_pr_linkage(body, 172).action, LinkageAction::Found);
    }

    /// Pitfall 4's input shapes: an empty body and malformed or
    /// keyword-less tails never count as references.
    #[test]
    fn malformed_references_are_never_counted() {
        let empty = enforce_pr_linkage("", 172);
        assert_eq!(empty.action, LinkageAction::Appended);
        assert_eq!(empty.body, "Closes #172");
        assert_eq!(empty.sha_before, body_sha(""));

        let junk = enforce_pr_linkage("Closes #abc\nFixes\nresolves: ", 172);
        assert_eq!(junk.action, LinkageAction::Appended);
        assert!(junk.body.ends_with("\n\nCloses #172"), "{}", junk.body);

        let bare = enforce_pr_linkage("mention #172 in passing", 172);
        assert_eq!(
            bare.action,
            LinkageAction::Appended,
            "a bare #N closes nothing"
        );
    }

    /// A keyword keeps waiting past separator punctuation to its
    /// number (`Closes : #172`), and a keyword that never gets one
    /// (`Closes :`) counts as nothing.
    #[test]
    fn separator_punctuation_bridges_keyword_and_number() {
        assert_eq!(
            enforce_pr_linkage("Closes : #172", 172).action,
            LinkageAction::Found
        );
        let orphan = enforce_pr_linkage("Closes :", 172);
        assert_eq!(orphan.action, LinkageAction::Appended);
    }

    /// A corrected zero-padded number becomes the source issue exactly.
    #[test]
    fn a_zero_padded_reference_rewrites_to_the_issue() {
        let out = enforce_pr_linkage("closes #0041", 172);
        assert_eq!(out.action, LinkageAction::Corrected { was: 41 });
        assert_eq!(out.body, "closes #172");
    }

    /// The action's span-recorded name matches the vocabulary the spans
    /// use (`found` | `corrected` | `appended`).
    #[test]
    fn the_action_names_read_back() {
        assert_eq!(LinkageAction::Found.name(), "found");
        assert_eq!(LinkageAction::Corrected { was: 9 }.name(), "corrected");
        assert_eq!(LinkageAction::Appended.name(), "appended");
    }
}
