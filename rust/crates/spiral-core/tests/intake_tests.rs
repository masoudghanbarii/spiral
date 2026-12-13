//! spiral_core::intake — the gate pipeline, the signature verification and
//! the SSE framing, against the daemon contract (issue #40; the snapshot
//! at `docs/adr/0001/assets/daemon-snapshot/`). Pure: no test spawns a
//! process, uses the network, or reads a file. The HMAC vectors were
//! computed with Python's `hmac`/`hashlib` (RFC 4231 for the primitive;
//! the relayed ones cover the four canonical body serialisations).

use spiral_core::factory::{
    Budgets, Factory, Frozen, Improve, Mode, Models, Modes, Promotion, Release, Target, Watch,
};
use spiral_core::intake::*;
use spiral_core::span::{is_hex_id, Stage};

/// The RFC 4231 test-case-2 vector: HMAC-SHA256(key `Jefe`, data `what do
/// ya want for nothing?`).
const RFC4231_TC2: &str = "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843";

const SECRET: &str = "hook-secret";

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// A factory with one watched target and the daemon's effective budgets.
fn test_factory() -> Factory {
    Factory {
        builder: Default::default(),
        intake_routing: spiral_core::factory::IntakeRouting::default(),
        ci: spiral_core::factory::Ci::default(),
        schema: 1,
        trusted_authors: vec!["masoudghanbarii".into()],
        modes: Modes {
            optimize: spiral_core::factory::Mode::Off,
            delivery: spiral_core::factory::Mode::Off,
            verify: Mode::On,
            release: Mode::Shadow,
            rollback: Mode::Off,
            improve: Mode::Shadow,
            intake: Mode::On,
        },
        promotion: Promotion { after: 5 },
        budgets: Budgets {
            retries_per_item: 3,
            run_minutes: 60,
            runs_per_hour: 10,
            cooldown_seconds: 420,
            max_pending: 12,
        },
        models: Models {
            chain: vec!["ollama-cloud/glm-5.3-flash:cloud".into()],
            efforts: std::collections::BTreeMap::new(),
        },
        release: Release { quiet_minutes: 60 },
        watch: Watch {
            minutes: 10,
            interval_seconds: 30,
            fail_threshold: 3,
            min_success_rate: 0.8,
        },
        improve: Improve {
            max_open: 3,
            trial_items: 10,
            min_count: 3,
            window_items: 30,
            every_hours: 24,
            guard_delta: 0.1,
        },
        frozen: Frozen { paths: vec![] },
        target: vec![Target {
            repo: "masoudghanbarii/spiral".into(),
            default_branch: "master".into(),
            release: "tag".into(),
            cd: false,
            soak_paths: vec![],
            deploy_workflow: None,
            rollback_input: None,
            owner: None,
            human_review: false,
            reviewers: vec![],
        }],
        quality_budget: None,
    }
}

/// A webhook event with a fresh delivery id.
fn event_of(event: &str, payload: serde_json::Value) -> WebhookEvent {
    WebhookEvent {
        event: event.into(),
        delivery: "del-42".into(),
        signature: None,
        body: Some(payload),
    }
}

/// A trusted, watched, subscribed `issues` event: the always-admitted one.
fn issues_opened() -> WebhookEvent {
    event_of(
        "issues",
        serde_json::json!({
            "action": "opened",
            "sender": {"login": "masoudghanbarii"},
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": 40},
        }),
    )
}

/// A trusted, watched `issue_comment` event with the given comment body.
fn comment_with(body_text: &str) -> WebhookEvent {
    event_of(
        "issue_comment",
        serde_json::json!({
            "action": "created",
            "sender": {"login": "masoudghanbarii"},
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": 40},
            "comment": {"body": body_text},
        }),
    )
}

// ---------------------------------------------------------------------------
// verify_signature
// ---------------------------------------------------------------------------

#[test]
fn verify_signature_accepts_the_known_vector() {
    // The `verify` primitive is RFC 4231's own shape.
    let body = b"what do ya want for nothing?";
    let header = format!("sha256={RFC4231_TC2}");
    assert!(verify_signature("Jefe", body, &header));
}

#[test]
fn verify_signature_rejects_a_wrong_signature() {
    let body = b"what do ya want for nothing?";
    // One bit off: the wrong key, the wrong body.
    assert!(!verify_signature(
        "jefe",
        body,
        &format!("sha256={RFC4231_TC2}")
    ));
    assert!(!verify_signature(
        "Jefe",
        b"what do ya want for anything?",
        &format!("sha256={RFC4231_TC2}")
    ));
}

