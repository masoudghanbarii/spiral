//! Acceptance tests for the Rust intake (ADR-0001 D1, issue #40), in the
//! order the issue demands them. Pure: no test spawns a process or uses
//! the network (ADR-0001 D2 / issue rule). The ground truth is
//! `docs/adr/0001/assets/daemon-snapshot/intake-rules.md`.

use spiral_core::factory::Factory;
use spiral_core::intake::{
    admit, event_seen_span, notify_only_span, parse_sse, queue_full_drop_span, queued_span,
    skipped_span, stream_error_span, stream_open_span, stream_recovered_span, verify_signature,
    Admit, EventView, IntakeState, SkipReason, DAEMON_MARKER,
};

const SECRET: &str = "whsec_test_vector";
/// Known vector (HMAC-SHA256 of the body with the secret), precomputed.
const SIGNATURE: &str = "sha256=0058f3992e75dbe391b5bf565c9378697bf14c52c039ef53ee2763d22308429a";
const BODY: &str = r#"{"action":"opened","sender":"masoudghanbarii"}"#;

/// A factory with `trusted_authors = ["testuser"]` and one target, sized
/// for the gate tests (cooldown 420, cap 2, queue 2).
fn factory() -> Factory {
    Factory::parse(
        r#"
schema = 1
trusted_authors = ["testuser"]

[modes]
verify = "off"
release = "off"
rollback = "off"
improve = "off"
intake = "off"

[promotion]
after = 5

[budgets]
retries_per_item = 3
run_minutes = 60
runs_per_hour = 2
cooldown_seconds = 420
max_pending = 4

[models]
chain = ["test/model"]

[release]
quiet_minutes = 60

[watch]
minutes = 10

[improve]
max_open = 3
trial_items = 10

[[target]]
repo = "masoudghanbarii/spiral"
default_branch = "master"
release = "tag"
cd = false

[frozen]
paths = [".github/workflows/**", "factory/invariants.toml", "scripts/ci.sh", "scripts/release.sh"]
"#,
    )
    .expect("test factory parses")
}

fn event(
    event: &str,
    action: &str,
    delivery: &str,
    sender: &str,
    comment: Option<&str>,
) -> EventView {
    EventView {
        event: event.to_string(),
        action: action.to_string(),
        repo: "masoudghanbarii/spiral".to_string(),
        issue: 40,
        sender: sender.to_string(),
        delivery: delivery.to_string(),
        comment_body: comment.map(str::to_string),
    }
}

fn admitted_once(event_name: &str, action: &str, delivery: &str) -> Admit {
    let factory = factory();
    admit(
        &event(event_name, action, delivery, "testuser", None),
        &mut IntakeState::default(),
        &factory,
        1_000_000,
    )
}

// ------------------------------------------------------------ signature

#[test]
fn verify_signature_accepts_correct_rejects_wrong_and_malformed() {
    let body = BODY.as_bytes();
    assert!(verify_signature(SECRET, body, SIGNATURE));
    assert!(!verify_signature("other", body, SIGNATURE));
    assert!(!verify_signature(
        SECRET,
        body,
        "sha256=0000000000000000000000000000000000000000000000000000000000000000"
    ));
    assert!(!verify_signature(SECRET, body, "md5=0058f399"));
    assert!(!verify_signature(SECRET, body, "sha256=xyz"));
    assert!(!verify_signature(SECRET, body, "sha256=abc"));
    assert!(!verify_signature(SECRET, body, ""));
}

// ------------------------------------------------------------ admit gates

#[test]
fn gate1_repo_not_a_factory_target_is_skipped() {
    let factory = factory();
    let mut unknown = event("issues", "opened", "d1", "testuser", None);
    unknown.repo = "masoudghanbarii/unknown".into();
    assert_eq!(
        admit(&unknown, &mut IntakeState::default(), &factory, 1_000_000),
        Admit::Skip(SkipReason::NotFactoryTarget)
    );
}

#[test]
fn gate2_action_not_subscribed_is_skipped() {
    assert_eq!(
        admitted_once("issues", "milestoned", "d-gate2"),
        Admit::Skip(SkipReason::NotSubscribed)
    );
}

