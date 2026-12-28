//! spiral_exec::stream - the relay connection of the intake (ADR-0001
//! D1, issue #40). Like every external effect in this crate, it sits
//! behind traits: [`EventSource`] yields the relay's lines, [`SseOpener`]
//! opens one connection, and the tests' fakes script both - no process
//! is spawned, no URL is reached (ADR-0001 D2). The shipped
//! [`CurlEventSource`] runs `curl -sS -N -H "Accept: text/event-stream"
//! <url>` and reads its stdout.
//!
//! The relay URL lives only in the opener's configuration and is never
//! part of a span or a log line (issue #40) - an [`EventSource`]'s error
//! is a safe class, an exit code or an error kind.
//!
//! The reconnect backoff is a pure function here; the caller decides
//! what sleeping on the number means, so no test waits a real second.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::stream_supervisor::Timing;

/// The reconnect backoff of the relay connection (issue #40): one
/// second after the first break, doubling from there (`1, 2, 4, 8, 16,
/// 32`), capped at 60 seconds and staying there. Pure: `attempt` counts
/// the failed (re)connects, resets to 0 on a success.
pub fn reconnect_backoff_s(attempt: u64) -> u64 {
    match attempt {
        0 => 1,
        a if a >= 6 => 60,
        a => 1 << a,
    }
}

/// How long a session must stay up before its loss starts a new streak
/// (issue #4674). Opening is no proof of health: a half-alive relay
/// accepts, then drops.
pub const STABLE_SESSION_S: f64 = 30.0;

/// What the loop does after one loss or one failed open (issue #4674).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reconnect {
    /// Seconds to wait before the next open; 0 reconnects at once.
    pub retry_in_s: u64,
    /// Consecutive losses and failed opens, this one included.
    pub streak: u64,
    /// The ladder step the wait came from, 1-based; 0 for the immediate
    /// reconnect.
    pub ladder_step: u64,
}

/// The reconnect policy (issue #4674), free of I/O. The first loss of a
/// streak reconnects at once; every later loss, and every failed open,
/// takes the next [`reconnect_backoff_s`] step. Only a session that
/// stayed up for [`STABLE_SESSION_S`] ends the streak.
#[derive(Debug, Default, Clone)]
pub struct ReconnectPolicy {
    streak: u64,
    rungs: u64,
}

impl ReconnectPolicy {
    /// An open session ended after `session_s` seconds. A length that is
    /// no proof of health (negative after a clock step, not a number)
    /// keeps the streak.
    pub fn session_lost(&mut self, session_s: f64) -> Reconnect {
        if session_s.is_finite() && session_s >= STABLE_SESSION_S {
            *self = ReconnectPolicy::default();
        }
        if self.streak == 0 {
            self.streak = 1;
            return Reconnect {
                retry_in_s: 0,
                streak: 1,
                ladder_step: 0,
            };
        }
        self.climb()
    }

    /// The open itself failed: there was no session, so never at once.
    pub fn open_failed(&mut self) -> Reconnect {
        self.climb()
    }

    fn climb(&mut self) -> Reconnect {
        let retry_in_s = reconnect_backoff_s(self.rungs);
        self.rungs = self.rungs.saturating_add(1);
        self.streak = self.streak.saturating_add(1);
        Reconnect {
            retry_in_s,
            streak: self.streak,
            ladder_step: self.rungs,
        }
    }
}

/// One bounded read of an [`EventSource`] (issue #4681).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Polled {
    /// The next line.
    Line(String),
    /// Nothing arrived in time; the stream is still open.
    Idle,
    /// The stream ended.
    Closed,
}

/// One connected event stream (issue #40): [`next_line`](Self::next_line)
/// yields the stream's lines one by one; `None` means the stream broke
/// or closed and the runner backs off and reopens. The runner drives
/// reconnects, so a broken source is not reused.
pub trait EventSource {
    /// The next line of the event stream, `None` at the end.
    fn next_line(&mut self) -> Option<String>;

    /// [`next_line`](Self::next_line) that waits at most `wait`. A
    /// source that never waits answers at once, and is never idle.
    fn poll_line(&mut self, wait: Duration) -> Polled {
        let _ = wait;
        self.next_line().map_or(Polled::Closed, Polled::Line)
    }

    /// A safe error class for the stream that just ended - an exit
    /// code, an error kind. Never the URL, never the secret.
    fn last_error(&self) -> Option<String> {
        None
    }
}

