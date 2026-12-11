//! spiral_exec::prober — the health probe of the post-release watch
//! (ADR-0001 D7, issue #34). Probing is an external effect like any
//! other: it sits behind the [`Prober`] trait, so the executor's tests
//! run the watch with the in-memory [`FakeProber`] and no process is
//! spawned, no URL is called (ADR-0001 D2). The shipped
//! [`CurlProber`] runs `curl` once per probe, bounded, and reads the
//! HTTP status off its `-w` line.
//!
//! The URL the prober is handed never lands in a span (issue #34) —
//! the caller records repo, tag and result only.

use std::process::{Command, Stdio};

/// How long one health probe may take, in seconds (issue #34); a health
/// check that cannot answer inside it is a failed probe.
pub const PROBE_TIMEOUT_SECS: u64 = 5;

/// The lower bound of an OK health status: anything below is a
/// redirect, client or server error — a failed probe.
pub const OK_STATUS_MIN: u16 = 200;
/// The inclusive upper bound of an OK health status.
pub const OK_STATUS_MAX: u16 = 399;

/// One probe's outcome, as the executor records it: the HTTP status
/// seen (`0` when none was), whether it counts as healthy, and the
/// call's latency in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProbeOutcome {
    /// Whether the probe found the target healthy.
    pub ok: bool,
    /// The HTTP status the probe saw (`0` for none).
    pub status: u16,
    /// The probe's latency in milliseconds.
    pub latency_ms: f64,
}

impl ProbeOutcome {
    /// A healthy answer with `status` and a nominal one-millisecond
    /// latency — fakes and tests.
    pub fn healthy(status: u16) -> Self {
        ProbeOutcome {
            ok: (OK_STATUS_MIN..=OK_STATUS_MAX).contains(&status),
            status,
            latency_ms: 1.0,
        }
    }

    /// A failed answer with `status` and a nominal latency — fakes and
    /// tests. Status `0` means no answer at all.
    pub fn failed(status: u16) -> Self {
        ProbeOutcome {
            ok: false,
            status,
            latency_ms: 0.0,
        }
    }
}

/// One health probe against one URL (issue #34): the implementation
/// decides how — `curl` for the shipped [`CurlProber`], a configured
/// answer for the tests' [`FakeProber`]. Infallible by contract: a
/// probe that cannot run is a failed probe, not an error — the span it
/// produces is evidence either way.
pub trait Prober {
    fn probe(&self, url: &str) -> ProbeOutcome;
}

/// The shipped [`Prober`]: one `curl -sS -o /dev/null
/// -w "%{http_code} %{time_total}" --max-time 5` per probe, status
/// and latency parsed off its stdout. A `curl` that cannot start or
/// exits non-zero is a failed probe (status `0` when no code came
/// back), never an error.
#[derive(Debug, Clone, Copy, Default)]
pub struct CurlProber;

impl CurlProber {
    /// The shipped prober.
    pub fn new() -> Self {
        Self
    }
}

impl Prober for CurlProber {
    fn probe(&self, url: &str) -> ProbeOutcome {
        let started = std::time::Instant::now();
        let output = Command::new("curl")
            .arg("-sS")
            .arg("-o")
            .arg("/dev/null")
            .arg("-w")
            .arg("%{http_code} %{time_total}")
            .arg("--max-time")
            .arg(PROBE_TIMEOUT_SECS.to_string())
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output();
        let latency_ms = started.elapsed().as_secs_f64() * 1000.0;
        let (ran, stdout) = match output {
            Ok(output) => (output.status.success(), output.stdout),
            Err(_) => return ProbeOutcome::failed(0),
        };
        // The `-w` line: `<http_code> <time_total>`, whitespace apart.
        // `000` on a connect failure reads back as status 0.
        let first = String::from_utf8_lossy(&stdout);
        let status = first
            .split_whitespace()
            .next()
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(0);
        let ok = ran && (OK_STATUS_MIN..=OK_STATUS_MAX).contains(&status);
        ProbeOutcome {
            ok,
            status,
            latency_ms,
        }
    }
}

/// The in-memory [`Prober`] (ADR-0001 D2): the tests' fake. Answers the
/// queued results first, in order, then falls through to the configured
/// fallback — the healthy-by-default answer no test has to configure.
#[derive(Debug, Clone, PartialEq)]
pub struct FakeProber {
    results: std::collections::VecDeque<ProbeOutcome>,
    fallback: ProbeOutcome,
}

impl FakeProber {
    /// A fake that answers healthy (200, one millisecond) to every
    /// probe.
    pub fn healthy() -> Self {
        FakeProber {
            results: Default::default(),
            fallback: ProbeOutcome::healthy(200),
        }
    }

    /// A fake that answers the queued `results` first, then its
    /// fallback.
    pub fn with_results(mut self, results: Vec<ProbeOutcome>) -> Self {
        self.results = results.into();
        self
    }

    /// A fake that answers like the target went down after some probes.
    pub fn with_failures(self, count: usize) -> Self {
        self.with_results(vec![ProbeOutcome::failed(503); count])
    }
}

impl Prober for FakeProber {
    fn probe(&self, _url: &str) -> ProbeOutcome {
        self.probe_at(0)
    }
}

impl FakeProber {
    /// The nth answer as the queue computes it — the queued results
    /// first, then the fallback. A test-inspection helper; `probe`
    /// itself is stateless across the executor's reads.
    pub fn probe_at(&self, at: usize) -> ProbeOutcome {
        self.results.get(at).copied().unwrap_or(self.fallback)
    }

    /// The fallback answer.
    pub fn fallback(&self) -> ProbeOutcome {
        self.fallback
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The healthy fake answers the same on every probe.
    #[test]
    fn the_healthy_fake_answers_200_to_every_probe() {
        let fake = FakeProber::healthy();
        assert_eq!(
            fake.probe("http://sp:8080/healthz"),
            ProbeOutcome::healthy(200)
        );
        assert_eq!(fake.probe("http://sp:8080/healthz").status, 200);
    }

    /// The queued results answer first, the fallback after queue end.
    #[test]
    fn queued_results_answer_first_and_the_fallback_after() {
        let fake = FakeProber::healthy()
            .with_results(vec![ProbeOutcome::healthy(200), ProbeOutcome::failed(503)]);
        assert!(fake.probe_at(0).ok);
        assert_eq!(fake.probe_at(1).status, 503);
        assert!(!fake.probe_at(1).ok);
        // Past the queue end, the fallback.
        assert_eq!(fake.fallback().status, 200);
    }

    /// `healthy` and `failed` classify by the OK band.
    #[test]
    fn the_ok_band_runs_200_to_399() {
        assert!(ProbeOutcome::healthy(200).ok);
        assert!(ProbeOutcome::healthy(299).ok);
        assert!(ProbeOutcome::healthy(399).ok);
        assert!(!ProbeOutcome::healthy(404).ok);
        assert!(!ProbeOutcome::healthy(503).ok);
        assert!(!ProbeOutcome::failed(0).ok);
    }
}