#[test]
fn gate3_same_delivery_admitted_once() {
    let factory = factory();
    let mut state = IntakeState::default();
    let now = 1_000_000;
    assert!(matches!(
        admit(
            &event("issues", "opened", "dup-1", "testuser", None),
            &mut state,
            &factory,
            now
        ),
        Admit::Queue(_)
    ));
    assert_eq!(
        admit(
            &event("issues", "opened", "dup-1", "testuser", None),
            &mut state,
            &factory,
            now + 10
        ),
        Admit::Skip(SkipReason::DuplicateDelivery)
    );
}

#[test]
fn gate4_sender_outside_trusted_authors_skips_untrusted() {
    let factory = factory();
    assert_eq!(
        admit(
            &event("issues", "opened", "d-untrusted", "untrusted_login", None),
            &mut IntakeState::default(),
            &factory,
            2_000_000
        ),
        Admit::Skip(SkipReason::UntrustedAuthor)
    );
}

#[test]
fn gate5_comment_with_daemon_marker_skips() {
    let factory = factory();
    let mut marked = event("issue_comment", "created", "d-marker", "testuser", None);
    marked.comment_body = Some(format!("ack {DAEMON_MARKER}"));
    assert_eq!(
        admit(&marked, &mut IntakeState::default(), &factory, 3_000_000),
        Admit::Skip(SkipReason::AgentSelfComment)
    );
}

#[test]
fn gate6_notify_only_actions_are_logged_not_run() {
    assert_eq!(
        admitted_once("issues", "closed", "d-notify"),
        Admit::NotifyOnly
    );
}

#[test]
fn gate7_per_item_cooldown_blocks_the_second_admission() {
    let factory = factory();
    let mut state = IntakeState::default();
    let now = 5_000_000;
    assert!(matches!(
        admit(
            &event("issue_comment", "created", "cd-1", "testuser", Some("go")),
            &mut state,
            &factory,
            now
        ),
        Admit::Queue(_)
    ));
    assert_eq!(
        admit(
            &event("issue_comment", "created", "cd-2", "testuser", Some("go")),
            &mut state,
            &factory,
            now + 419
        ),
        Admit::Skip(SkipReason::Cooldown)
    );
    assert!(matches!(
        admit(
            &event("issue_comment", "created", "cd-3", "testuser", Some("go")),
            &mut state,
            &factory,
            now + 420
        ),
        Admit::Queue(_)
    ));
}

#[test]
fn gate8_hourly_cap_blocks_depending_on_the_window() {
    let factory = factory();
    let mut state = IntakeState::default();
    let base = 7_000_000;
    // Admissions must pass the 420 s cooldown too, so space them past it
    // while staying inside the same hourly window.
    assert!(matches!(
        admit(
            &event("issues", "opened", "cap-1", "testuser", None),
            &mut state,
            &factory,
            base
        ),
        Admit::Queue(_)
    ));
    assert!(matches!(
        admit(
            &event("issues", "opened", "cap-2", "testuser", None),
            &mut state,
            &factory,
            base + 420
        ),
        Admit::Queue(_)
    ));
    assert_eq!(
        admit(
            &event("issues", "opened", "cap-3", "testuser", None),
            &mut state,
            &factory,
            base + 840
        ),
        Admit::Skip(SkipReason::HourlyCap)
    );
    // An hour later the cap window is free again.
    assert!(matches!(
        admit(
            &event("issues", "opened", "cap-4", "testuser", None),
            &mut state,
            &factory,
            base + 3601
        ),
        Admit::Queue(_)
    ));
}

fn gate9_factory() -> Factory {
    // A tight queue: capacity 2 for the queue-full gate.
    Factory::parse(
        r#"
schema = 1
trusted_authors = ["testuser"]

[modes]
verify = "off"
release = "off"
rollback = "off"
improve = "off"
intake = "off"

[promotion]
after = 5

[budgets]
retries_per_item = 3
run_minutes = 60
runs_per_hour = 10
cooldown_seconds = 420
max_pending = 2

[models]
chain = ["test/model"]

[release]
quiet_minutes = 60

[watch]
minutes = 10

[improve]
max_open = 3
trial_items = 10

[frozen]
paths = ["factory/invariants.toml"]

[[target]]
repo = "masoudghanbarii/spiral"
default_branch = "master"
release = "tag"
cd = false
"#,
    )
    .expect("gate9 factory parses")
}

