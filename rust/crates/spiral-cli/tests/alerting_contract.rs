//! Repeat and escalating alerts for an unanswered question (issue
//! #5169): the watcher's tick against a seeded store. No network: the
//! popup is a spy and the escalation is only queued, never dispatched.

use std::path::{Path, PathBuf};
use std::process::Command;

use spiral_cli::notify::alert_tick;
use spiral_cli::serve::workitems_payload;
use spiral_core::factory::{Factory, Outbox};
use spiral_core::outbox::PairingRecord;
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::notifications::read_events;
use spiral_store::outbox::OutboxStore;
use spiral_store::trace::TraceStore;

type Outcome = Result<(), Box<dyn std::error::Error>>;

const OWNER: &str = "lead@example.com";

fn temp_home(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("spiral-alerting-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// The repository's own definition plus `alerting`, loaded for real.
fn factory(home: &Path, alerting: &str) -> Result<Factory, Box<dyn std::error::Error>> {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let root = home.join("root");
    std::fs::create_dir_all(root.join("factory"))?;
    let base = std::fs::read_to_string(repo.join("factory/factory.toml"))?;
    std::fs::write(
        root.join("factory/factory.toml"),
        format!(
            "{}\n{alerting}",
            base.replacen("[modes]", "[modes]\noutbox = \"shadow\"", 1)
        ),
    )?;
    std::fs::copy(
        repo.join("factory/invariants.toml"),
        root.join("factory/invariants.toml"),
    )?;
    let (factory, _, _) = spiral_store::factory_files::load_factory(&root)
        .map_err(|error| error.errors.join("; "))?;
    Ok(factory)
}

fn section(enabled: bool) -> String {
    format!(
        "[alerting]\nenabled = {enabled}\nrepeat_minutes = 10\nescalate_after = 2\n\
         escalate_to = \"{OWNER}\"\n"
    )
}

/// An item that asked a question at 10:00.
fn ask(home: &Path, number: u64) -> Outcome {
    let store = TraceStore::open(home.to_path_buf())?;
    let item: ItemRef = format!("octo/spiral#{number}").parse()?;
    for (ts, kind, attrs) in [
        ("2026-12-30T09:00:00Z", "run_started", serde_json::json!({})),
        (
            "2026-12-30T10:00:00Z",
            "checkpoint",
            serde_json::json!({"token": format!("cp-{number}"), "question": "Which region?"}),
        ),
    ] {
        store.append(&Span::new(
            span_id("daemon", &format!("{number}:{ts}:{kind}")),
            ts.into(),
            Some(item.clone()),
            Some(1),
            Stage::Run,
            kind,
            "daemon",
            "v",
            attrs.as_object().cloned().unwrap_or_default(),
        ))?;
    }
    Ok(())
}

fn pair_owner(home: &Path) -> Outcome {
    let added = Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["owner", "add", OWNER, "--id", "7", "--name", "Lead"])
        .env("SPIRAL_HOME", home)
        .env("HOME", home)
        .output()?;
    assert!(added.status.success());
    OutboxStore::open(home)?.write_pairings(&[PairingRecord {
        channel_id: "chan-1".into(),
        owner_id: OWNER.into(),
        channel: "feishu".into(),
        destination: "test-destination".into(),
    }])?;
    Ok(())
}

fn quiet(_title: &str, _body: &str) -> bool {
    true
}

fn queued(home: &Path) -> Result<usize, Box<dyn std::error::Error>> {
    Ok(OutboxStore::open(home)?.read_all()?.messages.len())
}

#[test]
fn a_long_wait_repeats_escalates_once_and_survives_a_restart() -> Outcome {
    let home = temp_home("repeat");
    ask(&home, 1)?;
    pair_owner(&home)?;
    let factory = factory(&home, &section(true))?;
    let at = |time: &str| alert_tick(&home, &factory, &format!("2026-12-30T{time}Z"), quiet);

    assert_eq!(at("10:09:00"), 0, "inside the first interval");
    assert_eq!(at("10:10:00"), 1);
    // The tick holds no state, so this is also a restart.
    assert_eq!(at("10:11:00"), 0, "one alert per interval");
    assert_eq!(at("10:20:00"), 1);
    assert_eq!(queued(&home)?, 0, "not past the repeat count yet");
    assert_eq!(at("10:30:00"), 1);
    assert_eq!(at("10:40:00"), 1);
    assert_eq!(queued(&home)?, 1, "one escalation per wait");
    assert_eq!(read_events(&home, 100).len(), 4);

    let rows = workitems_payload(&home.to_string_lossy());
    assert_eq!(rows["items"][0]["wait"]["since"], "2026-12-30T10:00:00Z");
    assert_eq!(rows["items"][0]["wait"]["reason"], "Which region?");
    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}

#[test]
fn a_missed_first_alert_still_reaches_the_escalation_target() -> Outcome {
    let home = temp_home("missed");
    ask(&home, 1)?;
    pair_owner(&home)?;
    let factory = factory(&home, &section(true))?;
    assert_eq!(
        alert_tick(&home, &factory, "2026-12-30T11:00:00Z", quiet),
        1
    );
    assert_eq!(queued(&home)?, 1);
    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}

#[test]
fn escalation_uses_only_the_configured_outbox_channel() -> Outcome {
    let home = temp_home("channel");
    ask(&home, 1)?;
    pair_owner(&home)?;
    let outbox = OutboxStore::open(&home)?;
    let mut pairings = outbox.read_pairings();
    pairings.push(PairingRecord {
        channel_id: "chan-2".into(),
        owner_id: OWNER.into(),
        channel: "telegram".into(),
        destination: "test-destination-2".into(),
    });
    outbox.write_pairings(&pairings)?;
    let mut factory = factory(&home, &section(true))?;
    factory.outbox = Some(Outbox {
        channel: "telegram".into(),
        endpoint: "test-bot".into(),
    });
    alert_tick(&home, &factory, "2026-12-30T11:00:00Z", quiet);
    let messages = outbox.read_all()?.messages;
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].channel_id, "chan-2");
    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}

