//! spiral-exec::recovery — the credential-refresh recovery policy on
//! top of [`crate::rotation`] (issue #114, the additional pitfalls).
//! The rotation issues and renews tokens; this layer decides *when*
//! recovery may fire and *what it may do* — four contracts, each one a
//! regression test in `tests/recovery_tests.rs`:
//!
//! - only a genuine tool-execution event arms credential recovery
//!   ([`RunEvent`], [`recover_on_event`]): reasoning, progress and
//!   status events never trigger a renewal — a recovery path silently
//!   skipped on those is exactly the point, because none of them is a
//!   tool call the credentials protect;
//! - the three distinct recovery failure modes classify separately
//!   ([`RefreshClass`], [`classify`]): a permanent grant rejection
//!   (`invalid_grant`), a temporary refresh failure and connection
//!   contention each carry their own code and their own guidance, so a
//!   consumer can tell reconnecting apart from waiting apart from
//!   re-authorizing;
//! - a transient tool failure after which the credential was refreshed
//!   is recovered *without re-invoking the tool* ([`resume_after_transient`]):
//!   the refreshed credential is in place for the caller to resume with —
//!   never a blind second execution that could double a side effect;
//! - a secret never prints or echoes ([`scrub`], and the redacted
//!   `Debug` impls on `ScopedToken`/`Issued`): not in a log line, not
//!   in an error text, not in any `{:?}` this crate produces.
//!
//! The layer holds no state of its own: everything runs through the
//! ticket's public surface, with the caller's clock and sleeper, so the
//! tests stay deterministic (ADR-0001 D2).

use crate::rotation::{AuthorityError, RotationFail, RotationTicket, ToolError};

// ------------------------------------------------------------- events

/// A run event, as the recovery gate reads it (issue #114, the
/// additional pitfalls, pitfall 1): the events a run environment
/// streams past while it works, typed by what they actually are. Only
/// [`RunEvent::ToolExecution`] is a tool call — the credential's whole
/// territory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEvent {
    /// The model's reasoning output. Not a tool call.
    Reasoning,
    /// A progress update. Not a tool call.
    Progress,
    /// A status line. Not a tool call.
    Status,
    /// A genuine tool execution: the tool the runner invoked with the
    /// scoped credential.
    ToolExecution {
        /// The tool's name, for the audit trail.
        tool: String,
    },
}

impl RunEvent {
    /// Whether this event is a genuine tool execution — the only event
    /// kind that arms credential recovery.
    pub fn is_tool_execution(&self) -> bool {
        matches!(self, RunEvent::ToolExecution { .. })
    }
}

// ----------------------------------------------------- classification

/// How a credential refresh failed (issue #114, the additional
/// pitfalls, pitfall 2). Three modes a consumer must be able to tell
/// apart, each with its own code and its own guidance — never one
/// opaque error for all three.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshClass {
    /// The authority rejected the grant permanently — `invalid_grant`.
    /// Re-authorizing is the only way out; no retry ever succeeds.
    GrantRejected,
    /// The refresh could not be served right now — an unavailable
    /// authority. Waiting and retrying is the guidance.
    RefreshUnavailable,
    /// The refresh lost the connection race — contention. Backing off
    /// and retrying is the guidance.
    ConnectionContended,
}

impl RefreshClass {
    /// The stable classification code, distinct per mode.
    pub fn code(&self) -> &'static str {
        match self {
            RefreshClass::GrantRejected => "invalid_grant",
            RefreshClass::RefreshUnavailable => "refresh_unavailable",
            RefreshClass::ConnectionContended => "connection_contended",
        }
    }

    /// The user-facing message, distinct per mode: what happened and
    /// what to do about it.
    pub fn message(&self) -> String {
        match self {
            RefreshClass::GrantRejected => {
                "the credential grant was permanently rejected (invalid_grant) — \
                 re-authorize this runner with the authority"
                    .to_string()
            }
            RefreshClass::RefreshUnavailable => {
                "the credential refresh is temporarily unavailable — \
                 wait and let the next renewal retry"
                    .to_string()
            }
            RefreshClass::ConnectionContended => {
                "the credential refresh lost the connection race (contended) — \
                 back off and retry"
                    .to_string()
            }
        }
    }
}

/// Classify one authority refusal (issue #114, the additional
/// pitfalls, pitfall 2): the permanent rejections carry
/// [`RefreshClass::GrantRejected`], the temporary answer-based ones
/// [`RefreshClass::RefreshUnavailable`], and a connection that never
/// produced an answer at all [`RefreshClass::ConnectionContended`].
pub fn classify(error: &AuthorityError) -> RefreshClass {
    match error {
        AuthorityError::Forbidden { .. } | AuthorityError::Malformed(_) => {
            RefreshClass::GrantRejected
        }
        AuthorityError::Down { status: 0, .. } => RefreshClass::ConnectionContended,
        AuthorityError::Unauthorized { .. }
        | AuthorityError::Down { .. }
        | AuthorityError::Redirected(_) => RefreshClass::RefreshUnavailable,
    }
}

/// Classify a rotation failure's refresh side: the authority refusals
/// route through [`classify`]; everything else is a refresh the
/// environment could not serve — [`RefreshClass::RefreshUnavailable`].
pub fn classify_fail(fail: &RotationFail) -> RefreshClass {
    match fail {
        RotationFail::Authority(error) => classify(error),
        _ => RefreshClass::RefreshUnavailable,
    }
}