#[test]
fn gate9_queue_full_drops_the_newest() {
    let factory = gate9_factory();
    let mut state = IntakeState::default();
    let base = 9_000_000;
    // Fill the queue: two admissions spaced past the cooldown (both inside
    // the hour, so the cap has room and the queue reaches capacity).
    assert!(matches!(
        admit(
            &event("issues", "opened", "q-1", "testuser", None),
            &mut state,
            &factory,
            base
        ),
        Admit::Queue(_)
    ));
    assert!(matches!(
        admit(
            &event("issues", "opened", "q-2", "testuser", None),
            &mut state,
            &factory,
            base + 420
        ),
        Admit::Queue(_)
    ));
    // Cross the hour (cooldown and cap both reset) and hit the FULL queue.
    assert_eq!(
        admit(
            &event("issues", "opened", "q-3", "testuser", None),
            &mut state,
            &factory,
            base + 3_601
        ),
        Admit::Skip(SkipReason::QueueFull)
    );
}

// --------------------------------------------------------------- parse_sse

#[test]
fn parse_sse_handles_multiline_data_and_comments() {
    let events = parse_sse(&[
        ": keepalive comment",
        "event: issues",
        "data: {\"line\":1",
        "data: ,\"more\":true}",
        "",
        "data: bare-data-frame",
        "",
    ]);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].event, "issues");
    assert_eq!(events[0].data, "{\"line\":1\n,\"more\":true}");
    assert_eq!(events[1].event, "message");
    assert_eq!(events[1].data, "bare-data-frame");
}

// --------------------------------------------------------------- stream spans

#[test]
fn stream_spans_carry_the_gap_and_names() {
    let ts = "2026-12-12T19:00:00Z";
    let open = stream_open_span(ts, "unversioned", "curl");
    assert_eq!(open.kind, "stream_open");
    assert_eq!(open.source, "spiral");
    let err = stream_error_span(ts, "unversioned", "curl", "Connection reset", Some(7));
    assert_eq!(err.attrs.get("gap_s").and_then(|v| v.as_u64()), Some(7));
    let recovered = stream_recovered_span(ts, "unversioned", "curl", 42);
    assert_eq!(recovered.kind, "stream_recovered");
    assert_eq!(
        recovered.attrs.get("gap_s").and_then(|v| v.as_u64()),
        Some(42)
    );
}

// ----------------------------------------------------------- span coverage

#[test]
fn span_names_match_the_daemon_vocabulary() {
    let factory = factory();
    let ts = "2026-12-12T19:10:00Z";
    let e = event("issues", "opened", "kv-1", "testuser", None);
    let mut state = IntakeState::default();
    if let Admit::Queue(job) = admit(&e, &mut state, &factory, 10_000_000) {
        let seen = event_seen_span(ts, "unversioned", &e, &e.delivery);
        assert_eq!(seen.kind, "event_seen");
        let queued = queued_span(
            ts,
            "unversioned",
            &e,
            &format!("{}#{}", job.repo, job.issue),
            0,
            None,
        );
        assert_eq!(queued.kind, "queued");
        let skipped = skipped_span(ts, "unversioned", &e, SkipReason::Cooldown);
        assert_eq!(skipped.kind, "skipped");
        assert_eq!(
            skipped.attrs.get("reason").and_then(|v| v.as_str()),
            Some("cooldown")
        );
        let notify = notify_only_span(ts, "unversioned", &e, "masoudghanbarii/spiral#40");
        assert_eq!(notify.kind, "notify_only");
        let drop = queue_full_drop_span(ts, "unversioned", &e, "masoudghanbarii/spiral#40", 12);
        assert_eq!(
            drop.attrs.get("capacity").and_then(|v| v.as_u64()),
            Some(12)
        );
    } else {
        panic!("expected a queued admission");
    }
}
