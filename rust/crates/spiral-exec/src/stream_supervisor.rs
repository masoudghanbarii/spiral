//! spiral_exec::stream_supervisor - owns one logical relay stream (issue
//! #4681). It watches the open connection for silence and, once it judges
//! it silent, opens a replacement beside it. The old connection is
//! dropped only after the replacement delivered a whole frame and the old
//! one is still silent. A replacement that fails changes nothing but the
//! next attempt's time.
//!
//! Silence is judged only for a relay that has shown a keepalive (a `ping`
//! event or a `:` comment): a relay that sends none is quiet whenever it
//! is idle, and judging it would churn a healthy stream. smee.io pings
//! every 30 seconds, so [`Timing::silence_after_s`] is three of them.
//!
//! Each connection is read on its own thread
//! ([`CurlEventSource`](crate::stream::CurlEventSource)) and everything
//! already received is taken before a judgement, so work that blocks the
//! caller cannot make a healthy stream look silent. The relay is one-way
//! and uncompressed: there are no outbound control messages to starve.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use crate::stream::{reconnect_backoff_s, EventSource, Polled, SseOpener};

/// The wait before another try at a relay that refuses us.
pub const PARK_RETRY_S: u64 = 300;

/// The consecutive refusals that park: one 403 or 404 may be a deploy.
pub const PARK_AFTER_REFUSALS: u64 = 3;

/// How often a stream that is not live hands control back, so the caller
/// can look for a definition change.
const IDLE_EVERY_S: f64 = 5.0;

/// The supervisor's thresholds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Timing {
    /// Seconds without one line before an armed connection is silent.
    pub silence_after_s: f64,
    /// Seconds a replacement has to deliver its first frame.
    pub confirm_within_s: f64,
    /// Seconds after an overlap in which the two connections' copies of
    /// one event still count once.
    pub overlap_grace_s: f64,
    /// The judgement's cadence while nothing arrives.
    pub tick: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            silence_after_s: 90.0,
            confirm_within_s: 45.0,
            overlap_grace_s: 60.0,
            tick: Duration::from_millis(500),
        }
    }
}

/// What the supervisor says about the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamState {
    /// The connection delivers, or has not been judged silent.
    Live,
    /// Judged silent; waiting for the next replacement attempt.
    Silent,
    /// A replacement is connecting beside the current connection.
    Replacing,
    /// The relay refuses us; tried again only every [`PARK_RETRY_S`].
    Parked,
}

impl StreamState {
    /// The spelling in spans and the JSON API.
    pub fn word(self) -> &'static str {
        match self {
            StreamState::Live => "live",
            StreamState::Silent => "silent",
            StreamState::Replacing => "replacing",
            StreamState::Parked => "parked",
        }
    }
}

/// The silence judgement: a pure function of the last line's time and now.
/// Exactly [`Timing::silence_after_s`] of silence is silent.
pub fn judged_silent(last_line_at: f64, now: f64, armed: bool, timing: &Timing) -> bool {
    armed && now - last_line_at >= timing.silence_after_s
}

/// Whether an error class says the relay refuses us, so that another
/// connection would be refused too.
pub fn is_blocked(error: &str) -> bool {
    matches!(
        error,
        "http_401" | "http_403" | "http_404" | "http_410" | "http_451"
    )
}

/// One change of the supervisor's state.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamChange {
    /// The new state.
    pub state: StreamState,
    /// Why a replacement failed, as a safe error class.
    pub error: Option<String>,
    /// How long the current connection has been silent.
    pub silent_s: f64,
    /// The replacement took over: a new session starts here.
    pub swapped: bool,
}

/// What [`Supervisor::next`] hands the caller.
#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    /// The lines of one SSE frame, without the closing blank line.
    Frame(Vec<String>),
    /// The state changed.
    State(StreamChange),
    /// The stream is not live and nothing arrived for a while.
    Idle,
    /// The stream is gone and nothing replaces it: reconnect.
    Closed(Option<String>),
}

struct Connection<S> {
    source: S,
    id: u64,
    opened_at: f64,
    last_line_at: f64,
    heard: bool,
    pending: Vec<String>,
}

impl<S> Connection<S> {
    fn new(source: S, id: u64, now: f64) -> Self {
        Connection {
            source,
            id,
            opened_at: now,
            last_line_at: now,
            heard: false,
            pending: Vec::new(),
        }
    }
}

/// Confirm a replacement on an event, data or a heartbeat. An id alone
/// can precede a disconnect without the relay delivering anything.
fn is_frame(lines: &[String]) -> bool {
    lines.iter().any(|line| {
        [":", "event:", "data:"]
            .iter()
            .any(|field| line.starts_with(field))
    })
}

/// `event: ping` and `event: ready` frames, and frames of comments only,
/// carry nothing to judge twice.
fn is_control(frame: &[String]) -> bool {
    frame.iter().all(|line| line.starts_with(':'))
        || frame
            .iter()
            .filter_map(|line| line.strip_prefix("event:"))
            .any(|event| matches!(event.trim(), "ping" | "ready"))
}