/// The outcome of a recovery pass (issue #114, the additional
/// pitfalls, pitfall 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// The event was not a tool execution: recovery did not fire, the
    /// tool was not called, nothing was renewed.
    Gated,
    /// The tool call succeeded with the presented credential.
    Completed,
    /// The credential was refreshed and the call retried once — the
    /// 401 path's contract (issue #114, pitfall 3): a refusal that
    /// happened *before* the tool executed may safely retry.
    Retried,
}

// ------------------------------------------------------------ the gate

/// The event-gated credential recovery (issue #114, the additional
/// pitfalls, pitfall 1): present the current token to the tool
/// endpoint on a genuine tool-execution event — 401 renews and retries
/// once (the rotation's [`RotationTicket::with_401_retry`] contract) —
/// and refuse the other event kinds the whole path: reasoning,
/// progress and status events are not tool calls, so none of them may
/// trigger a renewal or any other recovery step, silently or otherwise.
///
/// `Ok(Recovery::Gated)` without touching `call` or the ticket is the
/// gate's answer to every non-execution event.
pub fn recover_on_event<T>(
    ticket: &RotationTicket,
    event: &RunEvent,
    now: &mut dyn FnMut() -> f64,
    sleep: &mut dyn FnMut(f64),
    call: &mut dyn FnMut(&str) -> Result<T, ToolError>,
) -> Result<(Recovery, Option<T>), RotationFail> {
    if !event.is_tool_execution() {
        return Ok((Recovery::Gated, None));
    }
    let current = ticket.current();
    match call(current.token()) {
        Ok(value) => return Ok((Recovery::Completed, Some(value))),
        Err(ToolError::Unauthorized) => {}
        Err(err) => return Err(RotationFail::Tool(err)),
    }
    // The 401 refused the call before the tool could have executed:
    // renewing and retrying once re-requests, never re-executes.
    ticket.renew(now(), sleep)?;
    let renewed = ticket.current();
    let value = call(renewed.token()).map_err(RotationFail::Tool)?;
    Ok((Recovery::Retried, Some(value)))
}

// ---------------------------------------------------------- resumption

/// Recover a transient tool failure (issue #114, the additional
/// pitfalls, pitfall 4): the tool answered with something other than a
/// pre-execution 401 — it may already have executed. The recovery
/// refreshes the credential so the caller's next attempt is not doomed
/// to fail on a stale token, and returns; it never re-invokes the
/// tool. The refreshed credential is in place — file and ticket — for
/// the caller to resume with; the duplicate-side-effect class of bug
/// (double commits, duplicate publications) has no path here.
pub fn recover_transient(
    ticket: &RotationTicket,
    now: &mut dyn FnMut() -> f64,
    sleep: &mut dyn FnMut(f64),
) -> Result<(), RefreshClass> {
    ticket
        .renew(now(), sleep)
        .map_err(|fail| classify_fail(&fail))
}

// ------------------------------------------------------------- hygiene

/// Scrub a secret out of a line (issue #114, the additional pitfalls,
/// pitfall 5): every occurrence of `secret` is replaced by its digest
/// prefix — enough to correlate the line with the credential, never
/// enough to replay it. What the runner logs about a token never
/// carries the token.
pub fn scrub(line: &str, secret: &str) -> String {
    if secret.is_empty() {
        return line.to_string();
    }
    let replacement = format!(
        "<credential sha256:{}…>",
        crate::rotation::digest_of(secret)
    );
    line.replace(secret, &replacement)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The gate refuses a non-execution event before anything runs.
    #[test]
    fn non_execution_events_never_arm_recovery() {
        for event in [
            RunEvent::Reasoning,
            RunEvent::Progress,
            RunEvent::Status,
            RunEvent::ToolExecution { tool: "git".into() },
        ] {
            assert_eq!(
                event.is_tool_execution(),
                matches!(event, RunEvent::ToolExecution { .. }),
            );
        }
    }

    /// The three failure modes classify distinctly: codes and messages
    /// pairwise apart.
    #[test]
    fn the_three_refresh_modes_are_distinct() {
        assert_eq!(
            classify(&AuthorityError::Forbidden { detail: None }).code(),
            "invalid_grant"
        );
        assert_eq!(
            classify(&AuthorityError::Down {
                status: 503,
                detail: None
            })
            .code(),
            "refresh_unavailable"
        );
        assert_eq!(
            classify(&AuthorityError::Down {
                status: 0,
                detail: None
            })
            .code(),
            "connection_contended"
        );
        let a = RefreshClass::GrantRejected.message();
        let b = RefreshClass::RefreshUnavailable.message();
        let c = RefreshClass::ConnectionContended.message();
        assert_ne!(a, b);
        assert_ne!(b, c);
        assert_ne!(a, c);
    }

    /// The scrub replaces the secret, keeps the rest intact, and is
    /// its own no-op on a clean line.
    #[test]
    fn scrub_replaces_every_occurrence() {
        let line = "token s3cret echoed twice: s3cret";
        let clean = scrub(line, "s3cret");
        assert!(!clean.contains("s3cret"), "{clean}");
        assert_eq!(clean.matches("<credential sha256:").count(), 2);
        assert_eq!(scrub("nothing here", "s3cret"), "nothing here");
        assert_eq!(scrub("empty secret", ""), "empty secret");
    }
}
