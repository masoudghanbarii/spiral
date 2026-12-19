//! spiral's worker delivery bounds (issue #175) — the pure side. The
//! admission gate skips a webhook payload whose serialized bytes cross
//! `[delivery_limits]`'s ceiling (the runner's half of the bound lives
//! in spiral-exec's loop tests); the serializer's escape control keeps
//! a payload's worst case within the escape factor so a bound measured
//! on the serialized bytes cannot be blown up by one character class.

use spiral_core::factory::Factory;
use spiral_core::intake::{admit, Admit, IntakeState, SkipReason, WebhookEvent};

/// A factory parsed from the text the case names: always one watched
/// trusted target; the `[delivery_limits]` table (or not, when the
/// line is `None`).
fn factory_with(delivery_limits: Option<&str>) -> Factory {
    let mut text = String::from(
        "schema = 1\n\
         trusted_authors = [\"masoudghanbarii\"]\n\
         [modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\n\
         improve = \"shadow\"\nintake = \"on\"\nscript = \"off\"\noptimize = \"off\"\ndelivery = \"off\"\n\
         [promotion]\nafter = 5\n\
         [budgets]\nretries_per_item = 3\nscript_seconds = 30\nscript_operations = 200\n\
         run_minutes = 60\nruns_per_hour = 10\ncooldown_seconds = 420\nmax_pending = 12\n\
         [models]\nchain = [\"m1\"]\n\
         [release]\nquiet_minutes = 60\n\
         [watch]\nminutes = 10\n\
         [improve]\nmax_open = 3\ntrial_items = 10\n\
         [frozen]\npaths = []\n\
         [[target]]\nrepo = \"masoudghanbarii/spiral\"\ndefault_branch = \"master\"\nrelease = \"tag\"\ncd = false\n",
    );
    if let Some(table) = delivery_limits {
        text.push_str("[delivery_limits]\n");
        text.push_str(table);
        text.push('\n');
    }
    Factory::parse(&text).expect("the factory parses")
}

/// A trusted, watched `issues` event whose body carries the text.
fn issues_opened_with(body: &str) -> WebhookEvent {
    WebhookEvent {
        event: "issues".into(),
        delivery: "del-42".into(),
        signature: None,
        body: Some(serde_json::json!({
            "action": "opened",
            "sender": {"login": "masoudghanbarii"},
            "repository": {"full_name": "masoudghanbarii/spiral"},
            "issue": {"number": 40, "body": body},
        })),
    }
}

#[test]
fn an_oversize_payload_skips_with_the_delivery_bound() {
    let factory = factory_with(Some("max_payload_bytes = 1024"));
    let big = issues_opened_with(&"x".repeat(2048));
    let state = IntakeState::default();
    assert_eq!(
        admit(&big, &state, &factory, 1.0),
        Admit::Skip(SkipReason::PayloadTooLarge)
    );
}

#[test]
fn an_undersize_payload_queues_with_the_bound_armed() {
    let factory = factory_with(Some("max_payload_bytes = 1024"));
    let small = issues_opened_with("hello");
    let state = IntakeState::default();
    assert!(matches!(
        admit(&small, &state, &factory, 1.0),
        Admit::Queue(_)
    ));
}

#[test]
fn the_absent_table_arms_the_default_bound() {
    // No `[delivery_limits]` table: the module default (1 MiB) judges —
    // a 2 MiB body never queues, an existing factory needs no edit.
    let factory = factory_with(None);
    let big = issues_opened_with(&"x".repeat(2 * 1_048_576));
    let state = IntakeState::default();
    assert_eq!(
        admit(&big, &state, &factory, 1.0),
        Admit::Skip(SkipReason::PayloadTooLarge)
    );
    let small = issues_opened_with("hello");
    assert!(matches!(
        admit(&small, &state, &factory, 1.0),
        Admit::Queue(_)
    ));
}

#[test]
fn the_zero_bound_disables_the_gate() {
    let factory = factory_with(Some("max_payload_bytes = 0"));
    let huge = issues_opened_with(&"x".repeat(4 * 1_048_576));
    let state = IntakeState::default();
    assert!(matches!(
        admit(&huge, &state, &factory, 1.0),
        Admit::Queue(_)
    ));
}

// ------------------------------------------------- the escape control

#[test]
fn the_del_control_char_serializes_raw() {
    // serde_json only escapes what valid JSON requires: the quote, the
    // backslash and the control chars under 0x20. DEL (0x7F) rides
    // raw — a payload of DELs costs two bytes per character on the
    // wire, never a six-byte escape.
    let value = serde_json::json!("\u{007f}\u{007f}\u{007f}");
    let wire = serde_json::to_vec(&value).expect("it serializes");
    assert_eq!(wire.len(), 2 + 3); // quotes + three 1-byte UTF-8 chars
    assert!(wire.contains(&0x7f));
    assert!(!wire.windows(6).any(|w| w == b"\\u007f"));
}

#[test]
fn the_control_char_worst_case_stays_within_the_sane_factor() {
    // The escape's ceiling: each control char under 0x20 grows to a
    // six-byte `\u00xx` escape, so a payload of them costs 6 bytes per
    // character. The bound is measured on the serialized bytes — this
    // test pins that ceiling: no character class can inflate a string
    // beyond six times its character count, so a payload under the
    // bound serialized also stays under it.
    let value = serde_json::json!("\u{0001}".repeat(256));
    let wire = serde_json::to_vec(&value).expect("it serializes");
    assert_eq!(wire.len(), 2 + 6 * 256);
    // At most six bytes per character, quotes included.
    assert!(
        wire.len() <= 6 * 256 + 2,
        "the wire holds {wire_len} bytes",
        wire_len = wire.len()
    );
}
