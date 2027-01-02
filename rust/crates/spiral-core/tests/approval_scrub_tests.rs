//! Regression tests for issue #3370 in the pure core: factory
//! `approval_policy` schema, `awaiting-approval` state fold and the
//! streaming credential scrubber's hold-back buffer.

use spiral_core::approval::{evaluate_tool_use, gate_trigger_from_output};
use spiral_core::factory::{ApprovalAction, Factory};
use spiral_core::scrubber::{CredentialScrubber, DEFAULT_REDACTION};
use spiral_core::serde_json::{json, Value};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, ItemState};

const BASE_TOML: &str = r#"
schema = 1
trusted_authors = ["octocat"]
[modes]
verify = "on"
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
[models]
chain = ["m"]
[release]
quiet_minutes = 60
[watch]
minutes = 10
[improve]
max_open = 3
trial_items = 10
[frozen]
paths = ["factory/"]
"#;

fn make_span(item: &ItemRef, n: u64, kind: &str, action: Option<&str>) -> Span {
    let mut attrs = serde_json::Map::new();
    if let Some(a) = action {
        attrs.insert("action".into(), json!(a));
    }
    attrs.insert("reason".into(), json!("approval-denied"));
    Span::new(
        span_id("test-3370", &format!("{kind}-{n}")),
        format!("2027-01-02T00:00:{n:02}Z"),
        Some(item.clone()),
        Some(1),
        Stage::Build,
        kind,
        "daemon",
        "v",
        attrs,
    )
}

#[test]
fn factory_parses_without_and_with_approval_policy() -> Result<(), Box<dyn std::error::Error>> {
    let plain = Factory::parse(BASE_TOML)?;
    assert!(plain.approval_policy.is_empty());
    // Default policy is allow-all, preserving full autonomy.
    assert_eq!(
        evaluate_tool_use(&plain.approval_policy, "rm -rf /").action,
        ApprovalAction::Allow
    );

    let with_rules = format!(
        "{BASE_TOML}\n[[approval_policy]]\npattern = \"rm\\\\s+-rf\"\naction = \"block\"\ntimeout = \"2m\"\n\
         [[approval_policy]]\npattern = \"curl\"\naction = \"warn\"\ntimeout_seconds = 30\n\
         [[approval_policy]]\npattern = \"ls\"\naction = \"allow\"\n"
    );
    let parsed = Factory::parse(&with_rules)?;
    assert_eq!(parsed.approval_policy.len(), 3);
    assert_eq!(parsed.approval_policy[0].action, ApprovalAction::Block);
    assert_eq!(parsed.approval_policy[0].timeout_secs(), Some(120));
    assert_eq!(parsed.approval_policy[1].action, ApprovalAction::Warn);
    assert_eq!(parsed.approval_policy[1].timeout_secs(), Some(30));
    assert_eq!(parsed.approval_policy[2].action, ApprovalAction::Allow);

    // Integer `timeout = 45` and the `[approval_policy] rules = [...]` table
    // spelling are accepted too.
    let int_timeout = format!(
        "{BASE_TOML}\n[[approval_policy]]\npattern = \"DROP TABLE\"\naction = \"block\"\ntimeout = 45\n"
    );
    let p2 = Factory::parse(&int_timeout)?;
    assert_eq!(p2.approval_policy[0].timeout_secs(), Some(45));

    let section = format!(
        "{BASE_TOML}\n[approval_policy]\nrules = [{{ pattern = \"deploy\", action = \"block\" }}]\n"
    );
    let p3 = Factory::parse(&section)?;
    assert_eq!(p3.approval_policy.len(), 1);

    // Unknown rule fields are still rejected.
    let bad = format!(
        "{BASE_TOML}\n[[approval_policy]]\npattern = \"x\"\naction = \"block\"\nbogus = 1\n"
    );
    assert!(Factory::parse(&bad).is_err());

    Ok(())
}

#[test]
fn fold_transitions_awaiting_approval_resume_and_deny() -> Result<(), Box<dyn std::error::Error>> {
    let item = ItemRef::parse("acme/app#7")?;
    let s0 = make_span(&item, 0, "run_started", None);
    assert_eq!(
        fold(std::slice::from_ref(&s0)).state,
        Some(ItemState::Building)
    );

    // Both `kind = "gate-pause"` and `attrs.action = "gate-pause"` fold.
    let pause_kind = make_span(&item, 1, "gate-pause", None);
    let v_pause = fold(&[s0.clone(), pause_kind]);
    assert_eq!(v_pause.state, Some(ItemState::AwaitingApproval));
    assert_eq!(
        spiral_core::serde_json::to_value(ItemState::AwaitingApproval)?,
        Value::String("awaiting-approval".into())
    );

    let pause_attr = make_span(&item, 2, "run_progress", Some("gate-pause"));
    assert_eq!(
        fold(&[s0.clone(), pause_attr]).state,
        Some(ItemState::AwaitingApproval)
    );

    let resume = make_span(&item, 3, "gate-resume", None);
    assert_eq!(
        fold(&[s0.clone(), make_span(&item, 1, "gate-pause", None), resume]).state,
        Some(ItemState::Building)
    );

    let mut deny = make_span(&item, 4, "gate-deny", None);
    deny.attrs.insert("reason".into(), json!("approval-denied"));
    let v_deny = fold(&[s0.clone(), make_span(&item, 1, "gate-pause", None), deny]);
    assert_eq!(v_deny.state, Some(ItemState::Failed));

    let mut lost = make_span(&item, 5, "gate-failed", Some("gate-failed"));
    lost.attrs
        .insert("reason".into(), json!("approval-file-lost"));
    assert_eq!(fold(&[s0, lost]).state, Some(ItemState::Failed));

    Ok(())
}

