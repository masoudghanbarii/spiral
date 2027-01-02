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
    let line = out.trim().trim_start_matches('\u{feff}').trim_start();
    // gh run view --log-failed prepends job and step columns. Only
    // discard them if the third field begins with a runner timestamp.
    let prefixed = line.splitn(3, '\t').nth(2).and_then(untimestamp);
    untimestamp(line).or(prefixed).unwrap_or(line).into()
}

fn untimestamp(line: &str) -> Option<&str> {
    let (ts, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let ts = ts.strip_suffix('Z')?;
    let (clock, fraction) = ts.split_once('.').unwrap_or((ts, "0"));
    let shape = b"0000-00-00T00:00:00";
    (clock.len() == shape.len()
        && clock.bytes().zip(shape).all(|(c, &p)| {
            if p == b'0' {
                c.is_ascii_digit()
            } else {
                c == p
            }
        })
        && digits(fraction))
    .then(|| rest.trim_start())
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
    if s.starts_with("error[E") && s.contains("]: ") {
        return Some(("rust", "compiler"));
    }
    if s.starts_with("error: ") {
        if s.starts_with("error: could not compile ") || s.starts_with("error: test failed,") {
            return Some(("ci", "summary"));
        }
        return Some(("rust", "compiler"));
    }
    if s.strip_prefix("Diff in ")
        .and_then(|s| s.strip_suffix(':'))
        .and_then(|s| s.rsplit_once(':'))
        .is_some_and(|(file, n)| !file.is_empty() && digits(n))
    {
        return Some(("rust", "format"));
    }
    if s.starts_with("--- FAILED: ") || s.starts_with("FAILED: ") {
        return Some(("script", "step"));
    }
    if failed_name(s).is_some() {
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

fn failed_name(s: &str) -> Option<&str> {
    test_name(s.strip_suffix(" ... FAILED")?)
}

fn test_name(s: &str) -> Option<&str> {
    let name = s.strip_prefix("test ")?;
    Some(name.strip_suffix(" - should panic").unwrap_or(name))
}

fn rust_detail<'a>(s: &'a str, previous: Option<&'a str>) -> Option<(&'a str, &'static str)> {
    if let Some(name) = s
        .split_once(" ... Error: ")
        .and_then(|(header, _)| test_name(header))
    {
        return Some((name, "result"));
    }
    if s.starts_with("Error: ") {
        let name = previous?
            .strip_prefix("---- ")?
            .strip_suffix(" stdout ----")?;
        return Some((name, "result"));
    }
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
    Some((name, "panic"))
}

#[derive(Default)]
pub struct Scan {
    number: usize,
    previous: Option<String>,
    recent: VecDeque<Candidate>,
    // Keep diagnostics separate so they cannot evict the FAILED lines
    // needed to distinguish them from successful should_panic tests.
    details: VecDeque<(String, Candidate)>,
    serial: Option<(String, usize)>,
    step: Option<Candidate>,
    fallback: Option<Candidate>,
}

impl Scan {
    fn remember(&mut self, hit: Candidate) {
        self.recent.retain(|prev| {
            prev.text != hit.text
                && !(hit.ecosystem == "rust"
                    && hit.reason == "test"
                    && failed_name(&prev.text) == failed_name(&hit.text))
        });
        if self.recent.len() == QUEUE {
            self.recent.pop_front();
        }
        self.recent.push_back(hit);
    }

    // With one test thread and --nocapture, libtest can print the
    // test name and the verdict on different lines.
    fn serial_verdict(&mut self, s: &str) {
        if s.starts_with("test ") {
            self.serial = s
                .strip_suffix(" ...")
                .or_else(|| s.split_once(" ... Error: ").map(|(header, _)| header))
                .and_then(test_name)
                .map(|name| (name.into(), self.number));
        } else if s == "FAILED" {
            let Some((name, start)) = self.serial.take() else {
                return;
            };
            if let Some(i) = self
                .details
                .iter()
                .position(|(n, h)| n == &name && h.line >= start)
            {
                if let Some((_, hit)) = self.details.remove(i) {
                    self.remember(hit);
                }
            }
        } else if matches!(s, "ok" | "ignored" | "failures:") {
            self.serial = None;
        }
    }

    fn ranked(&self) -> Vec<&Candidate> {
        if self.recent.is_empty() {
            return self
                .step
                .as_ref()
                .or(self.fallback.as_ref())
                .into_iter()
                .collect();
        }
        let mut primary = Vec::new();
        let mut redundant = Vec::new();
        for hit in self.recent.iter().rev() {
            let detail = failed_name(&hit.text)
                .and_then(|name| self.details.iter().find(|(key, _)| key == name));
            if let Some((_, diagnostic)) = detail {
                primary.push(diagnostic);
                redundant.push(hit);
            } else {
                primary.push(hit);
            }
        }
        primary.sort_unstable_by_key(|hit| std::cmp::Reverse(hit.line));
        primary.extend(redundant);
        primary
    }

    /// Leave out oversized lines in their entirety rather than expose an
    /// unredacted prefix. Still count their original positions.
    pub fn push(&mut self, raw: &str) {
        self.number += 1;
        if raw.len() > MAX_LINE {
            self.previous = None;
            self.serial = None;
            return;
        }
        let s = plain(raw);
        for last in [
            self.recent.back_mut(),
            self.step.as_mut(),
            self.fallback.as_mut(),
            self.details.back_mut().map(|(_, c)| c),
        ]
        .into_iter()
        .flatten()
        {
            if last.line + 1 == self.number && !s.is_empty() {
                last.after = Some(clip(&s));
            }
        }
        self.serial_verdict(&s);
        let detail = rust_detail(&s, self.previous.as_deref());
        if let Some((ecosystem, reason)) = detail
            .map(|(_, reason)| ("rust", reason))
            .or_else(|| marker(&s))
        {
            let hit = Candidate {
                line: self.number,
                ecosystem,
                reason,
                text: s.clone(),
                before: self.previous.as_deref().map(clip),
                after: None,
            };
            if let Some((name, _)) = detail {
                self.details.retain(|(key, _)| key != name);
                if self.details.len() == QUEUE {
                    // Unconfirmed traces (including passing should_panic
                    // tests) must not displace a confirmed assertion.
                    let first_free = self.details.iter().position(|(name, _)| {
                        !self
                            .recent
                            .iter()
                            .any(|r| failed_name(&r.text) == Some(name.as_str()))
                    });
                    if let Some(index) = first_free {
                        self.details.remove(index);
                    }
                }
                if self.details.len() < QUEUE {
                    self.details.push_back((name.into(), hit));
                }
            } else if ecosystem == "script" {
                self.step = Some(hit);
            } else if ecosystem == "ci" {
                self.fallback = Some(hit);
            } else {
                self.remember(hit);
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
        self.serial = None;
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

fn add_context(
    rows: &mut [Value],
    range: std::ops::Range<usize>,
    i: usize,
    key: &str,
    text: &str,
    limits: Limits,
) -> bool {
    rows[i][key] = json!(text);
    if frame(&rows[range]).to_string().len() > limits.job_bytes
        || frame(rows).to_string().len() > limits.total_bytes
    {
        rows[i].as_object_mut().unwrap().remove(key);
        return false;
    }
    true
}

/// Try newer diagnostics first. Keep each panic with its message when possible.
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
        let ranked = job.scan.ranked();
        for &hit in &ranked {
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
            if hit.reason == "panic"
                && used < limits.job_lines
                && lines < limits.total_lines
                && !ranked.iter().any(|r| r.line == hit.line + 1)
            {
                let i = rows.len() - 1;
                if hit.after.as_deref().is_some_and(|text| {
                    add_context(&mut rows, start..i + 1, i, "after", text, limits)
                }) {
                    used += 1;
                    lines += 1;
                }
            }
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
            if add_context(&mut rows, range.clone(), i, key, text, limits) {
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
