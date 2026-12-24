//! spiral_core::backend — the agent-backend integration layer's pure half
//! (issue #284). A backend is the layer that carries one work item's
//! session with the agent across runs: it starts, resumes and cancels the
//! session, and it accumulates the item's token usage while the wrapped
//! single-agent path (the [`crate::runner`] trail's `run_build` attempt)
//! does the actual model invocation.
//!
//! This module is the schema and arithmetic the exec-side layer applies:
//!
//!   - the backend **names** a factory selects among (`single`, the
//!     wrapped one-shot path, and `resumable`, the session ledger),
//!   - the span constructors of the session lifecycle and of the usage
//!     deltas (`session_started`, `session_resumed`, `session_ended`,
//!     `session_usage`, and the budget refusal's `parked` note),
//!   - [`usage_delta`], the arithmetic that keeps a resumed session's
//!     cumulative report from double-counting: a report only ever adds
//!     what it has over the session's last seen total, so replaying or
//!     re-reporting the same figure adds zero.
//!
//! All pure: takes data and returns data — no I/O, no clock (ADR-0001
//! D2); time always rides in as a parameter. The spans are written by
//! spiral-exec (the layer owns the trace store); their ids are drawn
//! here ([`span_id`]) so the store's append-once dedup makes every
//! lifecycle write idempotent.

use crate::runner::{item_key, RUNNER_SOURCE};
use crate::span::{span_id, ItemRef, Span, Stage};
use serde_json::{json, Map, Value};

/// The wrapped single-agent path (the pre-#284 shape): every dispatch is
/// its own one-shot invocation, no session persists.
pub const BACKEND_SINGLE: &str = "single";

/// The resumable-session backend: the item's session identity and usage
/// live in spans, so a crashed process resumes instead of orphaning.
pub const BACKEND_RESUMABLE: &str = "resumable";

/// The backend name a factory's `[backend].name` may name; `None` is
/// the validate-time refusal of a misspelled selection.
pub fn parse_backend_name(name: &str) -> Option<&'static str> {
    match name {
        BACKEND_SINGLE => Some(BACKEND_SINGLE),
        BACKEND_RESUMABLE => Some(BACKEND_RESUMABLE),
        _ => None,
    }
}

/// The delta a cumulative usage report adds (issue #284): the report is
/// **not** trusted as an absolute add — a resumed session re-answers
/// with the total so far, so the add is only what the total grew over
/// the session's last seen figure. `None` (the session's first report)
/// adds the whole total; a total that shrank (a session reset or
/// rollback) adds nothing, never a negative.
pub fn usage_delta(cumulative: u64, last_seen: Option<u64>) -> u64 {
    match last_seen {
        None => cumulative,
        Some(last) => cumulative.saturating_sub(last),
    }
}

/// The `owner/repo#issue` an item displays as — the span-id key form,
/// the runner's own (the item file's two writer families agree).
pub fn backend_item_key(item: &ItemRef) -> String {
    item_key(item)
}

/// The stage of the backend's session spans — the build side, where the
/// runs they wrap live.
fn backend_span(
    key: String,
    ts: &str,
    item: Option<ItemRef>,
    run: Option<u64>,
    kind: &str,
    attrs: Map<String, Value>,
    factory_version: &str,
) -> Span {
    let mut span = Span::new(
        span_id(RUNNER_SOURCE, &key),
        ts.to_string(),
        item,
        run,
        Stage::Build,
        kind,
        RUNNER_SOURCE,
        factory_version,
        attrs,
    );
    // Like the runner's routed spans: an item file's span carries the
    // item as its origin ticket (the two writer families agree).
    if let Some(item) = span.item.clone() {
        span.origin_ticket = Some(item.to_string());
    }
    span
}

/// `session_started` (issue #284): one backend session opened for the
/// item — the session id and the backend that owns it in `attrs`, the
/// item routed to its file. One write, one file append: the identity and
/// its item land together, so a crash afterwards still finds the session
/// (the orphan-trap's atomic root).
pub fn session_started_span(
    item: &ItemRef,
    run: u64,
    session: &str,
    backend: &str,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("session".into(), json!(session));
    attrs.insert("backend".into(), json!(backend));
    backend_span(
        format!("session_started:{}:{session}", item_key(item)),
        ts,
        Some(item.clone()),
        Some(run),
        "session_started",
        attrs,
        factory_version,
    )
}

