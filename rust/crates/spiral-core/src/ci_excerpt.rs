//! Additional evidence for failed jobs. An edge feeds one line at a time,
//! before any suffix cut. Keep the existing log_tail independent.
use crate::redact::redact;
use serde_json::{json, Value};
use std::collections::VecDeque;

/// Limits count source lines (including neighbors) and encoded UTF-8 bytes.
#[derive(Clone, Copy)]
pub struct Limits {
    pub job_lines: usize,
    pub job_bytes: usize,
    pub total_lines: usize,
    pub total_bytes: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            job_lines: 12,
            job_bytes: 4096,
            total_lines: 32,
            total_bytes: 12000,
        }
    }
}

const QUEUE: usize = 12;
pub const MAX_LINE: usize = 8192;
const WIDTH: usize = 320;

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())
}

fn plain(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for ch in chars.by_ref() {
                if ('@'..='~').contains(&ch) {
                    break;
                }
            }
        } else if !c.is_control() || c == '\t' {
            out.push(c);
        }
    }
    let line = out.trim();
    if let Some((ts, rest)) = line.split_once(' ') {
        if ts.ends_with('Z') && ts.as_bytes().get(10) == Some(&b'T') && ts.starts_with("20") {
            return rest.trim_start().into();
        }
    }
    line.into()
}

fn ts_source(path: &str) -> bool {
    [".ts", ".tsx", ".mts", ".cts"]
        .iter()
        .any(|ext| path.ends_with(ext))
}

fn marker(s: &str) -> Option<(&'static str, &'static str)> {
    if s.starts_with("not ok ") {
        let lower = s.to_ascii_lowercase();
        return (!lower.contains(" # todo") && !lower.contains(" # skip"))
            .then_some(("tap", "test"));
    }
    // TAP comments include titles and console output from passing tests.
    if ["ok ", "# ", "✔ ", "✓ "]
        .iter()
        .any(|prefix| s.starts_with(prefix))
    {
        return None;
    }
    if s.starts_with("--- FAIL: ") {
        return Some(("go", "test"));
    }
    if let Some((path, rest)) = s.split_once(".go:") {
        let mut parts = rest.splitn(3, ':');
        if !path.is_empty()
            && parts.next().is_some_and(digits)
            && parts.next().is_some_and(digits)
            && parts
                .next()
                .is_some_and(|message| !message.trim().is_empty())
        {
            return Some(("go", "compiler"));
        }
    }
    if s.starts_with("error[E") && s.contains("]: ") || s.starts_with("error: couldn't read ") {
        return Some(("rust", "compiler"));
    }
    if s.starts_with("test ") && s.ends_with(" ... FAILED") {
        return Some(("rust", "test"));
    }
    if (s.starts_with("× ") || s.starts_with("FAIL ")) && s.contains(" > ") {
        return Some(("vitest", "test"));
    }
    if let Some((location, rest)) = s.split_once(": error TS") {
        let source = location.strip_suffix(')').and_then(|s| s.rsplit_once('('));
        if source.is_some_and(|(path, pos)| {
            ts_source(path)
                && pos
                    .split_once(',')
                    .is_some_and(|(line, col)| digits(line) && digits(col))
        }) && rest.split_once(':').is_some_and(|(n, _)| digits(n))
        {
            return Some(("typescript", "compiler"));
        }
    }
    // Pretty tsc uses file:line:column (including Windows drive letters).
    if let Some((location, rest)) = s.split_once(" - error TS") {
        let mut parts = location.rsplitn(3, ':');
        if parts.next().is_some_and(digits)
            && parts.next().is_some_and(digits)
            && parts.next().is_some_and(ts_source)
            && rest.split_once(':').is_some_and(|(n, _)| digits(n))
        {
            return Some(("typescript", "compiler"));
        }
    }
    if (s.starts_with("FAILED ") || s.starts_with("ERROR ")) && s.contains(".py::") {
        return Some(("pytest", "test"));
    }
    if s.starts_with("FAIL: ") || s.starts_with("FAILED ") || s.starts_with("✖ ") {
        return Some(("test", "header"));
    }
    if s.starts_with("##[error]") || s.starts_with("::error ") {
        return Some(("ci", "annotation"));
    }
    // Assertion traces are useful context, not proof of failure on their own.
    None
}

fn clip(s: &str) -> String {
    let mut text = redact(s);
    if text.len() > WIDTH {
        let mut end = WIDTH - 3;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("...");
    }
    text
}

struct Candidate {
    line: usize,
    ecosystem: &'static str,
    reason: &'static str,
    text: String,
    before: Option<String>,
    after: Option<String>,
}

#[derive(Default)]
pub struct Scan {
    number: usize,
    previous: Option<String>,
    recent: VecDeque<Candidate>,
    fallback: Option<Candidate>,
}

