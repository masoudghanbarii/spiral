//! The supervisor against scripted connections on one simulated clock: a
//! source's line arrives at its scripted second, and waiting for one that
//! has not arrived advances the clock.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

use super::*;

type Clock = Rc<Cell<f64>>;
/// `(second, line)`; `None` ends the stream.
type Script = Vec<(f64, Option<String>)>;

struct Source {
    clock: Clock,
    script: VecDeque<(f64, Option<String>)>,
    error: String,
    dropped: Rc<RefCell<Vec<usize>>>,
    number: usize,
}

impl EventSource for Source {
    fn next_line(&mut self) -> Option<String> {
        None
    }

    fn poll_line(&mut self, wait: Duration) -> Polled {
        match self.script.front() {
            Some((at, _)) if *at <= self.clock.get() => match self.script.pop_front() {
                Some((_, Some(line))) => Polled::Line(line),
                _ => Polled::Closed,
            },
            _ => {
                if !wait.is_zero() {
                    self.clock.set(self.clock.get() + 1.0);
                }
                Polled::Idle
            }
        }
    }

    fn last_error(&self) -> Option<String> {
        Some(self.error.clone())
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.dropped.borrow_mut().push(self.number);
    }
}

/// Connection 0 is the current one; each `open` hands out the next.
#[derive(Default)]
struct Opener {
    clock: Clock,
    scripts: RefCell<VecDeque<Option<(Script, &'static str)>>>,
    opened_at: RefCell<Vec<f64>>,
    dropped: Rc<RefCell<Vec<usize>>>,
}

impl Opener {
    fn source(&self, script: Script, error: &str, number: usize) -> Source {
        Source {
            clock: self.clock.clone(),
            script: script.into(),
            error: error.into(),
            dropped: self.dropped.clone(),
            number,
        }
    }
}

impl SseOpener for Opener {
    type Source = Source;