#[test]
fn gate_trigger_matches_block_rules_and_markers_only() -> Result<(), Box<dyn std::error::Error>> {
    let rules = vec![spiral_core::factory::ApprovalRule {
        pattern: "(?i)DROP\\s+TABLE".into(),
        action: ApprovalAction::Block,
        timeout_seconds: Some(120),
        timeout: None,
    }];
    let ev =
        r#"{"type":"tool_use","tool":"bash","input":{"command":"psql -c 'drop table users'"}}"#;
    let trigger = gate_trigger_from_output(&rules, ev).ok_or("expected gate trigger")?;
    assert_eq!(trigger.timeout_seconds, Some(120));
    assert!(gate_trigger_from_output(&rules, "normal stdout line").is_none());
    assert!(gate_trigger_from_output(&rules, "SPIRAL_APPROVAL_REQUIRED migrate").is_some());
    // A `warn` rule never pauses the run.
    let warn_rules = vec![spiral_core::factory::ApprovalRule {
        pattern: "curl".into(),
        action: ApprovalAction::Warn,
        timeout_seconds: None,
        timeout: None,
    }];
    assert!(gate_trigger_from_output(&warn_rules, &ev_for("curl https://x")).is_none());

    Ok(())
}

fn ev_for(cmd: &str) -> String {
    format!("{{\"type\":\"tool_use\",\"tool\":\"bash\",\"input\":\"{cmd}\"}}")
}

#[test]
fn scrubber_redacts_secret_split_across_two_ten_byte_chunks(
) -> Result<(), Box<dyn std::error::Error>> {
    // 23-char API key; split at byte 10 ("sk-abcdefg" | "hijklmnopq").
    let secret = "sk-abcdefghijklmnopqrstuvwxyz";
    let mut scrubber = CredentialScrubber::with_defaults();
    let c1 = &secret.as_bytes()[..10];
    let c2 = &secret.as_bytes()[10..20];
    let mut out = scrubber.push(c1);
    assert!(
        !String::from_utf8_lossy(&out).contains("sk-abcdefg"),
        "chunk 1 must not flush a partial secret prefix: {:?}",
        String::from_utf8_lossy(&out)
    );
    out.extend(scrubber.push(c2));
    out.extend(scrubber.push(secret.as_bytes().get(20..).unwrap_or(&[])));
    out.extend(scrubber.push(b"\n"));
    out.extend(scrubber.flush());
    let text = String::from_utf8_lossy(&out);
    assert!(
        text.contains(DEFAULT_REDACTION),
        "expected redaction in {text:?}"
    );
    assert!(!text.contains(secret));
    assert!(!text.contains("abcdefg"));

    // Even with a tiny hold-back smaller than the key, the partial-prefix
    // buffer prevents the secret from leaking across chunk boundaries.
    let tiny = CredentialScrubber::new(vec!["sk-[A-Za-z0-9]{20,}"], 8)?;
    let mut tiny = tiny;
    let mut o2 = tiny.push(&secret.as_bytes()[..10]);
    o2.extend(tiny.push(&secret.as_bytes()[10..]));
    o2.extend(tiny.flush());
    let t2 = String::from_utf8_lossy(&o2);
    assert!(t2.contains(DEFAULT_REDACTION), "{t2:?}");
    assert!(!t2.contains(secret) && !t2.contains("hijklmnop"), "{t2:?}");

    Ok(())
}

#[test]
fn scrubber_matches_api_keys_private_keys_and_connection_strings(
) -> Result<(), Box<dyn std::error::Error>> {
    let scrubber = CredentialScrubber::with_defaults();
    let samples = [
        "ghp_1234567890abcdefghijklmnopqrstuvwx",
        "AKIAIOSFODNN7EXAMPLE",
        "-----BEGIN OPENSSH PRIVATE KEY-----\nMIIB",
        "postgres://admin:hunter2hunter2@db.internal:5432/prod",
        "Authorization: Bearer abcdefghijklmnopqrstuvwxyz012345",
        "api_key = \"ABCDEFGHIJKLMNOP1234567890\"",
    ];
    let slack_fixture = ["xoxb", "1234567890", "abcdefghijklmnop"].join("-");
    for s in samples
        .into_iter()
        .map(str::to_string)
        .chain(std::iter::once(slack_fixture))
    {
        let out = scrubber.scrub(&s);
        assert!(
            out.contains(DEFAULT_REDACTION),
            "not redacted: {s} -> {out}"
        );
    }
    // Private key body + END marker are covered by the PEM block rule.
    let pem =
        "-----BEGIN RSA PRIVATE KEY-----\nMIIEabc123\nmore\n-----END RSA PRIVATE KEY-----\nafter";
    let out = scrubber.scrub(pem);
    assert!(out.contains("after"));
    assert!(!out.contains("MIIEabc123"), "{out}");

    Ok(())
}