/// `session_resumed` (issue #284): the item's still-open session was
/// picked up again by a run that arrived after the last one lost its
/// memory — the crash-recovery step, one span per resume so the trail
/// shows exactly where the session outlived a process.
pub fn session_resumed_span(
    item: &ItemRef,
    run: u64,
    session: &str,
    backend: &str,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("session".into(), json!(session));
    attrs.insert("backend".into(), json!(backend));
    backend_span(
        format!(
            "session_resumed:{item}:{run}:{session}",
            item = item_key(item)
        ),
        ts,
        Some(item.clone()),
        Some(run),
        "session_resumed",
        attrs,
        factory_version,
    )
}

/// `session_ended` (issue #284): the session closed — cancel, or the
/// run that owned it finishing with everything the agent did landed.
/// The id carries the session only, so a session ends once ever; ending
/// twice deduplicates to the same span (the store's append-once rule).
pub fn session_ended_span(
    item: &ItemRef,
    session: &str,
    reason: &str,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("session".into(), json!(session));
    attrs.insert("reason".into(), json!(reason));
    backend_span(
        format!("session_ended:{}:{session}", item_key(item)),
        ts,
        Some(item.clone()),
        None,
        "session_ended",
        attrs,
        factory_version,
    )
}

/// `session_usage` (issue #284): one usage report applied — the **delta**
/// the report added over the session's last seen total, plus the total it
/// was read from. The id rides on `(session, cumulative)`, so the same
/// report replayed (the double-count trap) is the store's duplicate: the
/// figure lands in the item's memory once, whatever the reporter does.
pub fn session_usage_span(
    item: &ItemRef,
    session: &str,
    delta: u64,
    cumulative: u64,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("session".into(), json!(session));
    attrs.insert("delta".into(), json!(delta));
    attrs.insert("cumulative".into(), json!(cumulative));
    backend_span(
        format!("session_usage:{session}:{cumulative}"),
        ts,
        Some(item.clone()),
        None,
        "session_usage",
        attrs,
        factory_version,
    )
}

/// The budget refusal's `parked` note (issue #284): the dispatch-level
/// budget said no and the run went nowhere — the item parks (the fold's
/// [`crate::state::ItemState::Parked`]), it never waits on the budget to
/// free (park, not deadlock). Its id is the budget's own, apart from the
/// executor's park ids: two parks on one item are two honest notes.
pub fn budget_parked_span(
    item: &ItemRef,
    run: u64,
    note: &str,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("note".into(), json!(note));
    attrs.insert("run".into(), json!(run));
    backend_span(
        format!("budget_parked:{}:{run}", item_key(item)),
        ts,
        Some(item.clone()),
        Some(run),
        "parked",
        attrs,
        factory_version,
    )
}

/// The `[backend]`/`[tracker]` tables' tests: the span ids are stable
/// across replays (the dedup contract), the usage deltas never
/// double-count, and the names are the exact two a factory may select.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::ItemRef;
    use std::str::FromStr;

    fn item() -> ItemRef {
        ItemRef::from_str("masoudghanbarii/spiral#284").expect("parses")
    }

    #[test]
    fn session_spans_carry_the_backend_and_the_item() {
        let span = session_started_span(&item(), 7, "bses-1", "resumable", "ts", "f");
        assert_eq!(span.kind, "session_started");
        assert_eq!(span.attrs.get("session"), Some(&json!("bses-1")));
        assert_eq!(span.attrs.get("backend"), Some(&json!("resumable")));
        assert_eq!(span.item, Some(item()));
    }

    #[test]
    fn usage_span_ids_ride_on_session_and_cumulative() {
        let first = session_usage_span(&item(), "s", 300, 300, "ts", "f");
        let replay = session_usage_span(&item(), "s", 0, 300, "ts", "f");
        assert_eq!(first.id, replay.id);
        let next = session_usage_span(&item(), "s", 200, 500, "ts", "f");
        assert_ne!(first.id, next.id);
    }

    #[test]
    fn usage_delta_is_what_the_total_grew() {
        assert_eq!(usage_delta(300, None), 300);
        assert_eq!(usage_delta(300, Some(100)), 200);
        assert_eq!(usage_delta(300, Some(300)), 0);
        assert_eq!(usage_delta(50, Some(300)), 0);
    }

    #[test]
    fn backend_names_are_the_two_the_layer_ships() {
        assert_eq!(parse_backend_name(BACKEND_SINGLE).map(str::len), Some(6));
        assert_eq!(parse_backend_name("resumable"), Some(BACKEND_RESUMABLE));
        assert_eq!(parse_backend_name("Resumable"), None);
    }
}