#[test]
fn a_failed_escalation_waits_for_the_next_interval() -> Outcome {
    let home = temp_home("retry");
    ask(&home, 1)?;
    let factory = factory(&home, &section(true))?;
    let at = |time: &str| alert_tick(&home, &factory, &format!("2026-12-30T{time}Z"), quiet);
    assert_eq!(at("10:30:00"), 1, "no pairing yet");
    pair_owner(&home)?;
    assert_eq!(at("10:31:00"), 0);
    assert_eq!(queued(&home)?, 0, "not retried every tick");
    assert_eq!(at("10:40:00"), 1);
    assert_eq!(queued(&home)?, 1);
    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}

#[test]
fn a_burst_is_capped_per_tick_and_disabled_is_silent() -> Outcome {
    let home = temp_home("burst");
    for number in 1..=7 {
        ask(&home, number)?;
    }
    let now = "2026-12-30T10:10:00Z";
    for off in [String::new(), section(false)] {
        assert_eq!(
            alert_tick(&home, &factory(&home, &off)?, now, quiet),
            0,
            "{off:?}"
        );
    }
    let on = factory(&home, &section(true))?;
    pair_owner(&home)?;
    let late = "2026-12-30T11:00:00Z";
    assert_eq!(alert_tick(&home, &on, late, quiet), 5);
    assert_eq!(queued(&home)?, 5, "escalations share the cap");
    assert_eq!(alert_tick(&home, &on, late, quiet), 2);
    assert_eq!(queued(&home)?, 7);
    assert_eq!(alert_tick(&home, &on, late, quiet), 0);
    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}

#[test]
fn each_limit_is_bounded_on_its_own() -> Outcome {
    let home = temp_home("bounds");
    for (from, to, field) in [
        (
            "repeat_minutes = 10",
            "repeat_minutes = 0",
            "repeat_minutes",
        ),
        (
            "escalate_after = 2",
            "escalate_after = 101",
            "escalate_after",
        ),
        (OWNER, " ", "escalate_to"),
    ] {
        let why = factory(&home, &section(true).replace(from, to))
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default();
        assert!(why.contains(field), "{field}: {why}");
    }
    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}
