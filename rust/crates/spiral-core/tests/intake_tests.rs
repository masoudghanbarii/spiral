//! spiral_core::intake - the gate pipeline, the signature verification and
//! the SSE framing, against the daemon contract (issue #40; the snapshot
//! at `docs/adr/0001/assets/daemon-snapshot/`). Pure: no test spawns a
//! process, uses the network, or reads a file. The HMAC vectors were
//! computed with Python's `hmac`/`hashlib` (RFC 4231 for the primitive;
//! the relayed ones cover the four canonical body serialisations).

use spiral_core::factory::{
    Budgets, Factory, Frozen, Improve, Mode, Models, Modes, Promotion, Release, Target, Watch,
};
use spiral_core::intake::*;
use spiral_core::loop_guard::GuardReason;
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
        instructions: Default::default(),
        identity: None,
        agent: spiral_core::factory::AgentSettings::default(),
        providers: Vec::new(),
        usage_windows: Vec::new(),
        merge_policy: Default::default(),
        pipeline: Default::default(),
        switch: Default::default(),
        builder: Default::default(),
        loop_guard: spiral_core::factory::LoopGuardConfig::default(),
        relay: Default::default(),
        contention: spiral_core::factory::ContentionConfig::default(),
        outbox: None,
        alerting: None,
        alert: Vec::new(),
        stuck: None,
        holds: Default::default(),
        merge_gate: Default::default(),
        flags: None,
        runbook: None,
        confidence_gate: None,
        ci_feedback: None,
        intake_routing: spiral_core::factory::IntakeRouting::default(),
        ci: spiral_core::factory::Ci::default(),
        schema: 1,
        trusted_authors: vec!["masoudghanbarii".into()],
        modes: Modes {
            script: Mode::Off,
            optimize: spiral_core::factory::Mode::Off,
            stage: spiral_core::factory::Mode::Off,
            scan: spiral_core::factory::Mode::Off,
            outbox: Mode::Off,
            delivery: spiral_core::factory::Mode::Off,
            verify: Mode::On,
            release: Mode::Shadow,
            rollback: Mode::Off,
            improve: Mode::Shadow,
            intake: Mode::On,
            result_delivery: Mode::Off,
            agent_archive: Mode::Off,
            subagent: Mode::Off,
            desktop: Mode::Off,
        },
        promotion: Promotion { after: 5 },
        budgets: Budgets {
            continuation_window_seconds: 30,
            max_chained_continuations: 3,
            script_seconds: 30,
            script_operations: 200,
            command_deadline_seconds: 300,
            retries_per_item: 3,
            run_minutes: 60,
            runs_per_hour: 10,
            cooldown_seconds: 420,
            max_pending: 12,
            max_artifact_inflated_bytes: 1_073_741_824,
            max_desktops: 2,
            desktop_disk_bytes: 21_474_836_480,
            desktop_boot_seconds: 120,
        },
        models: Models {
            paused: Vec::new(),
            verify: Vec::new(),
            chain: vec!["ollama-cloud/glm-5.3-flash:cloud".into()],
            efforts: std::collections::BTreeMap::new(),
            effort: None,
            advisor: None,
            advisors: std::collections::BTreeMap::new(),
            routes: std::collections::BTreeMap::new(),
            aliases: std::collections::BTreeMap::new(),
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
        runner_fleets: Vec::new(),
        commit_attribution: None,
        credential_scopes: Default::default(),
        delivery_limits: Default::default(),
        governance_intake: None,
        target: vec![Target {
            plugins: Vec::new(),
            identity: None,
            agent: None,
            repo: "masoudghanbarii/spiral".into(),
            default_branch: "master".into(),
            max_diff_lines: None,
            release: "tag".into(),
            cd: false,
            soak_paths: vec![],
            deploy_workflow: None,
            rollback_input: None,
            owner: None,
            runner: None,
            human_review: false,
            reviewers: vec![],
            confidence_gate: None,
            line_automation_id: None,
        }],
        quality_budget: None,
        paused_senders: Vec::new(),
        dispatch_revalidate: true,
        image_variants: vec![],
        // Issue #157: no manifest in the fixture - the permission
        // layer is inert, the runs behave exactly as before.
        permissions: Default::default(),
        merge: None,
        diff_guard: Default::default(),
        scheduling: Default::default(),
        max_simultaneous_runs: None,
        review_thresholds: None,
        backend: Default::default(),
        tracker: Default::default(),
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
// admit - one test per skip reason, in the issue's order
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
            force_start: false,
            stage: String::new(),
            step: String::new(),
            model: Some("ollama-cloud/glm-5.3-flash:cloud".into()),
            runner: Option::None,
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
            force_start: false,
            stage: String::new(),
            step: String::new(),
            model: None,
            runner: Option::None,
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
            force_start: false,
            stage: String::new(),
            step: String::new(),
            model: Some("ollama-cloud/glm-5.3-flash:cloud".into()),
            runner: Option::None,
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
    // 419s in, still closed (420s effective budget). A fresh delivery -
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
            force_start: false,
            stage: String::new(),
            step: String::new(),
            model: Some("ollama-cloud/glm-5.3-flash:cloud".into()),
            runner: Option::None,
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
            force_start: false,
            stage: String::new(),
            step: String::new(),
            model: Some("ollama-cloud/glm-5.3-flash:cloud".into()),
            runner: Option::None,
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
            force_start: false,
            stage: String::new(),
            step: String::new(),
            model: Some("ollama-cloud/glm-5.3-flash:cloud".into()),
            runner: Option::None,
        })
    );
}