#[test]
fn verify_signature_rejects_malformed_headers() {
    assert!(!verify_signature("Jefe", b"x", "nope"));
    // Non-hex characters.
    assert!(!verify_signature("Jefe", b"x", "sha256=zz"));
    // Odd length.
    assert!(!verify_signature("Jefe", b"x", "sha256=abc"));
    // Empty digest.
    assert!(!verify_signature("Jefe", b"x", "sha256="));
    // Wrong length for SHA-256.
    assert!(!verify_signature(
        "Jefe",
        b"x",
        "sha256=5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec384"
    ));
}

#[test]
fn verify_signature_accepts_uppercase_hex() {
    let body = b"what do ya want for nothing?";
    let header = format!("sha256={}", RFC4231_TC2.to_uppercase());
    assert!(verify_signature("Jefe", body, &header));
}

// ---------------------------------------------------------------------------
// the relayed signature (the four canonical serialisations)
// ---------------------------------------------------------------------------

/// The body of the relayed vectors: key order `z` before `a` (sort_keys
/// moves it) and a non-ASCII letter (ensure_ascii escapes it).
fn relayed_body() -> serde_json::Value {
    serde_json::json!({"z": "caf\u{e9}", "a": "x"})
}

#[test]
fn verify_signature_relayed_accepts_every_canonical_form() {
    let body = relayed_body();
    let accepted = [
        // compact, insertion order, UTF-8
        "sha256=5acf3133d5fc2f8cadd0a843c648623582e2b24527300274518cad0254bd4bb8",
        // compact, insertion order, ASCII-escaped
        "sha256=47c9591d2e6f5b8809a5812f296351d7c4ee46f1ae277809df98cf9c778b1bc8",
        // compact, sorted keys, UTF-8
        "sha256=7916468df3016ca83a410e5c805888e9b0977820457dc107284e2bc2a4d8062e",
        // compact, sorted keys, ASCII-escaped
        "sha256=3702e2afded82c16fd2fc4cfb34d7968736745b6f76fdff94bdabeee7b846fa1",
    ];
    for header in accepted {
        assert!(
            verify_signature_relayed(SECRET, "", Some(&body), header),
            "the canonical form {header} must be accepted"
        );
    }
}

#[test]
fn verify_signature_relayed_escapes_surrogate_pairs() {
    // U+1D54F (𝕏) is above the basic plane: `json.dumps(ensure_ascii=True)`
    // emits the UTF-16 surrogate pair.
    let body = serde_json::json!({"k": "\u{1d54f}"});
    assert!(verify_signature_relayed(
        SECRET,
        "",
        Some(&body),
        "sha256=60df9d75eba031ee99f0a9ad90d1ca2b8bf56a42df11fba6849993f74be4f020"
    ));
}

#[test]
fn verify_signature_relayed_also_tries_the_raw_data() {
    // A relay that passes the body bytes through unchanged is covered by
    // the first (raw) attempt: HMAC-SHA256(b"hook-secret", b`{"a":1}`),
    // computed offline with Python's hmac/hashlib.
    assert!(verify_signature_relayed(
        SECRET,
        "{\"a\":1}",
        None,
        "sha256=eb8ded9d103e519ca7e2ab1be0df069c649c61531b59a9dcbf2fa2e799fb1fa6"
    ));
    // And rejects when neither the raw bytes nor any canonical form fits.
    assert!(!verify_signature_relayed(
        SECRET,
        "{\"a\":1}",
        Some(&serde_json::json!({"a": 1})),
        "sha256=0000000000000000000000000000000000000000000000000000000000000000"
    ));
}

#[test]
fn verify_signature_relayed_rejects_a_wrong_secret() {
    let body = relayed_body();
    assert!(!verify_signature_relayed(
        "another-secret",
        "",
        Some(&body),
        "sha256=5acf3133d5fc2f8cadd0a843c648623582e2b24527300274518cad0254bd4bb8"
    ));
}

// ---------------------------------------------------------------------------
// parse_sse
// ---------------------------------------------------------------------------