    fn open(&self) -> Option<Source> {
        self.opened_at.borrow_mut().push(self.clock.get());
        let number = self.opened_at.borrow().len();
        let (mut script, error) = self.scripts.borrow_mut().pop_front()??;
        // A candidate's script counts from its own open.
        for step in &mut script {
            step.0 += self.clock.get();
        }
        Some(self.source(script, error, number))
    }
}

fn frame(at: f64, event: &str, data: &str) -> Script {
    [
        format!("event: {event}"),
        format!("data: {data}"),
        String::new(),
    ]
    .into_iter()
    .map(|line| (at, Some(line)))
    .collect()
}

fn ping(at: f64) -> Script {
    frame(at, "ping", "{}")
}

fn ready(at: f64) -> Script {
    frame(at, "ready", "{}")
}

fn end(at: f64) -> Script {
    vec![(at, None)]
}

struct Run {
    /// The data of every non-control frame, in order.
    events: Vec<String>,
    /// `(second, state, swapped)` of every change.
    changes: Vec<(f64, StreamState, bool)>,
    opened_at: Vec<f64>,
    /// Connection numbers in the order they were dropped before the end.
    dropped: Vec<usize>,
    closed_at: Option<f64>,
}

/// Supervise until `until` seconds or the close.
fn run(current: Script, candidates: Vec<Option<(Script, &'static str)>>, until: f64) -> Run {
    let opener = Opener {
        scripts: RefCell::new(candidates.into()),
        ..Opener::default()
    };
    let clock = opener.clock.clone();
    let now = move || clock.get();
    let source = opener.source(current, "curl_exit_18", 0);
    let mut link = Supervisor::new(source, Timing::default(), false, 0.0);
    let mut seen = Run {
        events: Vec::new(),
        changes: Vec::new(),
        opened_at: Vec::new(),
        dropped: Vec::new(),
        closed_at: None,
    };
    loop {
        let output = link.next(&opener, &now);
        if opener.clock.get() > until {
            break;
        }
        match output {
            Output::Frame(lines) if !is_control(&lines) => seen.events.extend(
                lines
                    .iter()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .map(str::to_string),
            ),
            Output::Frame(_) | Output::Idle => {}
            Output::State(change) => {
                seen.changes
                    .push((opener.clock.get(), change.state, change.swapped))
            }
            Output::Closed(_) => {
                seen.closed_at = Some(opener.clock.get());
                break;
            }
        }
    }
    seen.opened_at = opener.opened_at.borrow().clone();
    // The read that passed the horizon may have dialled beyond it.
    seen.opened_at.retain(|at| *at <= until);
    seen.dropped = opener.dropped.borrow().clone();
    seen
}

fn states(run: &Run) -> Vec<StreamState> {
    run.changes.iter().map(|change| change.1).collect()
}

use StreamState::{Live, Parked, Replacing, Silent};

#[test]
fn retiring_a_relay_skips_a_bare_id_and_keeps_the_next_delivery() {
    let opener = Opener::default();
    let mut link = Supervisor::new(opener.source(vec![], "", 0), Timing::default(), true, 0.0);
    let queued = ["id: 8", "", "id: 9", "data: next", ""]
        .into_iter()
        .map(|line| (0.0, Some(line.to_owned())))
        .collect();
    link.retire(Connection::new(opener.source(queued, "", 1), 1, 0.0), 0.0);

    let frames: Vec<_> = link
        .out
        .iter()
        .filter_map(|output| match output {
            Output::Frame(lines) => Some(lines.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(frames, vec![vec!["id: 9", "data: next"]]);
}

#[test]
fn the_boundary_is_silent_and_an_unarmed_relay_never_is() {
    let timing = Timing::default();
    assert!(!judged_silent(10.0, 99.999, true, &timing));
    assert!(judged_silent(10.0, 100.0, true, &timing));
    assert!(!judged_silent(10.0, 1e9, false, &timing));
    // Three of smee's 30 second pings.
    assert_eq!(timing.silence_after_s, 90.0);
}

#[test]
fn an_idle_relay_with_keepalives_is_left_alone() {
    let current = (0..20).flat_map(|n| ping(f64::from(n) * 30.0)).collect();
    let seen = run(current, vec![], 570.0);
    assert_eq!(seen.opened_at, Vec::<f64>::new());
    assert_eq!(states(&seen), []);
}

#[test]
fn a_quiet_relay_without_keepalives_is_left_alone() {
    let current = [ready(0.0), frame(5000.0, "issues", "late"), end(5001.0)].concat();
    let seen = run(current, vec![], 5000.0);
    assert_eq!(seen.opened_at, Vec::<f64>::new());
    assert_eq!(seen.events, ["late"]);
}

#[test]
fn a_silent_connection_is_dropped_only_after_the_replacement_delivers() {
    let current = [ping(0.0), end(1e9)].concat();
    let replacement = [ready(7.0), frame(9.0, "issues", "new"), end(1e9)].concat();
    let seen = run(current, vec![Some((replacement, ""))], 180.0);
    assert_eq!(seen.opened_at, [90.0]);
    assert_eq!(seen.changes, [(90.0, Replacing, false), (97.0, Live, true)]);
    assert_eq!(seen.dropped, [0]);
    assert_eq!(seen.events, ["new"]);
    assert_eq!(seen.closed_at, None);
}

#[test]
fn a_current_connection_that_speaks_again_is_kept() {
    let current = [ping(0.0), frame(100.0, "issues", "back"), end(1e9)].concat();
    let replacement = [ready(30.0), end(1e9)].concat();
    let seen = run(current, vec![Some((replacement, ""))], 180.0);
    assert_eq!(states(&seen), [Replacing, Live]);
    assert_eq!(seen.dropped, [1]);
    assert_eq!(seen.events, ["back"]);
}

#[test]
fn a_frame_in_the_second_of_the_confirmation_keeps_the_current_one() {
    let current = [ping(0.0), frame(95.0, "issues", "just"), end(1e9)].concat();
    let replacement = [ready(5.0), end(1e9)].concat();
    let seen = run(current, vec![Some((replacement, ""))], 150.0);
    assert_eq!(seen.dropped, [1]);
    assert_eq!(seen.events, ["just"]);
}

#[test]
fn a_failed_replacement_changes_nothing_but_the_next_try() {
    let current = [ping(0.0), end(1e9)].concat();
    let dies = (end(0.0), "curl_exit_7");
    // A success status with an error page is not a confirmation.
    let page = (
        vec![
            (0.0, Some("<html>".to_string())),
            (0.0, Some(String::new())),
            (0.0, None),
        ],
        "curl_exit_0",
    );
    let hangs = (end(1e9), "");
    let pings = (1..20).flat_map(|n| ping(f64::from(n) * 30.0));
    let good = (ready(0.0).into_iter().chain(pings).collect(), "");
    let seen = run(
        current,
        vec![Some(dies), None, Some(page), Some(hangs), Some(good)],
        300.0,
    );
    assert_eq!(seen.opened_at.len(), 5);
    assert_eq!(seen.closed_at, None);
    // The silent connection outlived all four failures.
    assert_eq!(seen.dropped, [1, 3, 4, 0]);
    // The waits climb, and the hung one is given up after 45 seconds.
    assert!(seen.opened_at[4] - seen.opened_at[3] >= 45.0);
    assert_eq!(seen.changes.last().map(|c| (c.1, c.2)), Some((Live, true)));
}

#[test]
fn a_replacement_that_is_ready_after_its_deadline_is_not_used() {
    let current = [ping(0.0), end(1e9)].concat();
    let late = ([ready(60.0), end(1e9)].concat(), "");
    let seen = run(current, vec![Some(late), None], 150.0);
    assert_eq!(seen.dropped, [1]);
    assert_eq!(
        seen.changes[..2],
        [(90.0, Replacing, false), (135.0, Silent, false)]
    );
}

#[test]
fn a_refused_replacement_parks_and_keeps_the_current_connection() {
    let current = [ping(0.0), end(1e9)].concat();
    let refused = || Some((end(0.0), "http_404"));
    let seen = run(
        current,
        vec![refused(), refused(), refused(), refused()],
        500.0,
    );
    // Two refusals back off like any failure; the third parks.
    assert_eq!(
        states(&seen)[..6],
        [Replacing, Silent, Replacing, Silent, Replacing, Parked]
    );
    assert_eq!(seen.opened_at.len(), 4);
    assert!(seen.opened_at[2] - seen.opened_at[1] < 10.0);
    assert!(seen.opened_at[3] - seen.opened_at[2] >= 300.0);
    assert_eq!(seen.dropped, [1, 2, 3, 4]);
}

#[test]
fn events_both_connections_deliver_count_once() {
    // Same events, each connection numbering its own frames.
    let numbered = |at: f64, id: u32, data: &str| {
        let mut lines = vec![(at, Some(format!("id: {id}")))];
        lines.extend(frame(at, "issues", data));
        lines
    };
    // The current one speaks in the second the replacement, which already
    // got both, is confirmed.
    let current = [
        ping(0.0),
        numbered(95.0, 7, "one"),
        numbered(95.0, 8, "two"),
        numbered(96.0, 9, "two"),
        end(1e9),
    ]
    .concat();
    let replacement = [numbered(5.0, 1, "one"), numbered(5.0, 2, "two")].concat();
    let replacement = [replacement, end(1e9)].concat();
    let seen = run(current, vec![Some((replacement, ""))], 160.0);
    // The second "two" of one connection is the relay's own redelivery.
    assert_eq!(seen.events, ["one", "two", "two"]);
}

#[test]
fn an_id_alone_cannot_retire_the_connection_with_the_next_delivery() {
    let current = [ping(0.0), frame(95.0, "issues", "next"), end(1e9)].concat();
    let replacement = vec![
        (0.0, Some("id: 8".into())),
        (0.0, Some(String::new())),
        (1e9, None),
    ];
    let seen = run(current, vec![Some((replacement, ""))], 120.0);
    assert_eq!(seen.events, ["next"]);
    assert_eq!(seen.dropped, [1]);
    assert!(!seen.changes.iter().any(|change| change.2));
}

#[test]
fn a_swap_reads_each_event_of_the_overlap_once() {
    let current = [ping(0.0), end(1e9)].concat();
    let replacement = [
        frame(1.0, "issues", "first"),
        frame(2.0, "issues", "second"),
        end(1e9),
    ]
    .concat();
    let seen = run(current, vec![Some((replacement, ""))], 130.0);
    assert_eq!(seen.events, ["first", "second"]);
    assert_eq!(seen.dropped, [0]);
}

#[test]
fn a_current_connection_that_ends_hands_over_to_the_one_connecting() {
    let current = [ping(0.0), frame(100.0, "issues", "last"), end(100.0)].concat();
    // Not confirmed yet at second 100 ...
    let replacement = [frame(30.0, "issues", "next"), end(40.0)].concat();
    let ended = [ping(0.0), end(100.0)].concat();
    let seen = run(
        ended,
        vec![Some((replacement.clone(), "curl_exit_56"))],
        200.0,
    );
    // Handed over unconfirmed, it reads as live, not replacing.
    assert_eq!(states(&seen), [Replacing, Live]);
    assert_eq!(seen.events, ["next"]);
    assert_eq!(seen.closed_at, Some(130.0));
    // ... while a line from the current one drops it first.
    let seen = run(current, vec![Some((replacement, ""))], 200.0);
    assert_eq!(seen.events, ["last"]);
    assert_eq!(seen.closed_at, Some(100.0));
}

#[test]
fn shutdown_drops_both_connections() {
    let current = [ping(0.0), end(1e9)].concat();
    let hangs = (end(1e9), "");
    let opener = Opener {
        scripts: RefCell::new(vec![Some(hangs)].into()),
        ..Opener::default()
    };
    let clock = opener.clock.clone();
    let source = opener.source(current, "", 0);
    let mut link = Supervisor::new(source, Timing::default(), false, 0.0);
    while link.state() != Replacing {
        link.next(&opener, &|| clock.get());
    }
    assert!(opener.dropped.borrow().is_empty());
    drop(link);
    assert_eq!(opener.dropped.borrow().len(), 2);
}

#[test]
fn work_that_blocks_the_caller_does_not_make_a_healthy_stream_silent() {
    // Pings keep arriving while the caller is away for ten minutes.
    let current: Script = (0..40).flat_map(|n| ping(f64::from(n) * 30.0)).collect();
    let opener = Opener::default();
    let clock = opener.clock.clone();
    let source = opener.source(current, "", 0);
    let mut link = Supervisor::new(source, Timing::default(), false, 0.0);
    link.next(&opener, &|| clock.get());
    clock.set(600.0);
    while clock.get() < 900.0 {
        link.next(&opener, &|| clock.get());
    }
    assert!(opener.opened_at.borrow().is_empty());
}

#[test]
fn soak_silence_failures_and_blocked_reader_together() {
    // Fifty connections, each dying silently after a few pings and events;
    // every other replacement attempt fails first.
    let connection = |n: u32| {
        [
            ready(0.0),
            frame(1.0, "issues", &format!("event-{n}")),
            ping(30.0),
            end(1e9),
        ]
        .concat()
    };
    let mut candidates = Vec::new();
    for n in 1..50 {
        if n % 2 == 0 {
            candidates.push(Some((end(0.0), "curl_exit_7")));
        }
        candidates.push(Some((connection(n), "")));
    }
    let attempts = candidates.len();
    let seen = run(connection(0), candidates, 49.0 * 130.0);
    let expected: Vec<String> = (0..seen.events.len())
        .map(|n| format!("event-{n}"))
        .collect();
    assert_eq!(seen.events, expected);
    assert!(seen.events.len() >= 49, "{}", seen.events.len());
    assert!(seen.opened_at.len() >= attempts);
    assert_eq!(seen.closed_at, None);
    assert!(states(&seen)
        .iter()
        .all(|s| matches!(s, Live | Silent | Replacing)));
}

#[cfg(unix)]
mod real_curl {
    //! The shipped source against a relay on the loopback.

    use super::*;
    use crate::stream::{CurlEventSource, CurlEventSourceFactory};
    use std::io::{self, Read, Write};
    use std::net::{TcpListener, TcpStream};

    /// Answer each connection with the next response and hold it open.
    fn relay(responses: Vec<&'static str>) -> io::Result<String> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/channel", listener.local_addr()?);
        std::thread::spawn(move || {
            let mut held: Vec<TcpStream> = Vec::new();
            for response in responses {
                let Ok((mut socket, _)) = listener.accept() else {
                    return;
                };
                let _ = socket.read(&mut [0; 4096]);
                let _ = socket.write_all(response.as_bytes());
                held.push(socket);
            }
            std::thread::sleep(Duration::from_secs(30));
        });
        Ok(url)
    }

    /// `kill -0`: a reaped child no longer exists.
    fn alive(pid: u32) -> io::Result<bool> {
        Ok(std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()?
            .success())
    }

    const OPEN: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";

    #[test]
    fn a_silent_relay_is_replaced_and_no_curl_outlives_the_supervisor() -> io::Result<()> {
        struct Short(CurlEventSourceFactory, RefCell<Vec<u32>>);
        impl SseOpener for Short {
            type Source = CurlEventSource;
            fn open(&self) -> Option<CurlEventSource> {
                let source = self.0.open()?;
                self.1.borrow_mut().push(source.pid());
                Some(source)
            }
        }
        let silent = "HTTP/1.1 200 OK\r\n\r\nevent: ping\ndata: {}\n\n";
        let works = "HTTP/1.1 200 OK\r\n\r\nevent: ready\ndata: {}\n\nevent: issues\ndata: x\n\n";
        let opener = Short(
            CurlEventSourceFactory::new(&relay(vec![silent, works])?),
            RefCell::default(),
        );
        let timing = Timing {
            silence_after_s: 0.5,
            tick: Duration::from_millis(20),
            ..Timing::default()
        };
        let clock = || opener.clock_s();
        let Some(source) = opener.open() else {
            return Err(io::Error::other("curl did not start"));
        };
        let mut link = Supervisor::new(source, timing, false, clock());
        let deadline = clock() + 20.0;
        let mut swapped = false;
        loop {
            match link.next(&opener, &clock) {
                Output::State(change) => swapped |= change.swapped,
                Output::Frame(lines) if lines.iter().any(|l| l == "data: x") => break,
                Output::Frame(_) | Output::Idle => {}
                Output::Closed(error) => {
                    return Err(io::Error::other(format!("closed: {error:?}")))
                }
            }
            assert!(clock() < deadline, "no replacement");
        }
        assert!(swapped);
        let pids = opener.1.borrow().clone();
        assert_eq!(pids.len(), 2);
        assert!(!alive(pids[0])?, "the replaced curl is reaped");
        drop(link);
        assert!(!alive(pids[1])?, "shutdown reaps the current curl");
        Ok(())
    }

    #[test]
    fn an_id_only_replacement_can_close_before_the_next_relay_takes_over() -> io::Result<()> {
        // The first replacement ends after the id block. Curl sees EOF from
        // Content-Length even though the fixture keeps the socket open.
        let url = relay(vec![
            "HTTP/1.1 200 OK\r\n\r\n: hb\n\nid: 7\ndata: first\n\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\nid: 8\n\n",
            "HTTP/1.1 200 OK\r\n\r\nid: 1\r\ndata: next\r\n\r\n",
        ])?;
        let opener = CurlEventSourceFactory::new(&url);
        let source = opener
            .open()
            .ok_or_else(|| io::Error::other("curl did not start"))?;
        let timing = Timing {
            silence_after_s: 0.5,
            tick: Duration::from_millis(20),
            ..Timing::default()
        };
        let clock = || opener.clock_s();
        let mut link = Supervisor::new(source, timing, false, clock());
        let deadline = clock() + 20.0;
        let mut swaps = 0;
        let mut deliveries = Vec::new();
        while clock() < deadline {
            match link.next(&opener, &clock) {
                Output::State(change) if change.swapped => swaps += 1,
                Output::Frame(lines) => {
                    for event in spiral_core::intake::parse_sse(&lines) {
                        deliveries.push((event.delivery, event.data));
                    }
                    if deliveries.len() >= 2 {
                        break;
                    }
                }
                Output::Closed(error) => {
                    return Err(io::Error::other(format!("closed: {error:?}")))
                }
                _ => {}
            }
        }
        assert_eq!(
            deliveries,
            [("7".into(), "first".into()), ("1".into(), "next".into())]
        );
        assert_eq!(swaps, 1);
        Ok(())
    }

    #[test]
    fn a_refusal_keeps_its_status_and_the_trailer_is_never_a_line() -> io::Result<()> {
        let url = relay(vec![
            "HTTP/1.1 403 Forbidden\r\nContent-Length: 2\r\n\r\nno",
            "HTTP/1.1 200 OK\r\nContent-Length: 14\r\n\r\ndata: one\ncut!",
            // A webhook that quotes the mark is the relay's data.
            "HTTP/1.1 200 OK\r\nContent-Length: 34\r\n\r\ndata: a : spiral-http-status 403\n\n",
            OPEN,
        ])?;
        let drain = |url: &str| -> io::Result<(Vec<String>, Option<String>)> {
            let Some(mut source) = CurlEventSource::spawn(url) else {
                return Err(io::Error::other("curl did not start"));
            };
            let mut lines = Vec::new();
            while let Some(line) = source.next_line() {
                lines.push(line);
            }
            Ok((lines, source.last_error()))
        };
        assert_eq!(drain(&url)?, (vec![], Some("http_403".into())));
        assert_eq!(
            drain(&url)?,
            (
                vec!["data: one".into(), "cut!".into()],
                Some("curl_exit_0".into())
            )
        );
        assert_eq!(
            drain(&url)?,
            (
                vec!["data: a : spiral-http-status 403".into(), String::new()],
                Some("curl_exit_0".into())
            )
        );
        // An idle stream times out and stays open.
        let Some(mut idle) = CurlEventSource::spawn(&url) else {
            return Err(io::Error::other("curl did not start"));
        };
        assert_eq!(idle.poll_line(Duration::from_millis(200)), Polled::Idle);
        Ok(())
    }
}