fn is_keepalive(line: &str) -> bool {
    line.starts_with(':')
        || line
            .strip_prefix("event:")
            .is_some_and(|event| event.trim() == "ping")
}

/// One event as either connection spells it. A relay numbers its frames
/// per connection (smee's `id: 7`), so a bare number identifies nothing.
fn identity(frame: &[String]) -> String {
    let numbered = |line: &str| {
        line.strip_prefix("id:")
            .is_some_and(|id| id.trim().bytes().all(|b| b.is_ascii_digit()))
    };
    frame
        .iter()
        .filter(|line| !line.starts_with(':') && !line.starts_with("retry:") && !numbered(line))
        .fold(String::new(), |mut all, line| {
            all.push_str(line);
            all.push('\n');
            all
        })
}

/// The owner of one logical stream.
pub struct Supervisor<S: EventSource> {
    timing: Timing,
    current: Connection<S>,
    candidate: Option<Connection<S>>,
    state: StreamState,
    armed: bool,
    failures: u64,
    refusals: u64,
    idle_at: f64,
    retry_at: f64,
    connections: u64,
    /// Who delivered each event of an overlap, by connection id.
    ledger: HashMap<String, Vec<u64>>,
    ledger_until: f64,
    out: VecDeque<Output>,
    ended: Option<Option<String>>,
}

impl<S: EventSource> Supervisor<S> {
    /// Supervise `source`, opened at `now`. `armed` says an earlier
    /// connection of this relay already sent a keepalive.
    pub fn new(source: S, timing: Timing, armed: bool, now: f64) -> Self {
        Supervisor {
            timing,
            current: Connection::new(source, 0, now),
            candidate: None,
            state: StreamState::Live,
            armed,
            failures: 0,
            refusals: 0,
            idle_at: now,
            retry_at: now,
            connections: 0,
            ledger: HashMap::new(),
            ledger_until: now,
            out: VecDeque::new(),
            ended: None,
        }
    }

    /// The state now.
    pub fn state(&self) -> StreamState {
        self.state
    }

    /// Whether the relay has shown a keepalive.
    pub fn armed(&self) -> bool {
        self.armed
    }

    /// Whether the current connection sent anything at all.
    pub fn heard(&self) -> bool {
        self.current.heard
    }

    /// Block until there is a frame, a change or the end. `now` is read
    /// after every wait, so it must not go backwards.
    pub fn next<O>(&mut self, opener: &O, now: &dyn Fn() -> f64) -> Output
    where
        O: SseOpener<Source = S>,
    {
        loop {
            if let Some(output) = self.out.pop_front() {
                return output;
            }
            if let Some(error) = &self.ended {
                return Output::Closed(error.clone());
            }
            self.read_candidate(now());
            if !self.out.is_empty() {
                continue;
            }
            match self.current.source.poll_line(self.timing.tick) {
                Polled::Line(line) => self.current_line(line, now()),
                Polled::Closed => self.current_closed(now()),
                Polled::Idle => {
                    let now = now();
                    self.judge(opener, now);
                    if self.out.is_empty() && self.state != StreamState::Live && now >= self.idle_at
                    {
                        self.idle_at = now + IDLE_EVERY_S;
                        self.out.push_back(Output::Idle);
                    }
                }
            }
        }
    }

    fn change(&mut self, state: StreamState, error: Option<String>, now: f64, swapped: bool) {
        if self.state == state && error.is_none() && !swapped {
            return;
        }
        self.state = state;
        self.out.push_back(Output::State(StreamChange {
            state,
            error,
            silent_s: (now - self.current.last_line_at).max(0.0),
            swapped,
        }));
    }

    /// Queue one frame of connection `id`, unless it is the other
    /// connection's copy of an event already queued.
    fn deliver(&mut self, id: u64, frame: Vec<String>, now: f64) {
        let overlapping = self.candidate.is_some() || now < self.ledger_until;
        if !overlapping {
            self.ledger.clear();
        } else if !is_control(&frame) {
            let senders = self.ledger.entry(identity(&frame)).or_default();
            let mine = senders.iter().filter(|&&sender| sender == id).count();
            senders.push(id);
            if senders
                .iter()
                .any(|&other| other != id && senders.iter().filter(|&&s| s == other).count() > mine)
            {
                return;
            }
        }
        self.out.push_back(Output::Frame(frame));
    }

    /// Take what a connection about to be dropped had already received.
    fn retire(&mut self, mut connection: Connection<S>, now: f64) {
        self.ledger_until = now + self.timing.overlap_grace_s;
        while let Polled::Line(line) = connection.source.poll_line(Duration::ZERO) {
            if !line.is_empty() {
                connection.pending.push(line);
                continue;
            }
            let frame = std::mem::take(&mut connection.pending);
            if is_frame(&frame) && !is_control(&frame) {
                self.deliver(connection.id, frame, now);
            }
        }
    }