#[test]
fn parse_sse_joins_multi_line_data_and_ignores_comments() {
    let lines = vec![
        ": keepalive comment", // ignored (snapshot §0)
        "event: issues",
        "id: del-7",
        "x-hub-signature-256: sha256=abc",
        "data: {\"a\": 1,",
        "data:  \"b\": 2}",
        "",
        ": the next frame",
        "event: ping",
        "data: {}",
        // no trailing blank: the last frame still parses
    ];
    let events = parse_sse(&lines);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].event, "issues");
    assert_eq!(events[0].delivery, "del-7");
    assert_eq!(events[0].signature.as_deref(), Some("sha256=abc"));
    // One leading space after the colon is stripped, no more.
    assert_eq!(events[0].data, "{\"a\": 1,\n \"b\": 2}");
    assert_eq!(events[1].event, "ping");
    assert_eq!(events[1].data, "{}");
}

#[test]
fn parse_sse_strips_carriage_returns() {
    let lines = vec!["event: issues\r", "id: del-8\r", "data: {}\r", ""];
    let events = parse_sse(&lines);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].delivery, "del-8");
}

#[test]
fn parse_sse_handles_a_frame_without_event_or_id() {
    let events = parse_sse(&["data: hello"]);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event, "");
    assert_eq!(events[0].delivery, "");
    assert_eq!(events[0].data, "hello");
}

#[test]
fn parse_sse_skips_empty_frames() {
    let events = parse_sse(&["", "", ": comment", ""]);
    assert!(events.is_empty());
}

// ---------------------------------------------------------------------------
// WebhookEvent
// ---------------------------------------------------------------------------

#[test]
fn webhook_parse_extracts_the_smee_envelope() {
    let envelope = serde_json::json!({
        "headers": {
            "x-github-event": "issues",
            "x-github-delivery": "del-envelope",
            "x-hub-signature-256": "sha256=ff",
        },
        "body": issues_opened().body.unwrap(),
    });
    let sse = SseEvent {
        event: String::new(),
        delivery: String::new(),
        signature: Some("sha256=frame-level".into()),
        data: envelope.to_string(),
    };
    let webhook = WebhookEvent::parse(&sse);
    assert_eq!(webhook.event, "issues");
    assert_eq!(webhook.delivery, "del-envelope");
    assert_eq!(webhook.signature.as_deref(), Some("sha256=ff"));
    assert_eq!(webhook.body, Some(sse_data_body(&envelope)));
}

fn sse_data_body(envelope: &serde_json::Value) -> serde_json::Value {
    envelope.get("body").cloned().unwrap()
}

#[test]
fn webhook_parse_falls_back_to_the_frame_fields() {
    let sse = SseEvent {
        event: "issue_comment".into(),
        delivery: "del-9".into(),
        signature: Some("sha256=ee".into()),
        data: comment_with("hello").body.unwrap().to_string(),
    };
    let webhook = WebhookEvent::parse(&sse);
    assert_eq!(webhook.event, "issue_comment");
    assert_eq!(webhook.delivery, "del-9");
    assert_eq!(webhook.action(), Some("created"));
    assert_eq!(webhook.repo(), Some("masoudghanbarii/spiral"));
    assert_eq!(
        webhook.item().map(|item| item.to_string()).as_deref(),
        Some("masoudghanbarii/spiral#40")
    );
}

#[test]
fn webhook_accessors_are_none_on_garbage() {
    let payload = event_of("issues", serde_json::json!({"action": "opened"}));
    assert_eq!(payload.repo(), None);
    assert_eq!(payload.login(), None);
    assert_eq!(payload.issue_number(), None);
    assert_eq!(payload.item(), None);
    assert_eq!(payload.comment_body(), None);
}

// ---------------------------------------------------------------------------
// admit — one test per skip reason, in the issue's order
// ---------------------------------------------------------------------------

#[test]
fn admit_skips_repo_not_watched() {
    let state = IntakeState::default();
    let factory = test_factory();
    // An unwatched repo.
    let stray = event_of(
        "issues",
        serde_json::json!({
            "action": "opened",
            "sender": {"login": "masoudghanbarii"},
            "repository": {"full_name": "octo/stray"},
            "issue": {"number": 1},
        }),
    );
    assert_eq!(
        admit(&stray, &state, &factory, 0.0),
        Admit::Skip(SkipReason::RepoNotWatched)
    );
    // No repo, no item: the same fail-closed gate.
    let blank = event_of("issues", serde_json::json!({"action": "opened"}));
    assert_eq!(
        admit(&blank, &state, &factory, 0.0),
        Admit::Skip(SkipReason::RepoNotWatched)
    );
}