/// Opens one fresh [`EventSource`] (issue #40): the shipped
/// [`CurlEventSourceFactory`] runs `curl`; the tests'
/// [`FakeEventSourceFactory`] hands out scripted fakes. `None` means
/// even the open failed.
pub trait SseOpener {
    type Source: EventSource;

    /// One connection attempt, or `None` when it cannot start.
    fn open(&self) -> Option<Self::Source>;

    /// A safe error class for the open that just failed.
    fn open_error(&self) -> Option<String> {
        None
    }

    /// The seconds the supervisor judges silence by: they only go
    /// forward.
    fn clock_s(&self) -> f64 {
        static START: OnceLock<Instant> = OnceLock::new();
        START.get_or_init(Instant::now).elapsed().as_secs_f64()
    }

    /// The supervisor's thresholds.
    fn timing(&self) -> Timing {
        Timing::default()
    }
}

/// What curl writes to stderr after the transfer (`-w`), so an HTTP
/// refusal keeps its status. Never stdout: that is the relay's bytes.
const STATUS_MARK: &str = "spiral-http-status ";

/// The lines a reader thread may hold before it stops reading curl.
const READ_AHEAD_LINES: usize = 1024;

/// The shipped [`SseOpener`]: `curl -sS --fail -N -H "Accept: text/event-stream"
/// <url>` per connection (issue #40). `-N` disables curl's own
/// buffering, so lines arrive as the relay sends them. The URL is held
/// here and printed nowhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurlEventSourceFactory {
    /// The relay URL, from `$SPIRAL_HOME`/`local.toml` at the edge.
    url: String,
}

impl CurlEventSourceFactory {
    /// The shipped opener for `url`.
    pub fn new(url: &str) -> Self {
        CurlEventSourceFactory {
            url: url.to_string(),
        }
    }
}

impl SseOpener for CurlEventSourceFactory {
    type Source = CurlEventSource;

    fn open(&self) -> Option<CurlEventSource> {
        CurlEventSource::spawn(&self.url)
    }
}

/// The shipped [`EventSource`]: one live `curl` child, its stdout read
/// line by line on a thread of its own, so a read can time out. The child
/// is killed and reaped when the source drops; a stream's end records an
/// HTTP refusal (`http_<status>`), else the child's exit code
/// (`curl_exit_<code>`), or `read_failed` for a stdout error. Nothing
/// else is captured (issue #40: no URL, no secret in any span).
#[derive(Debug)]
pub struct CurlEventSource {
    child: Child,
    lines: Option<Receiver<Read>>,
    http_status: Option<u16>,
    last_error: Option<String>,
}

/// What the reader thread sends.
#[derive(Debug)]
enum Read {
    Line(String),
    Failed,
    Status(u16),
}

/// The status in curl's stderr. The text is dropped: it may name the URL.
fn status_in(stderr: &[u8]) -> Option<u16> {
    let text = String::from_utf8_lossy(stderr);
    let (_, after) = text.rsplit_once(STATUS_MARK)?;
    after.get(..3)?.parse().ok()
}

impl CurlEventSource {
    /// Spawn one `curl` against `url`; `None` when the process or its
    /// reader cannot start.
    pub fn spawn(url: &str) -> Option<CurlEventSource> {
        let mut curl = Command::new("curl");
        curl.args(["-sS", "--fail", "-N", "-H", "Accept: text/event-stream"])
            .arg("-w")
            .arg(format!("%{{stderr}}\\n{STATUS_MARK}%{{http_code}}\\n"))
            .arg(url);
        CurlEventSource::start(curl)
    }

    /// Run `command` and read it. The reader thread is never joined: a
    /// process that inherited the pipes would hold the drop with it.
    fn start(mut command: Command) -> Option<CurlEventSource> {
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .ok()?;
        // Built first: from here a failure drops it, which reaps curl.
        let mut source = CurlEventSource {
            child,
            lines: None,
            http_status: None,
            last_error: None,
        };
        let mut stdout = BufReader::new(source.child.stdout.take()?);
        let stderr = source.child.stderr.take()?;
        let (sender, receiver) = mpsc::sync_channel(READ_AHEAD_LINES);
        source.lines = Some(receiver);
        std::thread::Builder::new()
            .name("relay-reader".into())
            .spawn(move || {
                let mut after_cr = false;
                loop {
                    let read = match read_sse_line(&mut stdout, &mut after_cr) {
                        Ok(Some(line)) => Read::Line(line),
                        Ok(None) => break,
                        Err(_) => Read::Failed,
                    };
                    let failed = matches!(read, Read::Failed);
                    if sender.send(read).is_err() || failed {
                        return;
                    }
                }
                let mut said = Vec::new();
                let _ = io::Read::read_to_end(&mut io::Read::take(stderr, 4096), &mut said);
                if let Some(status) = status_in(&said) {
                    let _ = sender.send(Read::Status(status));
                }
            })
            .ok()?;
        Some(source)
    }