#[test]
fn admit_skips_queue_full_and_drops_the_new_job() {
    // A tighter `max_pending`: with the daemon's defaults (cap 10,
    // max_pending 12) an enqueued run always feeds the hourly cap before
    // the queue can overflow - the drop fires when the queue is already
    // full (a tighter knob, or queue state restored across a restart).
    let factory = Factory {
        identity: None,
        intake_routing: spiral_core::factory::IntakeRouting::default(),
        budgets: Budgets {
            continuation_window_seconds: 30,
            max_chained_continuations: 3,
            script_seconds: 30,
            script_operations: 200,
            command_deadline_seconds: 300,
            retries_per_item: 3,
            run_minutes: 60,
            runs_per_hour: 100,
            cooldown_seconds: 1,
            max_pending: 2,
            max_artifact_inflated_bytes: 1_073_741_824,
            max_desktops: 2,
            desktop_disk_bytes: 21_474_836_480,
            desktop_boot_seconds: 120,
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
            force_start: false,
            stage: String::new(),
            step: String::new(),
            model: Some("ollama-cloud/glm-5.3-flash:cloud".into()),
            runner: Option::None,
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
            force_start: false,
            stage: String::new(),
            step: String::new(),
            model: None,
            runner: Option::None,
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
/// later surface - and an owner-less job carries no attribute, never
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
        force_start: false,
        stage: String::new(),
        step: String::new(),
        model: None,
        runner: Option::None,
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

/// The queued span carries the requested model as `attrs.model` (issue
/// #190): the chain entry the job's planning resolved at enqueue - and
/// a model-less job carries no attribute, never an empty string.
#[test]
fn the_queued_span_carries_the_requested_model_when_the_job_has_one() {
    let item = issues_opened().item().expect("the event names an item");
    let job = |model: Option<&str>| IntakeJob {
        item: item.clone(),
        event: "issues".into(),
        action: "opened".into(),
        delivery: "del-42".into(),
        queued_epoch: 12.0,
        payload: None,
        owner: None,
        force_start: false,
        stage: String::new(),
        step: String::new(),
        model: model.map(str::to_string),
        runner: Option::None,
    };
    let with = queued_span(&job(Some("ollama-cloud/m")), TS, FACTORY_VERSION);
    assert_eq!(
        with.attrs.get("model"),
        Some(&serde_json::json!("ollama-cloud/m")),
        "the requested model rides the queued span"
    );
    let without = queued_span(&job(None), TS, FACTORY_VERSION);
    assert!(without.attrs.get("model").is_none(), "absent, never empty");
    assert!(with.validate().is_ok() && without.validate().is_ok());
}

/// The admitted job snapshots the resolved model at queue time (issue
/// #190): `admit` reads the factory's models once, at planning - a
/// mid-flight change of the workspace default rewrites nothing, the
/// job (and the queued span beneath it) keeps the enqueue-time
/// spelling for every later surface to read.
#[test]
fn the_admitted_job_snapshots_the_resolved_model_at_queue_time() {
    let factory = test_factory();
    let state = IntakeState::default();
    let event = issues_opened();
    let Admit::Queue(job) = admit(&event, &state, &factory, 0.0) else {
        panic!("the gates pass; the job queues");
    };
    assert_eq!(
        job.model.as_deref(),
        Some("ollama-cloud/glm-5.3-flash:cloud"),
        "the first chain entry, resolved once at planning"
    );
}

// ------------------------------------------------- the loop guard (issue #139)

/// A trusted, watched `issue_comment` event whose sender carries the
/// full identity triple: the numeric account `id` (what the guard
/// judges), the display `login` (what it never judges) and the `type`.
fn sender_with_id(id: u64, login: &str, sender_type: &str) -> WebhookEvent {
    event_of(
        "issue_comment",
        serde_json::json!({
            "action": "created",
            "comment": {"body": "an unmarked status note"},
            "sender": {"id": id, "login": login, "type": sender_type},
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": 40},
        }),
    )
}

#[test]
fn admit_skips_the_agents_own_account_by_its_numeric_id() {
    let state = IntakeState::default();
    let mut factory = test_factory();
    factory.loop_guard.agent_account_id = Some(4242);
    // The rename trap (issue #139): the identity is the numeric account
    // id alone. A sender whose display name the trusted list spells -
    // or any other spelling - cannot impersonate the agent, and the
    // agent cannot dodge the gate by renaming.
    let own = sender_with_id(4242, "masoudghanbarii", "User");
    assert_eq!(
        admit(&own, &state, &factory, 0.0),
        Admit::Skip(SkipReason::AgentSelfIdentity)
    );
    // A different numbered account at the same shape queues: the id,
    // not the name, is the identity.
    let human = sender_with_id(7, "masoudghanbarii", "User");
    assert!(matches!(
        admit(&human, &state, &factory, 0.0),
        Admit::Queue(_)
    ));
    // Unconfigured: the self-identity gate is off, nothing rejects.
    assert!(matches!(
        admit(&own, &state, &test_factory(), 0.0),
        Admit::Queue(_)
    ));
}

#[test]
fn admit_skips_the_bot_identities() {
    let state = IntakeState::default();
    let mut factory = test_factory();
    factory.loop_guard.bot_account_ids = vec![111_222];
    // The conservative default (issue #139): a `Bot`-typed sender
    // rejects without a list naming it.
    assert_eq!(
        admit(
            &sender_with_id(9, "spiral-ci", "Bot"),
            &state,
            &factory,
            0.0
        ),
        Admit::Skip(SkipReason::BotIdentity)
    );
    // A listed id rejects whatever the payload says its type is.
    assert_eq!(
        admit(
            &sender_with_id(111_222, "looks-human", "User"),
            &state,
            &factory,
            0.0
        ),
        Admit::Skip(SkipReason::BotIdentity)
    );
    // A human numbered account never rejects on the identity gate.
    assert!(matches!(
        admit(
            &sender_with_id(7, "masoudghanbarii", "User"),
            &state,
            &factory,
            0.0
        ),
        Admit::Queue(_)
    ));
    // `reject_bots = false` unnames the Bot reading: only the list counts.
    factory.loop_guard.reject_bots = false;
    assert!(matches!(
        admit(
            &sender_with_id(9, "masoudghanbarii", "Bot"),
            &state,
            &factory,
            0.0
        ),
        Admit::Queue(_)
    ));
}

#[test]
fn admit_skips_the_per_item_run_count_ceiling() {
    let mut factory = test_factory();
    factory.budgets.cooldown_seconds = 0; // the count is the only bound in this test
    factory.loop_guard.max_runs_per_item = 2;
    let mut state = IntakeState::default();
    for delivery in ["del-c1", "del-c2"] {
        let mut event = issues_opened();
        event.delivery = delivery.into();
        match admit(&event, &state, &factory, 100.0) {
            Admit::Queue(job) => state.record_queued(job, 100.0),
            other => panic!("{delivery} must queue, got {other:?}"),
        }
    }
    // The third enqueues exceeds the ceiling (issue #139): whatever the
    // tempo (the cooldown is off), the count stops a runaway item.
    let mut runaway = issues_opened();
    runaway.delivery = "del-c3".into();
    assert_eq!(
        admit(&runaway, &state, &factory, 100.0),
        Admit::Skip(SkipReason::RunsPerItem)
    );
    // The ceiling is per item: another item fresh.
    let mut other = issues_opened();
    other.delivery = "del-c4".into();
    other.body = Some(serde_json::json!({
        "action": "opened",
        "sender": {"login": "masoudghanbarii"},
        "repository": {"full_name": "masoudghanbarii/spiral"},
        "issue": {"number": 41},
    }));
    assert!(matches!(
        admit(&other, &state, &factory, 100.0),
        Admit::Queue(_)
    ));
}

#[test]
fn the_guard_reasons_map_to_their_skip_verdicts_both_ways() {
    for (reason, skip) in [
        (
            GuardReason::AgentSelfIdentity,
            SkipReason::AgentSelfIdentity,
        ),
        (GuardReason::BotIdentity, SkipReason::BotIdentity),
        (GuardReason::RunsPerItem, SkipReason::RunsPerItem),
    ] {
        assert_eq!(reason.as_skip(), skip);
        assert_eq!(skip.loop_guard_reason(), Some(reason));
    }
    // The guard's verdicts spell themselves for their span attribute.
    assert_eq!(
        GuardReason::AgentSelfIdentity.as_str(),
        "agent_self_identity"
    );
    assert_eq!(GuardReason::BotIdentity.as_str(), "bot_identity");
    assert_eq!(GuardReason::RunsPerItem.as_str(), "runs_per_item");
    // The ordinary gate reasons are none of the guard's business.
    for ordinary in [
        SkipReason::DuplicateDelivery,
        SkipReason::Cooldown,
        SkipReason::HourlyCap,
    ] {
        assert!(ordinary.loop_guard_reason().is_none());
    }
}

#[test]
fn the_count_ledger_is_windowed_and_pruned() {
    let mut state = IntakeState::default();
    let item = issues_opened().item().unwrap();
    let window_s = 3600;
    // Two enqueues inside the window.
    let job = |delivery: &str, now: f64| IntakeJob {
        item: item.clone(),
        event: "issues".into(),
        action: "opened".into(),
        delivery: delivery.into(),
        queued_epoch: now,
        payload: None,
        owner: None,
        force_start: false,
        stage: String::new(),
        step: String::new(),
        model: None,
        runner: Option::None,
    };
    state.record_queued(job("del-w1", 100.0), 100.0);
    state.record_queued(job("del-w2", 200.0), 200.0);
    assert_eq!(state.runs_by_item_in_window(&item, 200.0, window_s), 2);
    // An hour later only the recent count stands.
    assert_eq!(
        state.runs_by_item_in_window(&item, 200.0 + 3600.0, window_s),
        1
    );
    // A stamp ahead of the read is clock skew, never counted.
    assert_eq!(state.runs_by_item_in_window(&item, 150.0, window_s), 1);
    // The prune drops the window's outsiders; the emptied item forgets.
    state.prune_runs_by_item(3801.0, window_s);
    assert_eq!(state.runs_by_item_in_window(&item, 3801.0, window_s), 0);
    assert!(
        state
            .runs_by_item
            .get(&item)
            .is_none_or(|runs| runs.is_empty()),
        "an out-of-window ledger holds no counting seat"
    );
}

#[test]
fn the_loop_guard_rejection_span_names_the_reason_and_the_stable_identity() {
    let event = sender_with_id(4242, "renamed-agent", "User");
    let span =
        loop_guard_rejection_span(&event, GuardReason::AgentSelfIdentity, TS, FACTORY_VERSION);
    assert!(span.validate().is_ok());
    assert_eq!(span.kind, "loop_guard_rejection");
    assert_eq!(
        span.attrs.get("reason"),
        Some(&serde_json::json!("agent_self_identity"))
    );
    assert_eq!(
        span.attrs.get("author_id"),
        Some(&serde_json::json!(4242)),
        "the numeric account id is the author's identity"
    );
    assert_eq!(
        span.attrs.get("author_kind"),
        Some(&serde_json::json!("User"))
    );
    assert_eq!(
        span.origin_ticket.as_deref(),
        Some("masoudghanbarii/spiral#40"),
        "the webhook's attribution still rides the span"
    );
}

#[test]
fn the_unmatched_webhook_span_names_the_provided_sha() {
    let event = event_of(
        "status",
        serde_json::json!({
            "action": "success",
            "sender": {"login": "masoudghanbarii"},
            "sha": "f00d0000",
        }),
    );
    let span = unmatched_webhook_span(&event, "f00d0000", TS, FACTORY_VERSION);
    assert!(span.validate().is_ok());
    assert_eq!(span.kind, "unmatched_webhook");
    assert_eq!(
        span.attrs.get("provided"),
        Some(&serde_json::json!("f00d0000"))
    );
    assert_eq!(span.attrs.get("event"), Some(&serde_json::json!("status")));
}

// ----------------------------------------------- the stage pipeline (issue #200)

/// The entry stage's admission limit (issue #200): a line that declares
/// stages admits against stage 0's live capacity - a full entry stage
/// skips with the same QueueFull spelling - and the job the gate queues
/// carries the entry stage stamp, the `stage`/`step` queue metadata.
#[test]
fn a_staged_line_admits_against_the_entry_stage_capacity() {
    let mut factory = test_factory();
    factory.pipeline.stage_editing = false;
    factory.pipeline.stages = vec![
        spiral_core::stage_pipeline::StageDef {
            key: "review".into(),
            steps: vec!["triage".into()],
            capacity: Some(1),
            auto_advance: false,
        },
        spiral_core::stage_pipeline::StageDef {
            key: "soak".into(),
            steps: Vec::new(),
            capacity: None,
            auto_advance: false,
        },
    ];
    let mut state = IntakeState::default();

    // The first job queues, stamped with the entry stage.
    match admit(&issues_opened(), &state, &factory, 0.0) {
        Admit::Queue(job) => {
            assert_eq!(job.stage, "review", "the entry stage stamps the job");
            assert_eq!(job.step, "", "intake queues the dispatch, not a step");
            state.record_queued(job, 0.0);
        }
        other => panic!("the first staged job queues, got {other:?}"),
    }

    // The entry stage is full (limit 1): the next event skips, even
    // though the GLOBAL queue ceiling (max_pending 2) would still take it.
    let mut second = issues_opened();
    second.delivery = "del-43".into();
    second.body = Some(serde_json::json!({
        "action": "opened",
        "sender": {"login": "masoudghanbarii"},
        "repository": {"full_name": "masoudghanbarii/spiral"},
        "issue": {"number": 43},
    }));
    assert_eq!(
        admit(&second, &state, &factory, 0.0),
        Admit::Skip(SkipReason::QueueFull),
        "the entry stage's own limit decides before the global one"
    );

    // The queued span stamps `attrs.stage` when the job carries one.
    let job = state.queue[0].clone();
    let span = queued_span(&job, TS, FACTORY_VERSION);
    assert_eq!(span.attrs.get("stage"), Some(&serde_json::json!("review")));
    assert!(span.attrs.get("step").is_none(), "never an empty step");
    assert!(span.validate().is_ok());
}

/// The flat queue (no stages) admits exactly as before and the queued
/// span carries NO stage attribute at all - the pre-#200 spelling.
#[test]
fn the_flat_queue_stamps_no_stage_metadata() {
    let state = IntakeState::default();
    let factory = test_factory();
    let job = match admit(&issues_opened(), &state, &factory, 0.0) {
        Admit::Queue(job) => job,
        other => panic!("the flat queue admits, got {other:?}"),
    };
    assert_eq!(job.stage, "");
    let span = queued_span(&job, TS, FACTORY_VERSION);
    assert!(span.attrs.get("stage").is_none());
    assert!(span.attrs.get("step").is_none());
    assert!(span.validate().is_ok());
}

#[test]
fn the_reconnect_phase_follows_the_newest_stream_span() {
    use spiral_core::intake::{stream_loss_span, stream_reconnect_phase};
    let classified = spiral_core::error_classification::classify_transport("curl_exit_18", None);
    // 1970-01-01T00:01:40Z is epoch 100.
    let at = "1970-01-01T00:01:40Z";
    let loss = stream_loss_span("curl_exit_18", &classified, 8, 5, 4, at, "v");
    let spans = [loss];
    let phase = |now: f64| {
        stream_reconnect_phase(&spans, now).map(|p| {
            (
                p["phase"].as_str().unwrap_or_default().to_string(),
                p["remaining_s"].as_u64().unwrap_or(u64::MAX),
            )
        })
    };
    let backing = |s| Some(("backing_off".to_string(), s));
    let connecting = Some(("connecting".to_string(), 0));
    assert_eq!(phase(100.0), backing(8));
    assert_eq!(phase(107.5), backing(1));
    assert_eq!(phase(108.0), connecting);
    assert_eq!(phase(168.0), connecting);
    // Stale, or a clock behind the stamp: nothing is claimed.
    assert_eq!(phase(169.0), None);
    assert_eq!(phase(97.0), backing(8));
    assert_eq!(phase(0.0), None);
    assert_eq!(phase(f64::NAN), None);

    // A later recovery ends the phase; an older loss without the wait
    // (recorded before the ladder) never claims one.
    let later = "1970-01-01T00:01:50Z";
    let recovered = [spans[0].clone(), stream_recovered_span(1.0, later, "v")];
    assert_eq!(stream_reconnect_phase(&recovered, 111.0), None);
    // Within one second, whatever the order the spans are read in: the
    // highest streak wins, and an immediate reconnect's session ends it.
    let lost =
        |retry, streak| stream_loss_span("curl_exit_18", &classified, retry, streak, 0, at, "v");
    let pair = [lost(4, 4), lost(2, 3)];
    assert_eq!(
        stream_reconnect_phase(&pair, 101.0).map(|p| p["retry_in"].as_u64()),
        Some(Some(4))
    );
    let immediate = [lost(0, 1), stream_recovered_span(0.0, at, "v")];
    assert_eq!(stream_reconnect_phase(&immediate, 101.0), None);
    let legacy = [stream_error_span("curl_exit_7", at, "v")];
    assert_eq!(stream_reconnect_phase(&legacy, 101.0), None);
    assert_eq!(stream_reconnect_phase(&[], 101.0), None);
}

#[test]
fn the_supervisor_state_is_the_last_written_one() {
    use spiral_core::intake::{stream_loss_span, stream_state_span, stream_supervisor_state};
    let at = "1970-01-01T00:01:40Z";
    let state = |spans: &[spiral_core::span::Span]| {
        stream_supervisor_state(spans).map(|s| s["state"].as_str().unwrap_or_default().to_string())
    };
    let open = stream_recovered_span(1.0, at, "v");
    let silent = stream_state_span("silent", Some("curl_exit_7"), 120.4, 1, at, "v");
    let replacing = stream_state_span("replacing", None, 121.0, 2, at, "v");
    assert_ne!(silent.id, replacing.id);
    assert_eq!(state(&[]), None);
    assert_eq!(state(std::slice::from_ref(&open)).as_deref(), Some("live"));
    assert_eq!(
        state(&[open, silent, replacing]).as_deref(),
        Some("replacing")
    );

    let refused = spiral_core::error_classification::classify_transport("http_403", None);
    assert_eq!(refused.status, 403);
    let mut loss = stream_loss_span("http_403", &refused, 300, 2, 1, at, "v");
    // A loss leaves the word to the reconnect phase, unless it parked.
    assert_eq!(state(std::slice::from_ref(&loss)), None);
    loss.attrs.insert("parked".into(), serde_json::json!(true));
    assert_eq!(state(&[loss]).as_deref(), Some("parked"));
}