#[test]
fn admit_skips_action_not_subscribed() {
    let state = IntakeState::default();
    let factory = test_factory();
    let unassigned = event_of(
        "issues",
        serde_json::json!({
            "action": "unassigned",
            "sender": {"login": "masoudghanbarii"},
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": 40},
        }),
    );
    assert_eq!(
        admit(&unassigned, &state, &factory, 0.0),
        Admit::Skip(SkipReason::ActionNotSubscribed)
    );
    // An event type the factory does not know lets no action pass.
    let wiki = event_of(
        "wiki",
        serde_json::json!({
            "action": "created",
            "sender": {"login": "masoudghanbarii"},
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": 40},
        }),
    );
    assert_eq!(
        admit(&wiki, &state, &factory, 0.0),
        Admit::Skip(SkipReason::ActionNotSubscribed)
    );
}

#[test]
fn admit_skips_duplicate_delivery() {
    let factory = test_factory();
    let mut state = IntakeState::default();
    let event = issues_opened();
    assert_eq!(
        admit(&event, &state, &factory, 0.0),
        Admit::Queue(IntakeJob {
            item: event.item().unwrap(),
            event: "issues".into(),
            action: "opened".into(),
            delivery: "del-42".into(),
            queued_epoch: 0.0,
            payload: event.body.clone(),
            owner: None,
        })
    );
    state.record_queued(
        IntakeJob {
            item: event.item().unwrap(),
            event: "issues".into(),
            action: "opened".into(),
            delivery: "del-42".into(),
            queued_epoch: 0.0,
            payload: event.body.clone(),
            owner: None,
        },
        0.0,
    );
    // Long after the cooldown, the same delivery is still seen before.
    assert_eq!(
        admit(&event, &state, &factory, 10_000.0),
        Admit::Skip(SkipReason::DuplicateDelivery)
    );
}

#[test]
fn admit_skips_untrusted_author() {
    let state = IntakeState::default();
    let factory = test_factory();
    let stranger = event_of(
        "issues",
        serde_json::json!({
            "action": "opened",
            "sender": {"login": "a-stranger"},
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": 40},
        }),
    );
    assert_eq!(
        admit(&stranger, &state, &factory, 0.0),
        Admit::Skip(SkipReason::UntrustedAuthor)
    );
    let anonymous = event_of(
        "issues",
        serde_json::json!({
            "action": "opened",
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": 40},
        }),
    );
    assert_eq!(
        admit(&anonymous, &state, &factory, 0.0),
        Admit::Skip(SkipReason::UntrustedAuthor)
    );
}

#[test]
fn admit_skips_the_daemon_marker_comment() {
    let state = IntakeState::default();
    let factory = test_factory();
    let own = comment_with("[Design system D5] done\n\n<!-- issue-agent:autonomous-run -->\n");
    assert_eq!(
        admit(&own, &state, &factory, 0.0),
        Admit::Skip(SkipReason::AgentSelfComment)
    );
    // A comment without the marker passes the gate (it can queue).
    let human = comment_with("please take another look");
    assert_eq!(
        admit(&human, &state, &factory, 0.0),
        Admit::Queue(IntakeJob {
            item: human.item().unwrap(),
            event: "issue_comment".into(),
            action: "created".into(),
            delivery: "del-42".into(),
            queued_epoch: 0.0,
            payload: human.body.clone(),
            owner: None,
        })
    );
}

#[test]
fn admit_notifies_only_for_noop_actions() {
    let state = IntakeState::default();
    let factory = test_factory();
    let closed = event_of(
        "issues",
        serde_json::json!({
            "action": "closed",
            "sender": {"login": "masoudghanbarii"},
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": 40},
        }),
    );
    assert_eq!(admit(&closed, &state, &factory, 0.0), Admit::NotifyOnly);
    let status = event_of(
        "issues",
        serde_json::json!({
            "action": "status_changed",
            "sender": {"login": "masoudghanbarii"},
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": 40},
        }),
    );
    assert_eq!(admit(&status, &state, &factory, 0.0), Admit::NotifyOnly);
}