    /// The curl child's process id.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// EOF: the stream closed. The HTTP status or the exit code is the
    /// safe class (7 connect refused, 28 timeout, …); no code is
    /// "unknown_curl_end".
    fn end(&mut self) -> Polled {
        if self.last_error.is_none() {
            let code = self
                .child
                .wait()
                .ok()
                .and_then(|status| status.code())
                .unwrap_or(-1);
            self.last_error = Some(match self.http_status {
                Some(status) if status >= 400 => format!("http_{status}"),
                _ => format!("curl_exit_{code}"),
            });
        }
        Polled::Closed
    }

    fn accept(&mut self, read: Read) -> Option<Polled> {
        match read {
            Read::Line(line) => Some(Polled::Line(line)),
            Read::Status(status) => {
                self.http_status = Some(status);
                None
            }
            Read::Failed => {
                self.last_error = Some("read_failed".into());
                Some(Polled::Closed)
            }
        }
    }
}

/// Return lines like the scripted source does, without the wire delimiters.
/// A CR ends a line immediately. Waiting for a possible LF here could stall
/// delivery of a complete CR-only event on an otherwise idle connection.
fn read_sse_line(reader: &mut impl BufRead, after_cr: &mut bool) -> io::Result<Option<String>> {
    let mut line = Vec::new();
    loop {
        let bytes = match reader.fill_buf() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => other?,
        };
        if bytes.is_empty() {
            if line.is_empty() {
                return Ok(None);
            }
            break;
        }
        if std::mem::take(after_cr) && bytes[0] == b'\n' {
            reader.consume(1);
            continue;
        }
        if let Some(end) = bytes.iter().position(|&b| b == b'\r' || b == b'\n') {
            line.extend_from_slice(&bytes[..end]);
            *after_cr = bytes[end] == b'\r';
            reader.consume(end + 1);
            break;
        }
        line.extend_from_slice(bytes);
        let len = bytes.len();
        reader.consume(len);
    }
    String::from_utf8(line)
        .map(Some)
        .map_err(|_| io::ErrorKind::InvalidData.into())
}

impl EventSource for CurlEventSource {
    fn next_line(&mut self) -> Option<String> {
        loop {
            match self.poll_line(Duration::from_secs(3600)) {
                Polled::Line(line) => return Some(line),
                Polled::Closed => return None,
                Polled::Idle => {}
            }
        }
    }

    fn poll_line(&mut self, wait: Duration) -> Polled {
        loop {
            let received = match &self.lines {
                Some(lines) => lines.recv_timeout(wait),
                None => Err(RecvTimeoutError::Disconnected),
            };
            match received {
                Ok(read) => {
                    if let Some(polled) = self.accept(read) {
                        return polled;
                    }
                }
                Err(RecvTimeoutError::Timeout) => return Polled::Idle,
                Err(RecvTimeoutError::Disconnected) => return self.end(),
            }
        }
    }

    fn last_error(&self) -> Option<String> {
        self.last_error.clone()
    }
}

impl Drop for CurlEventSource {
    fn drop(&mut self) {
        // The receiver first: a reader blocked on a full channel ends.
        self.lines = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The tests' [`EventSource`]: a scripted line list, one call per line,
/// then `None`. `last_error` is whatever the script says the break was.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FakeEventSource {
    lines: VecDeque<String>,
    error: Option<String>,
}

impl FakeEventSource {
    /// A fake that yields `lines` in order.
    pub fn new<I, L>(lines: I) -> Self
    where
        I: IntoIterator<Item = L>,
        L: Into<String>,
    {
        FakeEventSource {
            lines: lines.into_iter().map(Into::into).collect(),
            error: None,
        }
    }

