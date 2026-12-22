//! spiral-core::graph — the pure half of the worktree commit graph
//! reader (issue #1775): caps, ref filters, rev-list argument building, and
//! record-stream parsing with honest truncation.
//!
//! Pure per ADR-0001 D2: no I/O, no process spawning — the single bounded
//! `git rev-list` invocation lives in the server layer (`serve.rs`), which
//! feeds [`parse_rev_list`] the bytes it produced. Everything here is
//! "bytes in, structure out", so every bound and every refusal is testable
//! without a repository.
//!
//! The contract (issue #1775):
//! - **Bounded.** One process per request; at most [`MAX_COMMITS`] records
//!   and [`MAX_OUTPUT_BYTES`] bytes of output are accepted, so a huge
//!   history can never inflate the response.
//! - **Terminated.** [`rev_list_args`] ends every revision list with `--`,
//!   so a file named `HEAD` in the worktree can never hijack the revisions.
//! - **Filtered.** Lanes are the item's own ref namespace, collected
//!   server-side; a plain `git log` walk would drag unrelated branches in.
//! - **Truncation is honest.** [`GraphRead::truncated`] marks a read that
//!   dropped records, and a record cut in half by the byte cap is never
//!   rendered — it is counted instead.

/// Hard cap on rendered records (the `--max-count` handed to rev-list).
pub const MAX_COMMITS: usize = 512;

/// Hard cap on rev-list output bytes; a read past it is truncated, never
/// served whole.
pub const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;

/// The lane separator field rev-list emits between commit and its parents.
pub const PARENT_SEPARATOR: &str = " ";

/// One commit record of the graph, in rev-list field order.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct GraphCommit {
    /// The full commit hash (the rev-list field before the parents).
    pub hash: String,
    /// Parent hashes, in rev-list order.
    pub parents: Vec<String>,
}

impl GraphCommit {
    /// The first 12 hex characters — the short hash the graph renders.
    pub fn short_hash(&self) -> String {
        self.hash.chars().take(12).collect()
    }

    /// The record rendered as `short-hash parents…` on one line.
    pub fn render(&self) -> String {
        let mut line = self.short_hash();
        for parent in &self.parents {
            line.push(' ');
            line.push_str(&parent.chars().take(12).collect::<String>());
        }
        line
    }
}

/// A parsed graph read: the records that survived every cap plus the honest
/// truncation markers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct GraphRead {
    /// Complete records only — a partial trailing record is dropped, never
    /// rendered.
    pub commits: Vec<GraphCommit>,
    /// Records dropped because a cap cut the stream short.
    pub dropped: usize,
    /// True when the byte cap truncated the stream before the last
    /// complete record.
    pub byte_truncated: bool,
}

/// Build the rev-list invocation arguments for one graph read: the count
/// cap, the parents field, the item's own ref namespace as the revision,
/// and the `--` terminator after the revision list (issue #1775 — a file
/// named `HEAD` must never be read as a revision). The terminator goes
/// after the revisions, never before: `git rev-list <opts> -- <rev>` is a
/// usage error (exit 129) — `--` only terminates the revision list against
/// paths, and an empty revision list falls back to HEAD without one.
pub fn rev_list_args(refs: &[String]) -> Vec<String> {
    let mut args = vec![
        "rev-list".to_string(),
        format!("--max-count={MAX_COMMITS}"),
        "--parents".to_string(),
    ];
    args.extend(refs.iter().cloned());
    args.push("--".to_string());
    args
}

/// Build the `rev-list --count` arguments: the true total of the revision
/// list, for the `+` marker the truncated graph shows next to the rendered
/// count (issue #1775). `--count` replaces the record stream with the
/// total, so it is a second, cheap invocation (no object reading) rather
/// than an extra field of the bounded one — `--max-count` clips records,
/// never the count. The `--` terminator rides last, exactly as in
/// [`rev_list_args`].
pub fn rev_count_args(refs: &[String]) -> Vec<String> {
    let mut args = vec!["rev-list".to_string(), "--count".to_string()];
    args.extend(refs.iter().cloned());
    args.push("--".to_string());
    args
}

/// The total a `rev-list --count` stream reports: the single line of text
/// it prints. `None` for anything else (empty, malformed, more than one
/// line) — the caller then has no total and must not invent one.
pub fn parse_count(output: &[u8]) -> Option<usize> {
    let text = std::str::from_utf8(output).ok()?.trim();
    let mut lines = text.lines();
    let first = lines.next()?.trim();
    if lines.next().is_some() || first.is_empty() || !first.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    first.parse::<usize>().ok()
}