#[test]
fn admit_skips_cooldown() {
    let factory = test_factory();
    let mut state = IntakeState::default();
    let event = issues_opened();
    if let Admit::Queue(job) = admit(&event, &state, &factory, 0.0) {
        state.record_queued(job, 0.0);
    } else {
        panic!("first admit must queue");
    }
    // 419s in, still closed (420s effective budget). A fresh delivery —
    // the same delivery would trip the dedupe gate (3) first.
    let mut again = issues_opened();
    again.delivery = "del-again".into();
    assert_eq!(
        admit(&again, &state, &factory, 419.0),
        Admit::Skip(SkipReason::Cooldown)
    );
    // The remaining window is what the span carries.
    let remaining = state.cooldown_remaining(&event.item().unwrap(), 419.0, 420);
    assert_eq!(remaining, Some(1.0));
    // A different item (#41) has no cooldown in the way.
    let mut other = issues_opened();
    other.delivery = "del-other".into();
    other.body = Some(serde_json::json!({
        "action": "opened",
        "sender": {"login": "masoudghanbarii"},
        "repository": {"full_name": "masoudghanbarii/spiral"},
        "issue": {"number": 41},
    }));
    assert_eq!(
        admit(&other, &state, &factory, 419.0),
        Admit::Queue(IntakeJob {
            item: other.item().unwrap(),
            event: "issues".into(),
            action: "opened".into(),
            delivery: "del-other".into(),
            queued_epoch: 419.0,
            payload: other.body.clone(),
            owner: None,
        })
    );
    // Just past the window, the same item queues again.
    let mut later = issues_opened();
    later.delivery = "del-later".into();
    assert_eq!(
        admit(&later, &state, &factory, 420.0),
        Admit::Queue(IntakeJob {
            item: later.item().unwrap(),
            event: "issues".into(),
            action: "opened".into(),
            delivery: "del-later".into(),
            queued_epoch: 420.0,
            payload: later.body.clone(),
            owner: None,
        })
    );
}

#[test]
fn admit_skips_hourly_cap() {
    let factory = test_factory();
    let mut state = IntakeState::default();
    for second in 0..10 {
        state.run_timestamps.push(second as f64);
    }
    assert_eq!(
        admit(&issues_opened(), &state, &factory, 100.0),
        Admit::Skip(SkipReason::HourlyCap)
    );
    // One past the hour's trailing edge frees the cap (only the window
    // `[now - 3600, now]` counts).
    let mut state = IntakeState::default();
    for second in 0..9 {
        state.run_timestamps.push(second as f64);
    }
    state.run_timestamps.push(-3601.0);
    let event = issues_opened();
    assert_eq!(
        admit(&event, &state, &factory, 100.0),
        Admit::Queue(IntakeJob {
            item: event.item().unwrap(),
            event: "issues".into(),
            action: "opened".into(),
            delivery: "del-42".into(),
            queued_epoch: 100.0,
            payload: event.body.clone(),
            owner: None,
        })
    );
}

#[test]
fn admit_skips_queue_full_and_drops_the_new_job() {
    // A tighter `max_pending`: with the daemon's defaults (cap 10,
    // max_pending 12) an enqueued run always feeds the hourly cap before
    // the queue can overflow — the drop fires when the queue is already
    // full (a tighter knob, or queue state restored across a restart).
    let factory = Factory {
        intake_routing: spiral_core::factory::IntakeRouting::default(),
        budgets: Budgets {
            retries_per_item: 3,
            run_minutes: 60,
            runs_per_hour: 100,
            cooldown_seconds: 1,
            max_pending: 2,
        },
        ..test_factory()
    };
    let mut state = IntakeState::default();
    // Two distinct items enqueue (each with a fresh delivery).
    for issue in [40, 41] {
        let mut event = issues_opened();
        event.delivery = format!("del-pending-{issue}");
        event.body = Some(serde_json::json!({
            "action": "opened",
            "sender": {"login": "masoudghanbarii"},
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": issue},
        }));
        match admit(&event, &state, &factory, 0.0) {
            Admit::Queue(job) => {
                assert_eq!(job.item.issue, issue);
                state.record_queued(job, 0.0);
            }
            other => panic!("fill admit {issue} must queue, got {other:?}"),
        }
    }
    assert_eq!(state.queue.len(), 2);
    // Full: the third event passes every earlier gate but queues nothing.
    let mut third = issues_opened();
    third.delivery = "del-pending-42".into();
    third.body = Some(serde_json::json!({
        "action": "opened",
        "sender": {"login": "masoudghanbarii"},
        "repository": {"full_name": "masoudghanbarii/spiral"},
        "issue": {"number": 42},
    }));
    assert_eq!(
        admit(&third, &state, &factory, 0.0),
        Admit::Skip(SkipReason::QueueFull)
    );
    assert_eq!(state.queue.len(), 2);
    // The dropped job is recorded nowhere: no delivery, no cooldown, no cap.
    assert!(!state.deliveries.contains_key("del-pending-42"));
    assert_eq!(state.run_timestamps.len(), 2);
}