impl Scan {
    /// Leave out oversized lines in their entirety rather than expose an
    /// unredacted prefix. Still count their original positions.
    pub fn push(&mut self, raw: &str) {
        self.number += 1;
        if raw.len() > MAX_LINE {
            self.previous = None;
            return;
        }
        let s = plain(raw);
        if let Some(last) = self.recent.back_mut().or(self.fallback.as_mut()) {
            if last.line + 1 == self.number && !s.is_empty() {
                last.after = Some(clip(&s));
            }
        }
        // A passing #[should_panic] test can print the very same trace.
        // Only promote a panic belonging to a test the runner marked failed.
        let tag = marker(&s).or_else(|| {
            let (name, tail) = s.strip_prefix("thread '")?.split_once("' ")?;
            let location = if let Some(rest) = tail.strip_prefix('(') {
                let (pid, rest) = rest.split_once(") ")?;
                if !digits(pid) {
                    return None;
                }
                rest
            } else {
                tail
            };
            location.strip_prefix("panicked at ")?;
            let expected = format!("test {name} ... FAILED");
            self.recent
                .iter()
                .any(|h| h.text == expected)
                .then_some(("rust", "panic"))
        });
        if let Some((ecosystem, reason)) = tag {
            let hit = Candidate {
                line: self.number,
                ecosystem,
                reason,
                text: s.clone(),
                before: self.previous.as_deref().map(clip),
                after: None,
            };
            if ecosystem == "ci" {
                self.fallback = Some(hit);
            } else {
                self.recent.retain(|prev| prev.text != s);
                if self.recent.len() == QUEUE {
                    self.recent.pop_front();
                }
                self.recent.push_back(hit);
            }
        }
        self.previous = (!s.is_empty()).then_some(s);
    }
    pub fn line_count(&self) -> usize {
        self.number
    }

    pub fn skipped_line(&mut self) {
        self.number += 1;
        self.previous = None;
    }
}

/// The input order is newest job first. No job name or separator comes from
/// log text. An edge supplies the job result, never a line in the file.
pub struct Job {
    pub id: u64,
    pub failed: bool,
    pub scan: Scan,
}

/// Budget the complete compact JSON payload, including escapes and delimiters.
/// Keep the byte count and omission statistics outside that payload.
fn frame(rows: &[Value]) -> Value {
    json!({"version":1,"evidence":rows})
}

pub struct Excerpt {
    pub payload: Value,
    pub bytes: usize,
    pub selected_lines: usize,
}

/// Try newer diagnostics first. A neighboring line never displaces a hit.
/// Stop at the first unfit hit per job instead of prioritizing shorter old ones.
pub fn render(jobs: &[Job], limits: Limits) -> Option<Excerpt> {
    let mut rows = Vec::new();
    let mut lines = 0;
    let mut extra = Vec::new();
    let mut budgets = Vec::new();
    for job in jobs
        .iter()
        .filter(|j| j.failed)
        .take(crate::ci_feedback::MAX_LOG_RUNS)
    {
        let start = rows.len();
        let mut used = 0;
        let fallback = job
            .scan
            .fallback
            .iter()
            .filter(|_| job.scan.recent.is_empty());
        for hit in job.scan.recent.iter().rev().chain(fallback) {
            if used >= limits.job_lines || lines >= limits.total_lines {
                break;
            }
            let row = json!({"job":job.id,"line":hit.line,"ecosystem":hit.ecosystem,
                "reason":hit.reason,"text":clip(&hit.text)});
            rows.push(row);
            if frame(&rows[start..]).to_string().len() > limits.job_bytes
                || frame(&rows).to_string().len() > limits.total_bytes
            {
                rows.pop();
                break;
            }
            extra.push((budgets.len(), hit));
            used += 1;
            lines += 1;
        }
        budgets.push((start..rows.len(), used));
    }
    if rows.is_empty() {
        return None;
    }
    // A line between two panics usually explains the first. Assign all
    // following context before offering remaining space to preceding lines.
    for following in [true, false] {
        for (i, &(j, hit)) in extra.iter().enumerate() {
            let (range, used) = &mut budgets[j];
            let (key, near, adj) = if following {
                ("after", &hit.after, hit.line + 1)
            } else {
                ("before", &hit.before, hit.line - 1)
            };
            if *used >= limits.job_lines || lines >= limits.total_lines {
                continue;
            }
            let Some(text) = near else {
                continue;
            };
            if rows[range.clone()].iter().any(|r| {
                r["line"] == adj
                    || (r["line"] == adj + 1 && r.get("before").is_some())
                    || (r["line"] == adj - 1 && r.get("after").is_some())
            }) {
                continue;
            }
            rows[i][key] = json!(text);
            if frame(&rows[range.clone()]).to_string().len() > limits.job_bytes
                || frame(&rows).to_string().len() > limits.total_bytes
            {
                rows[i].as_object_mut().unwrap().remove(key);
            } else {
                *used += 1;
                lines += 1;
            }
        }
    }
    let payload = frame(&rows);
    Some(Excerpt {
        bytes: payload.to_string().len(),
        payload,
        selected_lines: lines,
    })
}