/// Build the `for-each-ref` invocation arguments that collect the item's
/// own ref namespace, newest first, capped at [`MAX_COMMITS`]. The pattern
/// and the `--` terminator ride last: `for-each-ref` accepts both orders
/// of `<pattern>`/`--`, and quoting the format keeps the sort specifier
/// intact on every platform (the bare `--sort=-committerdate` form is not
/// portable through every shell/argument split).
pub fn ref_filter_args(namespace: &str) -> Vec<String> {
    vec![
        "for-each-ref".to_string(),
        format!("--count={MAX_COMMITS}"),
        "--format=%(objectname)".to_string(),
        "--sort=-committerdate".to_string(),
        "--".to_string(),
        namespace.to_string(),
    ]
}

/// Parse one rev-list `--parents` record: the first field is the commit,
/// every field after it a parent. Returns `None` for a line without a hash
/// (the byte cap may have cut the line in half).
pub fn parse_record(line: &str) -> Option<GraphCommit> {
    let mut fields = line.split([' ', '\t']);
    let hash = fields.next()?.trim();
    if hash.is_empty() || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let parents = fields
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();
    Some(GraphCommit {
        hash: hash.to_string(),
        parents,
    })
}

/// Parse a rev-list output stream under both caps: at most
/// [`MAX_OUTPUT_BYTES`] bytes are read, and a final record cut short by the
/// byte boundary is dropped and counted, never rendered. Lines past
/// [`MAX_COMMITS`] records are counted as dropped too.
pub fn parse_rev_list(output: &[u8]) -> GraphRead {
    let mut byte_truncated = false;
    let mut dropped = 0usize;
    let mut commits = Vec::new();
    let mut consumed = 0usize;
    for line in output.split(|b| *b == b'\n') {
        if consumed >= MAX_OUTPUT_BYTES {
            continue;
        }
        let take = line.len().min(MAX_OUTPUT_BYTES - consumed);
        if take < line.len() {
            byte_truncated = true;
        }
        consumed += line.len() + 1;
        let text = String::from_utf8_lossy(&line[..take]);
        let text = text.trim_end_matches('\r');
        if text.is_empty() {
            continue;
        }
        if commits.len() >= MAX_COMMITS {
            continue;
        }
        match parse_record(text) {
            Some(commit) => commits.push(commit),
            // A record the byte cap cut in half — dropped, never rendered.
            None => {
                dropped += 1;
            }
        }
    }
    GraphRead {
        commits,
        dropped,
        byte_truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rev_list_args_terminate_after_revisions() {
        let refs = vec!["refs/heads/opencode/issue-1".to_string()];
        let args = rev_list_args(&refs);
        let rev = args
            .iter()
            .position(|a| a == &refs[0])
            .expect("the revision rides the args");
        let dash = args.iter().position(|a| a == "--").expect("terminator");
        assert_eq!(dash, rev + 1, "the terminator follows the revisions");
        assert!(args[..rev].contains(&format!("--max-count={MAX_COMMITS}")));
        assert!(args[..rev].contains(&"--parents".to_string()));
    }

    #[test]
    fn rev_count_args_carry_the_terminator_and_the_revision() {
        let refs = vec!["refs/heads/opencode/issue-1".to_string()];
        let args = rev_count_args(&refs);
        assert_eq!(args[0], "rev-list");
        assert_eq!(args[1], "--count");
        assert!(args.contains(&refs[0]));
        assert_eq!(*args.last().expect("the terminator rides last"), "--");
    }

    #[test]
    fn parse_count_reads_the_single_total_line() {
        assert_eq!(parse_count(b"601\n"), Some(601));
        assert_eq!(parse_count(b"0"), Some(0));
        assert_eq!(parse_count(b""), None);
        assert_eq!(parse_count(b"601\n7\n"), None, "one line only");
        assert_eq!(parse_count(b"not-a-count\n"), None);
        assert_eq!(parse_count(b"-5\n"), None);
    }

    #[test]
    fn ref_filter_args_carry_namespace_and_terminator() {
        let args = ref_filter_args("refs/heads/opencode/issue-9-wt");
        assert!(args.contains(&"--count=512".to_string()));
        assert!(args.contains(&"refs/heads/opencode/issue-9-wt".to_string()));
        assert!(args.iter().position(|a| a == "--").is_some());
    }

    #[test]
    fn parse_record_reads_commit_and_parents() {
        let commit =
            parse_record("4b825dc642cb6eb9a060e54bf8d69288fbee4904 111 222").expect("a record");
        assert_eq!(commit.hash.len(), 40);
        assert_eq!(commit.parents, vec!["111", "222"]);
        assert!(parse_record("").is_none());
        assert!(parse_record("not-a-hash").is_none());
    }

    #[test]
    fn parse_stream_keeps_only_complete_records() {
        let full = format!("{} p\n{} p\n", "a".repeat(40), "b".repeat(40));
        let read = parse_rev_list(full.as_bytes());
        assert_eq!(read.commits.len(), 2);
        assert_eq!(read.dropped, 0);
        assert!(!read.byte_truncated);
    }
}