#[test]
fn admit_queues_when_every_gate_passes() {
    let state = IntakeState::default();
    let factory = test_factory();
    let event = issues_opened();
    let now = 1_765_507_200.0;
    assert_eq!(
        admit(&event, &state, &factory, now),
        Admit::Queue(IntakeJob {
            item: event.item().unwrap(),
            event: "issues".into(),
            action: "opened".into(),
            delivery: "del-42".into(),
            queued_epoch: now,
            payload: event.body.clone(),
            owner: None,
        })
    );
}

#[test]
fn the_gates_fire_in_the_given_order() {
    // A payload that would fail every gate reports the first one.
    let blank = event_of(
        "wiki",
        serde_json::json!({"comment": {"body": "<!-- issue-agent:autonomous-run -->"}}),
    );
    let factory = test_factory();
    assert_eq!(
        admit(&blank, &IntakeState::default(), &factory, 0.0),
        Admit::Skip(SkipReason::RepoNotWatched)
    );
    // Watched repo, but nothing else: the second gate.
    let no_action = event_of(
        "issues",
        serde_json::json!({
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": 40},
        }),
    );
    assert_eq!(
        admit(&no_action, &IntakeState::default(), &factory, 0.0),
        Admit::Skip(SkipReason::ActionNotSubscribed)
    );
}

// ---------------------------------------------------------------------------
// IntakeState
// ---------------------------------------------------------------------------

#[test]
fn record_queued_feeds_every_window() {
    let factory = test_factory();
    let mut state = IntakeState::default();
    let event = issues_opened();
    let job = match admit(&event, &state, &factory, 0.0) {
        Admit::Queue(job) => job,
        _ => panic!("must queue"),
    };
    state.record_queued(job, 0.0);
    // Delivery seen, cooldown set, cap window fed, queue fed.
    assert_eq!(state.deliveries.get("del-42"), Some(&0.0));
    assert_eq!(
        state.last_run_by_item.get(&event.item().unwrap()),
        Some(&0.0)
    );
    assert_eq!(state.run_timestamps, vec![0.0]);
    assert_eq!(state.queue.len(), 1);
}

#[test]
fn runs_in_last_hour_counts_only_the_window() {
    let state = IntakeState {
        run_timestamps: vec![
            -10.0, 0.0, 3_599.0, 3_600.0,
            3_600.1, // just outside (ts < now - 3600 fails; >= keeps)
            7_201.0,
        ],
        ..Default::default()
    };
    assert_eq!(state.runs_in_last_hour(3_600.0), 3);
}

#[test]
fn prune_deliveries_keeps_seven_days() {
    let mut state = IntakeState::default();
    let now = 1_000_000.0;
    state
        .deliveries
        .insert("old".into(), now - 7.0 * 24.0 * 3600.0 - 1.0);
    state.deliveries.insert("fresh".into(), now - 60.0);
    state.prune_deliveries(now);
    assert!(!state.deliveries.contains_key("old"));
    assert!(state.deliveries.contains_key("fresh"));
}

#[test]
fn cooldown_remaining_holds_inside_the_window() {
    let mut state = IntakeState::default();
    state.last_run_by_item.insert(
        spiral_core::span::ItemRef::parse("masoudghanbarii/spiral#40").unwrap(),
        1000.0,
    );
    assert_eq!(
        state.cooldown_remaining(
            &spiral_core::span::ItemRef::parse("masoudghanbarii/spiral#40").unwrap(),
            1100.0,
            420
        ),
        Some(320.0)
    );
    assert_eq!(
        state.cooldown_remaining(
            &spiral_core::span::ItemRef::parse("masoudghanbarii/spiral#40").unwrap(),
            1420.0,
            420
        ),
        None
    );
    assert_eq!(
        state.cooldown_remaining(
            &spiral_core::span::ItemRef::parse("masoudghanbarii/spiral#41").unwrap(),
            1100.0,
            420
        ),
        None
    );
}

