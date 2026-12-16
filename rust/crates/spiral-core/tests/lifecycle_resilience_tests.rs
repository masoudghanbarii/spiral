//! Acceptance tests for the lifecycle resilience layer (issue #256):
//!   - the terminal-state gate of the fold — a bare `run_started`
//!     record can never drag a delivered item back to `Building`;
//!   - the run record's model snapshot — the resolved model, immutable
//!     against later config changes;
//!   - the failure attribution — provider quota vs platform billing vs
//!     provider application error, with the original provider error's
//!     bounded detail preserved on non-HTML bodies.

use serde_json::{json, Value};
use spiral_core::error_classification::{
    classify, http_error_span, ErrorSource, PROVIDER_DETAIL_PREFIX,
};
use spiral_core::runner::{run_started_span, MODEL_SOURCE_FACTORY_CHAIN};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, ItemState};

const ITEM: &str = "masoudghanbarii/spiral#256";
const TS: &str = "2026-12-14T12:00:00Z";
const VERSION: &str = "3fa9c1e2b7d0";

/// One span of the test item, with a run number and arbitrary attrs.
fn sp(ts: &str, kind: &str, attrs: serde_json::Value) -> Span {
    let item = ITEM.parse::<ItemRef>().expect("parses");
    Span::new(
        span_id("daemon", &format!("{ts}:{kind}")),
        ts.into(),
        Some(item),
        Some(1),
        Stage::Intake,
        kind,
        "daemon",
        VERSION,
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

fn state_of(view: &spiral_core::state::ItemView) -> Option<ItemState> {
    view.state
}

// ------------------------------------------------- the terminal-state gate

/// A bare `run_started` record after a merge cannot regress the item:
/// the work item stays `Merged` (and stays unreleased).
#[test]
fn a_bare_run_record_cannot_drag_a_merged_item_back_to_building() {
    let view = fold(&[
        sp(TS, "pr_opened", json!({"pr": 300})),
        sp(TS, "pr_merged", json!({})),
        sp("2026-12-14T13:00:00Z", "run_started", json!({})),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Merged));
    assert!(view.unreleased, "the merge bookkeeping stays intact");
}

/// The same hold for the released, live, closed and rolled-back
/// terminal phases: each stays exactly what it was.
#[test]
fn the_other_terminal_phases_hold_their_ground_too() {
    let released = fold(&[
        sp(TS, "pr_merged", json!({})),
        sp(TS, "release_published", json!({"tag": "v1.2.3"})),
        sp("2026-12-14T13:00:00Z", "run_started", json!({})),
    ]);
    assert_eq!(state_of(&released), Some(ItemState::Released));

    let live = fold(&[
        sp(TS, "pr_merged", json!({})),
        sp(TS, "release_published", json!({})),
        sp(TS, "deploy_healthy", json!({})),
        sp("2026-12-14T13:00:00Z", "run_started", json!({})),
    ]);
    assert_eq!(state_of(&live), Some(ItemState::Live));

    let closed = fold(&[
        sp(TS, "issue_closed", json!({})),
        sp("2026-12-14T13:00:00Z", "run_started", json!({})),
    ]);
    assert_eq!(state_of(&closed), Some(ItemState::Closed));

    let rolled_back = fold(&[
        sp(TS, "release_published", json!({})),
        sp(TS, "rolled_back", json!({})),
        sp("2026-12-14T13:00:00Z", "run_started", json!({})),
    ]);
    assert_eq!(state_of(&rolled_back), Some(ItemState::RolledBack));
}

/// The explicit phase signals keep working: an issue reopened past a
/// close moves the item back to the queue side, and a run record after
/// it sets the build phase — the gate never blocks a reopened round.
#[test]
fn an_explicit_reopen_signal_lets_the_build_phase_start_again() {
    let view = fold(&[
        sp(TS, "issue_closed", json!({})),
        sp("2026-12-14T12:30:00Z", "issue_reopened", json!({})),
        sp("2026-12-14T13:00:00Z", "run_started", json!({})),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Building));
}

/// The gate does not over-block: a failed item still restarts building
/// on its re-run record (the retry round's fold), and a queued item
/// still becomes `Building`.
#[test]
fn non_terminal_phases_unchanged_by_the_gate() {
    let from_failed = fold(&[
        sp(TS, "run_started", json!({})),
        sp(TS, "run_finished", json!({"status": "failure"})),
        sp("2026-12-14T13:00:00Z", "run_started", json!({})),
    ]);
    assert_eq!(state_of(&from_failed), Some(ItemState::Building));

    let from_queued = fold(&[
        sp(TS, "queued", json!({})),
        sp("2026-12-14T13:00:00Z", "run_started", json!({})),
    ]);
    assert_eq!(state_of(&from_queued), Some(ItemState::Building));
}

/// An intermediate action-failure record after the item has been
/// delivered flips nothing (the #151 gate already holds it to
/// `Building`, and the terminal gate holds it everywhere else).
#[test]
fn an_intermediate_action_record_cannot_move_a_delivered_item() {
    let view = fold(&[
        sp(TS, "pr_merged", json!({})),
        sp(
            "2026-12-14T13:00:00Z",
            "action_failed",
            json!({"status": "failed", "action": "tool_call"}),
        ),
    ]);
    assert_eq!(state_of(&view), Some(ItemState::Merged));
    assert_eq!(view.action_failures, 1, "the diagnostic still counts");
}

// ------------------------------------------------- the model snapshot

/// The run record snapshots the resolved model at start: the chain's
/// first entry, with `model_source` naming where it came from — and the
/// chain itself still rides beside it.
#[test]
fn the_run_record_snapshots_the_resolved_model() {
    let item = ITEM.parse::<ItemRef>().expect("parses");
    let chain = vec!["alpha".to_string(), "beta".to_string()];
    let span = run_started_span(
        &item, 1, "issues", "opened", &chain, "run.log", TS, VERSION, None, None, None, None, None,
    );
    assert_eq!(
        span.attrs.get("model").and_then(Value::as_str),
        Some("alpha")
    );
    assert_eq!(
        span.attrs.get("model_source").and_then(Value::as_str),
        Some(MODEL_SOURCE_FACTORY_CHAIN)
    );
    assert_eq!(
        span.attrs
            .get("models")
            .map(|models| models.as_array().expect("array").len()),
        Some(2)
    );
}

/// The snapshot survives a mid-flight change of the workspace model
/// default: the record was written once, at run start. The same
/// construction under the changed configuration would resolve
/// differently — the stored record must not: folding never rewrites it,
/// and a run's history reads the model it actually started with.
#[test]
fn the_snapshot_survives_a_later_model_default_change() {
    let item = ITEM.parse::<ItemRef>().expect("parses");
    let original = vec!["alpha".to_string()];
    let span = run_started_span(
        &item, 1, "issues", "opened", &original, "run.log", TS, VERSION, None, None, None, None,
        None,
    );
    let snapshot_at_start = span
        .attrs
        .get("model")
        .and_then(Value::as_str)
        .expect("snapshotted")
        .to_string();

    // The workspace default changes out from under the run: a fresh
    // record under the new chain would resolve to the substituted
    // entry — the config genuinely moved.
    let changed = vec!["gamma".to_string()];
    let substitute = run_started_span(
        &item, 2, "issues", "opened", &changed, "run2.log", TS, VERSION, None, None, None, None,
        None,
    );
    assert_eq!(
        substitute.attrs.get("model").and_then(Value::as_str),
        Some("gamma"),
        "the substitution is real, not imaginary"
    );

    // The historical record is immutable: folding the item's trail —
    // after the change — never rewrites the snapshot it began with.
    let view = fold(&[span, sp("2026-12-14T12:30:00Z", "run_started", json!({}))]);
    assert_eq!(view.runs, vec![1], "the fold reads the same records");
    assert_eq!(state_of(&view), Some(ItemState::Building));
    let record_after_change = run_started_span(
        &item, 1, "issues", "opened", &original, "run.log", TS, VERSION, None, None, None, None,
        None,
    );
    assert_eq!(
        record_after_change
            .attrs
            .get("model")
            .and_then(Value::as_str),
        Some(snapshot_at_start.as_str()),
        "the run's snapshot retains the original model"
    );
}

/// An empty chain resolves to the default-model entry (`""`): the
/// snapshot is never absent, only possibly the default.
#[test]
fn an_empty_chain_snapshots_the_default_model_entry() {
    let item = ITEM.parse::<ItemRef>().expect("parses");
    let span = run_started_span(
        &item,
        1,
        "issues",
        "opened",
        &[],
        "run.log",
        TS,
        VERSION,
        None,
        None,
        None,
        None,
        None,
    );
    assert_eq!(span.attrs.get("model").and_then(Value::as_str), Some(""));
}

// ------------------------------------------------- failure attribution

/// A provider 429 (quota/credit refusal) attributes `provider_quota`
/// and preserves the original body's opening in `provider_detail` —
/// never an empty summarisation in its place (issue #256).
#[test]
fn a_provider_429_is_provider_quota_with_the_original_detail() {
    let body = br#"{"error":{"code":"insufficient_quota","message":"You exceeded your current quota, please check your plan and billing details"}}"#;
    let c = classify(429, Some("application/json"), body, Some("provider-api"));
    assert_eq!(c.source, ErrorSource::ProviderQuota);
    let detail = c.provider_detail.as_deref().expect("the body is kept");
    assert!(
        detail.contains("insufficient_quota"),
        "the original error text survives: {detail:?}"
    );
    let attrs = c.to_attrs();
    assert_eq!(
        attrs.get("error_source").and_then(Value::as_str),
        Some("provider_quota")
    );
    assert_eq!(
        attrs.get("provider_detail").and_then(Value::as_str),
        Some(detail)
    );
    // The message stays a summary: the body's words never re-enter it.
    assert!(!c.message.contains("insufficient_quota"));
}

/// A payment-required answer that names billing but not quota is the
/// platform's own billing plane (`platform_billing`) — the refusal the
/// platform, not the provider, handed out.
#[test]
fn a_billing_402_is_platform_billing() {
    let c = classify(
        402,
        Some("application/json"),
        br#"{"error":"subscription suspended - update your billing details"}"#,
        None,
    );
    assert_eq!(c.source, ErrorSource::PlatformBilling);
    // A payment-required answer with quota markers is the provider's
    // quota, whatever the status says.
    let quota = classify(
        402,
        Some("application/json"),
        br#"{"error":"insufficient_quota"}"#,
        None,
    );
    assert_eq!(quota.source, ErrorSource::ProviderQuota);
}

/// A quota-named refusal on any other status is a provider quota; a
/// plain permission refusal is the provider application error (`402`
/// without any quota marker is a provider quota too — the provider's
/// credit plane).
#[test]
fn the_plain_statuses_attribute_to_the_provider() {
    let quota = classify(
        403,
        Some("application/json"),
        br#"{"error":"credit balance is too low"}"#,
        None,
    );
    assert_eq!(quota.source, ErrorSource::ProviderQuota);

    let plain = classify(
        403,
        Some("application/json"),
        br#"{"error":"forbidden"}"#,
        None,
    );
    assert_eq!(plain.source, ErrorSource::ProviderError);
    assert_eq!(
        plain.to_attrs().get("error_source").and_then(Value::as_str),
        Some("provider_error")
    );

    let payment = classify(402, Some("application/json"), b"no detail given", None);
    assert_eq!(payment.source, ErrorSource::ProviderQuota);
}

/// An HTML error page is an infrastructure answer, not the provider's:
/// its body is never preserved, and the attribution stays the
/// provider's application error (no quota was named by an application
/// answer).
#[test]
fn an_html_error_page_carries_no_provider_detail() {
    let page = "<html><body><h1>502</h1>nginx</body></html>";
    let c = classify(502, Some("text/html"), page.as_bytes(), None);
    assert_eq!(c.source, ErrorSource::ProviderError);
    assert!(c.provider_detail.is_none());
    let attrs = c.to_attrs();
    assert!(attrs.get("provider_detail").is_none());
    assert_eq!(
        attrs.get("error_source").and_then(Value::as_str),
        Some("provider_error")
    );
}

/// The detail is bounded: never more than the prefix budget, and never
/// a control character inside it.
#[test]
fn the_provider_detail_is_bounded_and_control_free() {
    let long = format!("error prefix {}", "x".repeat(4 * PROVIDER_DETAIL_PREFIX));
    let c = classify(500, Some("application/json"), long.as_bytes(), None);
    let detail = c.provider_detail.expect("a json body is kept");
    assert!(detail.len() <= PROVIDER_DETAIL_PREFIX);

    let noisy = classify(
        500,
        Some("application/json"),
        b"boom\r\nwith\tcontrol\xff",
        None,
    );
    let detail = noisy.provider_detail.expect("a body is kept");
    assert!(
        !detail.contains('\r'),
        "control characters are dropped: {detail:?}"
    );
    assert!(detail.contains("boom"), "{detail:?}");
    assert!(
        detail.contains('\u{FFFD}'),
        "the invalid byte degrades in place"
    );
}

/// The `http_error` span carries the attribution: the structured
/// `error_source` rides with the class, and the provider detail with
/// it — top-level fields of the failure record (issue #256).
#[test]
fn the_http_error_span_carries_the_attribution() {
    let c = classify(
        429,
        Some("application/json"),
        br#"{"error":"rate limit exceeded"}"#,
        Some("provider-api"),
    );
    let span = http_error_span(&c, TS, VERSION);
    assert_eq!(span.kind, "http_error");
    assert_eq!(
        span.attrs.get("error_source").and_then(Value::as_str),
        Some("provider_quota")
    );
    assert!(span.attrs.get("provider_detail").is_some());
}
