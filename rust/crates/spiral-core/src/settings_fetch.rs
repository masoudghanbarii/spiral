//! spiral_core::settings_fetch — the settings-fetch resilience layer
//! (issue #336, ADR-0001 D2). When a settings read fails, the caller
//! falls back to the last-known-good values — but the UI must never
//! mistake that fallback for the truth. The three pitfalls this module
//! exists to prevent:
//!
//!   1. **Unmarked fallback** (pitfall 1): a read that failed and
//!      answered the defaults (or a stale copy) is indistinguishable
//!      from a fresh one, so the UI acts on data it never got. Every
//!      [`SettingsResponse`] therefore carries a [`Freshness`], and the
//!      fallback variant always names when the last success was.
//!   2. **Fallback cached as fresh** (pitfall 2): a fallback answer
//!      written to cache and read back as truth turns one transient
//!      failure into a permanent lie. A fallback is never cacheable —
//!      [`cache_ttl_seconds`] is `0` for [`Freshness::Fallback`] —
//!      and [`SettingsResponse::is_cacheable`] is the single gate
//!      callers check before persisting anything.
//!   3. **Unbounded or absent retry** (pitfall 3): either no retry at
//!      all (one blip strands the app on stale data forever) or a
//!      hammering retry with no ceiling (every failure costs a full
//!      request storm). [`RETRY_BACKOFF`] is the pure schedule:
//!      start at [`RETRY_FIRST_SECONDS`], double, cap at
//!      [`RETRY_CAP_SECONDS`] — and [`next_attempt_delay`] is the pure
//!      fold over it, time passed in (ADR-0001 D2).
//!
//! On top of provenance and cadence: while the data is a fallback, the
//! UI must not ask the operator to decide on it —
//! [`may_prompt`] returns `false` for [`Freshness::Fallback`], the
//! gate the onboarding flow and any future consent prompt fold
//! through.
//!
//! Pure: takes data and returns data — no I/O, no clock, no process
//! spawning (ADR-0001 D2). Every timestamp is a parameter.

use serde::{Deserialize, Serialize};

// ------------------------------------------------------------- provenance

/// How a [`SettingsResponse`] came to be (issue #336 pitfall 1): the
/// caller always knows which of the two it holds, and every consumer —
/// cache, UI, prompt gate — can check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Freshness {
    /// The read succeeded: these are the values the world holds right
    /// now. The only kind a caller may cache (issue #336 pitfall 2).
    #[default]
    Fresh,
    /// The read failed and the values came from the last-known-good
    /// copy (or the defaults). Never cached; [`may_prompt`] is `false`
    /// for this. `at` names when the last success was, so the UI can
    /// say how old its data is.
    Fallback,
}

/// One settings read's answer, with its provenance attached (issue
/// #336). The reader thread (or the daemon's settings fetch) folds
/// whatever it read into this; the fold and the UI only ever see it,
/// never a bare `Settings` — the pitfall-1 lie cannot be told.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsResponse<T> {
    /// How this answer came to be: a fresh read or a fallback.
    pub freshness: Freshness,
    /// When the last **successful** read was, in unix seconds — the
    /// provenance of a [`Freshness::Fallback`]. `None` while nothing
    /// has ever succeeded (a first launch whose read failed has no
    /// last-known-good to name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success: Option<f64>,
    /// The values themselves — fresh, or the fallback's.
    pub value: T,
}

impl<T> SettingsResponse<T> {
    /// The answer of a read that succeeded at `now`: fresh, and the
    /// last-success marker moves to this read.
    pub fn fresh(now: f64, value: T) -> Self {
        Self {
            freshness: Freshness::Fresh,
            last_success: Some(now),
            value,
        }
    }

    /// The answer of a read that failed at `now`, falling back to
    /// `value` with `last_success` naming the previous success. The
    /// marker never moves forward on a failure — it only ever names
    /// when the world was last truly read.
    pub fn fallback(last_success: Option<f64>, value: T) -> Self {
        Self {
            freshness: Freshness::Fallback,
            last_success,
            value,
        }
    }

    /// Whether this answer may be written to the settings cache: only
    /// a [`Freshness::Fresh`] one (issue #336 pitfall 2 — a fallback
    /// cached as fresh turns one transient failure into a permanent
    /// lie). The zero-TTL rule is the same fact spelled as a duration:
    /// [`cache_ttl_seconds`] is `0` for a fallback.
    pub fn is_cacheable(&self) -> bool {
        self.freshness == Freshness::Fresh
    }
}

impl Freshness {
    /// The seconds this freshness may live in a cache (issue #336
    /// pitfall 2): a fresh read may be cached for
    /// [`FRESH_CACHE_TTL_SECONDS`]; a fallback is never cached — its
    /// TTL is `0`, the shortest possible life.
    pub fn cache_ttl_seconds(&self) -> u64 {
        match self {
            Freshness::Fresh => FRESH_CACHE_TTL_SECONDS,
            Freshness::Fallback => 0,
        }
    }
}

/// How long a [`Freshness::Fresh`] answer may live in the settings
/// cache before it must be re-read: five minutes. A fallback's TTL is
/// `0` by the same rule's other half (issue #336 pitfall 2).
pub const FRESH_CACHE_TTL_SECONDS: u64 = 300;

// ----------------------------------------------------------------- prompt

/// Whether the UI may ask the operator to decide on this answer
/// (issue #336): a fresh read, yes; a fallback, no — a decision taken
/// on data the world never confirmed is the pitfall-1 failure one
/// layer up. The onboarding flow's confirm and any future consent
/// prompt fold through this gate before showing.
pub fn may_prompt(freshness: Freshness) -> bool {
    freshness == Freshness::Fresh
}

// ------------------------------------------------------------------ retry

/// The first retry delay, in seconds (issue #336 pitfall 3): the retry
/// starts at one second, not immediately and not after a long wait.
pub const RETRY_FIRST_SECONDS: u64 = 1;

/// The ceiling every retry delay is capped at (issue #336 pitfall 3):
/// the backoff doubles but never exceeds ten seconds, so a long
/// outage retries gently forever instead of hammering or stranding.
pub const RETRY_CAP_SECONDS: u64 = 10;

/// The pure backoff schedule (issue #336 pitfall 3): `RETRY_FIRST_SECONDS`,
/// doubled, capped at [`RETRY_CAP_SECONDS`], for attempts `0..`. `attempt`
/// counts from `0` — the delay before the *first* retry.
pub fn retry_backoff(attempt: u32) -> u64 {
    let delay = RETRY_FIRST_SECONDS.saturating_mul(1u64 << attempt.min(32));
    delay.min(RETRY_CAP_SECONDS)
}

/// The seconds to wait before attempt `attempt` (the retry fold's
/// arithmetic, spelled as its own function so the fold reads as a
/// lookup): `attempt` counts from `0`, the delay before the first
/// retry is [`retry_backoff(0)`].
pub fn next_attempt_delay(attempt: u32) -> u64 {
    retry_backoff(attempt)
}