// ---------------------------------------------------------------------------
// spans
// ---------------------------------------------------------------------------

const TS: &str = "2026-12-12T01:02:03Z";
const FACTORY_VERSION: &str = "a1b2c3d4e5f6";

#[test]
fn the_event_level_spans_carry_their_facts() {
    let event = issues_opened();
    let item = event.item().unwrap();
    let seen = event_seen_span(&event, TS, FACTORY_VERSION);
    assert_eq!(seen.kind, "event_seen");
    assert_eq!(seen.stage, Stage::Intake);
    assert_eq!(seen.source, "spiral");
    assert_eq!(seen.factory, FACTORY_VERSION);
    assert_eq!(seen.ts, TS);
    assert_eq!(seen.item.as_ref(), Some(&item));
    assert!(seen.attrs.get("event").and_then(serde_json::Value::as_str) == Some("issues"));
    assert!(seen.validate().is_ok());
    assert!(is_hex_id(&seen.id));

    let queued = queued_span(
        &IntakeJob {
            item: item.clone(),
            event: "issues".into(),
            action: "opened".into(),
            delivery: "del-42".into(),
            queued_epoch: 12.0,
            payload: None,
            owner: None,
        },
        TS,
        FACTORY_VERSION,
    );
    assert_eq!(queued.kind, "queued");
    assert_eq!(
        queued.attrs.get("queued_epoch"),
        Some(&serde_json::json!(12.0))
    );
    assert!(queued.validate().is_ok());

    let skipped = skipped_span(&event, SkipReason::Cooldown, Some(1.5), TS, FACTORY_VERSION);
    assert_eq!(skipped.kind, "skipped");
    assert_eq!(
        skipped.attrs.get("reason"),
        Some(&serde_json::json!("cooldown"))
    );
    assert_eq!(
        skipped.attrs.get("remaining_s"),
        Some(&serde_json::json!(1.5))
    );
    assert!(skipped.validate().is_ok());

    let plain = skipped_span(
        &event,
        SkipReason::ActionNotSubscribed,
        None,
        TS,
        FACTORY_VERSION,
    );
    assert!(plain.attrs.get("remaining_s").is_none());
    assert_eq!(
        plain.attrs.get("reason"),
        Some(&serde_json::json!("action_not_subscribed"))
    );

    let notified = notify_only_span(&event, TS, FACTORY_VERSION);
    assert_eq!(notified.kind, "notify_only");
    assert!(notified.validate().is_ok());

    let dropped = queue_full_drop_span(&event, TS, FACTORY_VERSION);
    assert_eq!(dropped.kind, "queue_full_drop");
    assert_eq!(dropped.item.as_ref(), Some(&item));
    assert!(dropped.validate().is_ok());
}

#[test]
fn the_stream_spans_are_fleet_level() {
    let open = stream_open_span(TS, FACTORY_VERSION);
    assert_eq!(open.kind, "stream_open");
    assert_eq!(open.item, None);

    let error = stream_error_span("curl_exit_7", TS, FACTORY_VERSION);
    assert_eq!(error.kind, "stream_error");
    assert_eq!(error.item, None);
    assert_eq!(
        error.attrs.get("error"),
        Some(&serde_json::json!("curl_exit_7"))
    );

    // The recovered span carries the gap in seconds (the issue's item).
    let recovered = stream_recovered_span(12.5, TS, FACTORY_VERSION);
    assert_eq!(recovered.kind, "stream_recovered");
    assert_eq!(recovered.item, None);
    assert_eq!(recovered.attrs.get("gap_s"), Some(&serde_json::json!(12.5)));

    for span in [open, error, recovered] {
        assert!(span.validate().is_ok());
        assert!(is_hex_id(&span.id));
    }
}

// ---------------------------------------------------------------------------
// the factory's new budgets
// ---------------------------------------------------------------------------