    /// A fake that yields `lines` and then ends with `error` as its
    /// last-error class.
    pub fn new_broken<I, L>(lines: I, error: &str) -> Self
    where
        I: IntoIterator<Item = L>,
        L: Into<String>,
    {
        FakeEventSource {
            lines: lines.into_iter().map(Into::into).collect(),
            error: Some(error.to_string()),
        }
    }
}

impl EventSource for FakeEventSource {
    fn next_line(&mut self) -> Option<String> {
        self.lines.pop_front()
    }

    fn last_error(&self) -> Option<String> {
        self.error.clone()
    }
}

/// The tests' [`SseOpener`]: a script of open attempts, `Some(fake)` or
/// `None` per call, marking itself exhausted when the script runs out -
/// the intake runner's stop hook watches that flag, so a test's stream
/// loop ends instead of retrying forever.
#[derive(Debug, Clone, Default)]
pub struct FakeEventSourceFactory {
    script: Rc<Script>,
}

/// The shared, observable script of an opener.
#[derive(Debug, Default)]
struct Script {
    sources: std::cell::RefCell<VecDeque<Option<FakeEventSource>>>,
    exhausted: Cell<bool>,
}

impl FakeEventSourceFactory {
    /// An opener whose attempts are handed out in script order; empty
    /// scripts open nothing.
    pub fn new<I, S>(script: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<Option<FakeEventSource>>,
    {
        FakeEventSourceFactory {
            script: Rc::new(Script {
                sources: RefCell::new(script.into_iter().map(Into::into).collect()),
                exhausted: Cell::new(false),
            }),
        }
    }

    /// Whether the script has run out - a test's stop hook ends the
    /// stream loop here.
    pub fn is_exhausted(&self) -> bool {
        self.script.exhausted.get()
    }
}

impl SseOpener for FakeEventSourceFactory {
    type Source = FakeEventSource;

    fn open(&self) -> Option<FakeEventSource> {
        match self.script.sources.borrow_mut().pop_front() {
            Some(scripted) => scripted,
            None => {
                self.script.exhausted.set(true);
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_drop_does_not_wait_for_a_process_that_inherited_the_pipes() {
        let mut shell = Command::new("sh");
        shell.args(["-c", "sleep 20 & echo $!; wait"]);
        let Some(mut source) = CurlEventSource::start(shell) else {
            return assert_eq!("sh", "did not start");
        };
        let sleeper = source.next_line().unwrap_or_default();
        let before = Instant::now();
        drop(source);
        assert!(before.elapsed() < Duration::from_secs(10));
        let _ = Command::new("kill").arg(sleeper).status();
    }

    #[test]
    fn the_wire_reader_returns_the_same_lines_as_the_fake() -> io::Result<()> {
        for ending in ["\n", "\r\n", "\r"] {
            let input = ["data: ação", "", "data: B", "", ""].join(ending);
            for size in 1..=input.len() {
                let mut reader = BufReader::with_capacity(size, input.as_bytes());
                let mut after_cr = false;
                for expected in ["data: ação", "", "data: B", ""] {
                    let line = read_sse_line(&mut reader, &mut after_cr)?;
                    assert_eq!(line.as_deref(), Some(expected));
                }
                assert_eq!(read_sse_line(&mut reader, &mut after_cr)?, None);
            }
        }
        Ok(())
    }

    #[test]
    fn mixed_endings_keep_blank_lines_and_the_unterminated_tail() -> io::Result<()> {
        let mut reader = &b"\r\n: ping\rdata: X\n\rdata: Y"[..];
        let mut after_cr = false;
        for expected in ["", ": ping", "data: X", "", "data: Y"] {
            let line = read_sse_line(&mut reader, &mut after_cr)?;
            assert_eq!(line.as_deref(), Some(expected));
        }
        assert_eq!(read_sse_line(&mut reader, &mut after_cr)?, None);
        Ok(())
    }

    #[test]
    fn a_cr_dispatches_before_the_next_read_and_read_errors_propagate() -> io::Result<()> {
        struct Broken;
        impl io::Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::ConnectionReset.into())
            }
        }
        use io::Read;
        let mut reader = BufReader::new(b"data: X\r\r".as_slice().chain(Broken));
        let mut after_cr = false;
        let mut next = || read_sse_line(&mut reader, &mut after_cr);
        assert_eq!(next()?.as_deref(), Some("data: X"));
        assert_eq!(next()?.as_deref(), Some(""));
        assert_eq!(next().unwrap_err().kind(), io::ErrorKind::ConnectionReset);

        let mut partial = BufReader::new(b"data: unfinished".as_slice().chain(Broken));
        let error = read_sse_line(&mut partial, &mut false).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        Ok(())
    }

