//! spiral_exec::stream — the transport side of the Rust intake (ADR-0001
//! D1, issue #40): an [`EventSource`] that yields raw SSE lines, the
//! [`CurlEventSource`] that runs `curl -sS -N` against the relay URL and
//! reconnects with a 1→60 s backoff, and the [`FakeEventSource`] tests
//! use instead of a process or a network (the issue's own rule: no test
//! spawns a process or touches the net).
//!
//! The daemon's reconnect semantics, ported from
//! `docs/adr/0001/assets/daemon-snapshot/intake-rules.md` gate 0: fixed
//! 1 s on stream close, exponential 1→60 s on connect failure, and the
//! caller owns the clock — it stamps [`stream_open`], [`stream_error`]
//! and [`stream_recovered`] spans with the outage gap itself.

use std::io::{BufRead, BufReader};
use std::process::{Child, ChildStdout, Command, Stdio};

/// A source of raw SSE lines. One `next_lines` call yields one frame's
/// raw lines; `Ok(None)` means the stream ended and a reconnect may
/// follow (or the source is exhausted).
pub trait EventSource {
    fn next_lines(&mut self) -> std::io::Result<Option<Vec<String>>>;
    /// The transport name for the stream spans (`source` attribute).
    fn describe(&self) -> &str;
}

/// In-memory source for tests: replays pre-cut SSE frames, optionally
/// reporting one outage (`Ok(None)`) before recovering.
#[derive(Debug, Default)]
pub struct FakeEventSource {
    pub frames: Vec<Vec<String>>,
    pub index: usize,
    /// Set when the fake should report one outage before recovering.
    pub error_then_recover: bool,
    pub error_reported: bool,
}

impl EventSource for FakeEventSource {
    fn next_lines(&mut self) -> std::io::Result<Option<Vec<String>>> {
        if self.error_then_recover && !self.error_reported {
            self.error_reported = true;
            return Ok(None);
        }
        let Some(frame) = self.frames.get(self.index) else {
            return Ok(None);
        };
        self.index += 1;
        Ok(Some(frame.clone()))
    }

    fn describe(&self) -> &str {
        "fake"
    }
}

/// The real transport: `curl -sS -N -H "Accept: text/event-stream" <url>`
/// with the daemon's reconnect cadence. The child and its stdout reader
/// persist across calls so no buffered partial line is ever dropped; the
/// child is killed on drop.
#[derive(Debug)]
pub struct CurlEventSource {
    url: String,
    child: Option<Child>,
    stdout: Option<BufReader<ChildStdout>>,
    backoff: u64,
}

impl CurlEventSource {
    pub fn new(url: String) -> Self {
        CurlEventSource {
            url,
            child: None,
            stdout: None,
            backoff: 1,
        }
    }

    /// Seconds to wait before the next (re)connect attempt: 1, doubling
    /// to 60 after connect failures (the daemon's backoff).
    pub fn backoff_seconds(&self) -> u64 {
        self.backoff
    }

    fn spawn(&mut self) -> std::io::Result<()> {
        let mut child = Command::new("curl")
            .args(["-sS", "-N", "-H", "Accept: text/event-stream"])
            .arg(&self.url)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdout = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| std::io::Error::other("curl has no stdout"))?,
        );
        self.child = Some(child);
        self.stdout = Some(stdout);
        self.backoff = 1;
        Ok(())
    }
}

impl Drop for CurlEventSource {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl EventSource for CurlEventSource {
    fn next_lines(&mut self) -> std::io::Result<Option<Vec<String>>> {
        if self.stdout.is_none() {
            self.spawn()
                .map_err(|e| std::io::Error::other(format!("spawn curl: {e}")))?;
        }
        let Some(reader) = self.stdout.as_mut() else {
            return Ok(None);
        };
        let mut frame: Vec<String> = Vec::new();
        let mut line = String::new();
        loop {
            line.clear();
            let read = reader.read_line(&mut line)?;
            if read == 0 {
                // curl's EOF: the stream ended; the caller reconnects with
                // the current backoff. Drop the reader so the next call
                // spawns fresh.
                if let Some(child) = self.child.as_mut() {
                    let _ = child.wait();
                }
                self.child = None;
                self.stdout = None;
                if self.backoff < 60 {
                    self.backoff = (self.backoff * 2).min(60);
                }
                return Ok(None);
            }
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                if !frame.is_empty() {
                    return Ok(Some(frame));
                }
                continue;
            }
            frame.push(line.to_string());
        }
    }

    fn describe(&self) -> &str {
        "curl"
    }
}