const BUDGETS_BASE_TOML: &str = "\
schema = 1
trusted_authors = [\"masoudghanbarii\"]

[modes]
verify = \"on\"
release = \"shadow\"
rollback = \"shadow\"
improve = \"shadow\"
intake = \"on\"

[promotion]
after = 5

[budgets]
retries_per_item = 3
run_minutes = 60
runs_per_hour = 10

[models]
chain = [\"m/one\"]

[release]
quiet_minutes = 60

[watch]
minutes = 10

[improve]
max_open = 3
trial_items = 10

[frozen]
paths = []
";

#[test]
fn the_intake_budgets_default_to_the_daemon_values() {
    let factory = Factory::parse(BUDGETS_BASE_TOML).unwrap();
    assert_eq!(factory.budgets.cooldown_seconds, 420);
    assert_eq!(factory.budgets.max_pending, 12);
}

#[test]
fn the_intake_budgets_take_explicit_values() {
    let text = BUDGETS_BASE_TOML.replacen(
        "runs_per_hour = 10",
        "runs_per_hour = 10\ncooldown_seconds = 90\nmax_pending = 4",
        1,
    );
    let factory = Factory::parse(&text).unwrap();
    assert_eq!(factory.budgets.cooldown_seconds, 90);
    assert_eq!(factory.budgets.max_pending, 4);
}

#[test]
fn invariants_ceilings_still_cover_the_old_budgets() {
    // The new intake keys are rate knobs, not spend: no ceilings needed.
    let factory = Factory::parse(BUDGETS_BASE_TOML).unwrap();
    let invariants = spiral_core::factory::Invariants::parse(
        "schema = 1\n\n[ceilings]\nretries_per_item = 5\nrun_minutes = 60\nruns_per_hour = 10\nimprove_max_open = 5\n\n[frozen]\npaths = []\n",
    )
    .unwrap();
    assert!(spiral_core::factory::validate(&factory, &invariants).is_ok());
}

#[test]
fn an_unknown_budget_key_is_still_rejected() {
    let text =
        BUDGETS_BASE_TOML.replacen("runs_per_hour = 10", "runs_per_hour = 10\nmax_queue = 4", 1);
    assert!(Factory::parse(&text).is_err());
}

#[test]
fn the_subscribed_and_notify_only_sets_match_the_snapshot() {
    // Snapshot §4: issues ⊇ (opened, edited, closed, reopened, assigned,
    // labeled, status_changed); issue_comment ⊇ (created, edited).
    for action in [
        "opened",
        "edited",
        "closed",
        "reopened",
        "assigned",
        "labeled",
        "status_changed",
    ] {
        assert!(is_subscribed("issues", action));
    }
    for action in ["created", "edited"] {
        assert!(is_subscribed("issue_comment", action));
    }
    assert!(!is_subscribed("issues", "created"));
    assert!(!is_subscribed("issue_comment", "closed"));
    // Snapshot §6: noop_actions issues → (closed, status_changed).
    assert!(is_notify_only("issues", "closed"));
    assert!(is_notify_only("issues", "status_changed"));
    assert!(!is_notify_only("issue_comment", "closed"));
    assert!(!is_notify_only("issues", "opened"));
}

// ------------------------------------------------- the owner gate (issue #126)

/// `OwnerUnresolved` spells itself `owner_unresolved` on the skip span:
/// the reason the account directory's verdict took (issue #126).
#[test]
fn the_owner_unresolved_reason_spells_itself_owner_unresolved() {
    assert_eq!(SkipReason::OwnerUnresolved.as_str(), "owner_unresolved");
}

/// The queued span carries the resolved owner as `attrs.owner` (issue
/// #126): the intake-time email spelling that the fold and the API
/// later surface — and an owner-less job carries no attribute, never
/// an empty string.
#[test]
fn the_queued_span_carries_the_owner_when_the_job_has_one() {
    let item = issues_opened().item().expect("the event names an item");
    let job = |owner: Option<&str>| IntakeJob {
        item: item.clone(),
        event: "issues".into(),
        action: "opened".into(),
        delivery: "del-42".into(),
        queued_epoch: 12.0,
        payload: None,
        owner: owner.map(str::to_string),
    };
    let with = queued_span(&job(Some("who@example.com")), TS, FACTORY_VERSION);
    assert_eq!(
        with.attrs.get("owner"),
        Some(&serde_json::json!("who@example.com")),
        "the email rides the queued span"
    );
    let without = queued_span(&job(None), TS, FACTORY_VERSION);
    assert!(without.attrs.get("owner").is_none(), "absent, never empty");
    assert!(with.validate().is_ok() && without.validate().is_ok());
}