    fn current_line(&mut self, line: String, now: f64) {
        self.current.heard = true;
        self.current.last_line_at = now;
        self.armed |= is_keepalive(&line);
        // A line from the current connection: it was quiet, not dead.
        self.failures = 0;
        self.refusals = 0;
        self.retry_at = now;
        if let Some(candidate) = self.candidate.take() {
            self.retire(candidate, now);
        }
        self.change(StreamState::Live, None, now, false);
        if !line.is_empty() {
            self.current.pending.push(line);
        } else if !self.current.pending.is_empty() {
            let frame = std::mem::take(&mut self.current.pending);
            self.deliver(self.current.id, frame, now);
        }
    }

    fn current_closed(&mut self, now: f64) {
        // A last frame without a trailing blank is still a frame.
        let frame = std::mem::take(&mut self.current.pending);
        if !frame.is_empty() {
            self.deliver(self.current.id, frame, now);
        }
        let error = self.current.source.last_error();
        match self.candidate.take() {
            // Already connected beside it: it takes over, no gap.
            Some(candidate) => {
                self.ledger_until = now + self.timing.overlap_grace_s;
                self.current = candidate;
                self.change(StreamState::Live, None, now, true);
            }
            None => self.ended = Some(error),
        }
    }

    /// Read the replacement until its first whole frame confirms it.
    fn read_candidate(&mut self, now: f64) {
        while let Some(candidate) = self.candidate.as_mut() {
            match candidate.source.poll_line(Duration::ZERO) {
                Polled::Idle => return,
                Polled::Closed => {
                    let error = candidate.source.last_error();
                    self.candidate = None;
                    self.failed(error.unwrap_or_else(|| "stream_closed".into()), now);
                }
                Polled::Line(line) => {
                    candidate.heard = true;
                    candidate.last_line_at = now;
                    self.armed |= is_keepalive(&line);
                    if !line.is_empty() {
                        candidate.pending.push(line);
                    } else if is_frame(&candidate.pending) {
                        self.confirmed(now);
                        return;
                    } else {
                        candidate.pending.clear();
                    }
                }
            }
        }
    }

    /// The replacement works. It takes over only if the current
    /// connection has still sent nothing.
    fn confirmed(&mut self, now: f64) {
        let Some(mut candidate) = self.candidate.take() else {
            return;
        };
        let first = std::mem::take(&mut candidate.pending);
        let id = candidate.id;
        self.failures = 0;
        self.refusals = 0;
        self.ledger_until = now + self.timing.overlap_grace_s;
        // Whatever the current one sent in the meantime is read first;
        // one such line keeps it and drops the replacement.
        match self.current.source.poll_line(Duration::ZERO) {
            Polled::Line(line) => {
                self.current_line(line, now);
                if !is_control(&first) {
                    self.deliver(id, first, now);
                }
                self.retire(candidate, now);
                return;
            }
            Polled::Closed => {
                self.candidate = Some(candidate);
                self.current_closed(now);
            }
            Polled::Idle => {
                self.change(StreamState::Live, None, now, true);
                let old = std::mem::replace(&mut self.current, candidate);
                self.retire(old, now);
            }
        }
        if !is_control(&first) {
            self.deliver(id, first, now);
        }
        self.change(StreamState::Live, None, now, false);
    }

    fn failed(&mut self, error: String, now: f64) {
        self.refusals = if is_blocked(&error) {
            self.refusals.saturating_add(1)
        } else {
            0
        };
        let (state, wait) = if self.refusals >= PARK_AFTER_REFUSALS {
            (StreamState::Parked, PARK_RETRY_S)
        } else {
            let wait = reconnect_backoff_s(self.failures);
            (StreamState::Silent, wait)
        };
        self.failures = self.failures.saturating_add(1);
        self.retry_at = now + wait as f64;
        self.change(state, Some(error), now, false);
    }

    /// Nothing arrived for one tick.
    fn judge<O>(&mut self, opener: &O, now: f64)
    where
        O: SseOpener<Source = S>,
    {
        if let Some(candidate) = &self.candidate {
            if now - candidate.opened_at >= self.timing.confirm_within_s {
                self.candidate = None;
                self.failed("confirm_timeout".into(), now);
            }
            return;
        }
        if !judged_silent(self.current.last_line_at, now, self.armed, &self.timing) {
            return;
        }
        if now < self.retry_at {
            if self.state == StreamState::Live {
                self.change(StreamState::Silent, None, now, false);
            }
            return;
        }
        match opener.open() {
            Some(source) => {
                self.connections += 1;
                self.candidate = Some(Connection::new(source, self.connections, now));
                self.change(StreamState::Replacing, None, now, false);
            }
            None => {
                let error = opener.open_error().unwrap_or_else(|| "open_failed".into());
                self.failed(error, now);
            }
        }
    }
}

#[cfg(test)]
#[path = "stream_supervisor_tests.rs"]
mod tests;