    #[test]
    fn invalid_utf8_does_not_turn_into_a_valid_line() {
        let mut reader = &b"data: \xc3\n"[..];
        let error = read_sse_line(&mut reader, &mut false).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn the_backoff_doubles_to_sixty() {
        let expected = [1, 2, 4, 8, 16, 32, 60, 60, 60];
        for (attempt, seconds) in expected.iter().enumerate() {
            assert_eq!(reconnect_backoff_s(attempt as u64), *seconds);
        }
    }

    fn waits(policy: &mut ReconnectPolicy, sessions: &[f64]) -> Vec<u64> {
        sessions
            .iter()
            .map(|s| policy.session_lost(*s).retry_in_s)
            .collect()
    }

    #[test]
    fn only_the_first_loss_of_a_streak_reconnects_at_once() {
        let mut policy = ReconnectPolicy::default();
        assert_eq!(
            waits(&mut policy, &[0.0; 10]),
            [0, 1, 2, 4, 8, 16, 32, 60, 60, 60]
        );
        let next = policy.session_lost(0.0);
        assert_eq!((next.streak, next.ladder_step), (11, 10));
    }

    #[test]
    fn a_session_that_stayed_up_starts_the_ladder_over() {
        let mut policy = ReconnectPolicy::default();
        waits(&mut policy, &[1.0; 5]);
        assert_eq!(waits(&mut policy, &[STABLE_SESSION_S, 1.0, 1.0]), [0, 1, 2]);
        // One second short is not stable.
        assert_eq!(waits(&mut policy, &[STABLE_SESSION_S - 1.0]), [4]);
    }

    #[test]
    fn a_broken_clock_never_clears_the_streak() {
        let mut policy = ReconnectPolicy::default();
        assert_eq!(
            waits(&mut policy, &[0.0, -3600.0, f64::NAN, f64::INFINITY]),
            [0, 1, 2, 4]
        );
    }

    #[test]
    fn a_failed_open_always_waits() {
        let mut cold = ReconnectPolicy::default();
        let waited: Vec<u64> = (0..3).map(|_| cold.open_failed().retry_in_s).collect();
        assert_eq!(waited, [1, 2, 4]);

        let mut lost = ReconnectPolicy::default();
        assert_eq!(lost.session_lost(0.0).retry_in_s, 0);
        assert_eq!(lost.open_failed().retry_in_s, 1);
        assert_eq!(lost.session_lost(0.0).retry_in_s, 2);
    }

    #[test]
    fn the_fake_yields_its_script_then_ends() {
        let mut source = FakeEventSource::new(["line-one", "line-two"]);
        assert_eq!(source.next_line().as_deref(), Some("line-one"));
        assert_eq!(source.next_line().as_deref(), Some("line-two"));
        assert_eq!(source.next_line(), None);
        assert_eq!(source.last_error(), None);

        let mut broken = FakeEventSource::new_broken(Vec::<String>::new(), "curl_exit_7");
        assert_eq!(broken.next_line(), None);
        assert_eq!(broken.last_error().as_deref(), Some("curl_exit_7"));
    }

    #[test]
    fn the_fake_opener_hands_out_its_script_and_marks_exhaustion() {
        let opener = FakeEventSourceFactory::new([
            Some(FakeEventSource::new(["a"])),
            None, // a scripted failed-open attempt, not exhaustion
            Some(FakeEventSource::new(["b"])),
        ]);
        let first = opener.open();
        assert!(first.is_some());
        assert!(!opener.is_exhausted());
        // The scripted failed attempt: None, but the script lives on.
        assert_eq!(opener.open(), None);
        assert!(!opener.is_exhausted());
        assert!(opener.open().is_some());
        assert!(!opener.is_exhausted());
        // Past the script's end: open fails and exhaustion is marked,
        // permanently.
        assert_eq!(opener.open(), None);
        assert!(opener.is_exhausted());
        assert_eq!(opener.open(), None);
        assert!(opener.is_exhausted());
    }
}
