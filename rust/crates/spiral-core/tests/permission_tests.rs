//! Issue #2200 — launch-permission resolution, scrub-then-apply env
//! grants, case-insensitive scrubbing, relay tagging, handshake
//! verification, rollback adoption and fail-closed launch notes.

use serde_json::json;
use spiral_core::factory::{resolve_permission_mode, Mode, PermissionMode};
use spiral_core::permission::{
    apply_grant_env, apply_grant_to_command, build_grant_with_nonce, can_adopt_escalated_relay,
    command_env_snapshot, effective_relay_tag, lookup_env_ci, mode_switch_action,
    parse_launch_notes, parse_launch_notes_value, resolve_job_launch, stamp_span_attestation,
    tag_relay, verify_grant_in_env, verify_kept_process_grant, GrantStyle, LaunchAttestation,
    ModeSwitchAction, RelayTag, GRANT_ENV_FACTORY, GRANT_ENV_FULL_ACCESS, GRANT_ENV_ID,
    GRANT_ENV_MODE, GRANT_ENV_RELAY_TAG, GRANT_ENV_TOKEN,
};
use spiral_core::runner::run_started_span;
use std::process::Command;

const VERSION: &str = "v2027.01.02-abc123";

fn factory_with_intake(mode: Mode) -> Result<spiral_core::factory::Factory, String> {
    let text = include_str!("../../../../factory/factory.toml");
    let mut factory = spiral_core::factory::Factory::parse(text)?;
    factory.modes.intake = mode;
    Ok(factory)
}

// ------------------------------------------------- mode resolution (#2200.1)

#[test]
fn resolution_maps_off_shadow_on_and_per_issue_overrides() -> Result<(), Box<dyn std::error::Error>>
{
    let off = factory_with_intake(Mode::Off)?;
    let shadow = factory_with_intake(Mode::Shadow)?;
    let on = factory_with_intake(Mode::On)?;

    assert_eq!(resolve_permission_mode(&off, None), PermissionMode::Ask);
    assert_eq!(
        resolve_permission_mode(&shadow, None),
        PermissionMode::ReadOnly
    );
    assert_eq!(
        resolve_permission_mode(&on, None),
        PermissionMode::FullAccess
    );

    // Restricted per-issue overrides narrow even a full-access factory.
    for restricted in [
        PermissionMode::Ask,
        PermissionMode::ReadOnly,
        PermissionMode::ToolFree,
        PermissionMode::ModelDiscovery,
    ] {
        assert_eq!(
            resolve_permission_mode(&on, Some(restricted)),
            restricted,
            "restricted override {restricted} must hold on an on factory"
        );
        assert!(!restricted.authorizes_full_access());
    }

    // A full-access per-issue override only lands when the factory itself
    // is `on`; an off/shadow factory fails closed to Ask, never escalates.
    assert_eq!(
        resolve_permission_mode(&on, Some(PermissionMode::FullAccess)),
        PermissionMode::FullAccess
    );
    assert_eq!(
        resolve_permission_mode(&off, Some(PermissionMode::FullAccess)),
        PermissionMode::Ask
    );
    assert_eq!(
        resolve_permission_mode(&shadow, Some(PermissionMode::FullAccess)),
        PermissionMode::Ask
    );
    Ok(())
}

#[test]
fn job_launch_resolves_labels_payload_and_notes_without_escalation(
) -> Result<(), Box<dyn std::error::Error>> {
    let payload = json!({"permission_mode": "read-only"});
    let plan = resolve_job_launch(Mode::On, &[], &payload)?;
    assert_eq!(plan.mode, PermissionMode::ReadOnly);

    let labels = vec![
        "enhancement".to_string(),
        "permission:tool-free".to_string(),
    ];
    let plan = resolve_job_launch(Mode::On, &labels, &json!({}))?;
    assert_eq!(plan.mode, PermissionMode::ToolFree);

    // Label FullAccess on an off factory cannot escalate.
    let labels = vec!["permission:full-access".to_string()];
    let plan = resolve_job_launch(Mode::Off, &labels, &json!({}))?;
    assert_eq!(plan.mode, PermissionMode::Ask);

    // Multiple overrides take the narrower mode, never escalate.
    let labels = vec![
        "permission:full-access".to_string(),
        "permission:model-discovery".to_string(),
    ];
    let plan = resolve_job_launch(Mode::On, &labels, &json!({}))?;
    assert_eq!(plan.mode, PermissionMode::ModelDiscovery);
    Ok(())
}

// --------------------------------------------- scrub-then-apply (#2200.2)

#[test]
fn scrubbing_inherited_env_does_not_delete_the_intended_grant(
) -> Result<(), Box<dyn std::error::Error>> {
    let inherited = vec![
        (GRANT_ENV_MODE.to_string(), "read-only".to_string()),
        (GRANT_ENV_FULL_ACCESS.to_string(), "0".to_string()),
        (GRANT_ENV_ID.to_string(), "stale-grant".to_string()),
        (GRANT_ENV_TOKEN.to_string(), "stale-token".to_string()),
        ("PATH".to_string(), "/usr/bin".to_string()),
    ];
    let grant = build_grant_with_nonce(PermissionMode::FullAccess, VERSION, 7, GrantStyle::Env, 99)
        .ok_or("expected full-access grant")?;

    let env = apply_grant_env(&inherited, Some(&grant));

    // The grant survives scrubbing, with no stale values left behind.
    assert_eq!(lookup_env_ci(&env, GRANT_ENV_MODE), Some("full-access"));
    assert_eq!(lookup_env_ci(&env, GRANT_ENV_FULL_ACCESS), Some("1"));
    assert_eq!(
        lookup_env_ci(&env, GRANT_ENV_ID),
        Some(grant.grant_id.as_str())
    );
    assert_eq!(
        lookup_env_ci(&env, GRANT_ENV_TOKEN),
        Some(grant.handshake_token.as_str())
    );
    assert_eq!(lookup_env_ci(&env, "PATH"), Some("/usr/bin"));
    let mode_count = env
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(GRANT_ENV_MODE))
        .count();
    assert_eq!(mode_count, 1, "exactly one mode key after scrub-then-apply");
    assert!(verify_grant_in_env(&grant, &env));

    // Same on a real Command's explicit env settings.
    let mut cmd = Command::new("echo");
    cmd.env(GRANT_ENV_MODE, "ask")
        .env("permission_mode", "tool-free")
        .env("SPIRAL_MODEL", "alpha");
    apply_grant_to_command(&mut cmd, Some(&grant));
    let snapshot = command_env_snapshot(&cmd);
    assert!(verify_grant_in_env(&grant, &snapshot));
    assert_eq!(lookup_env_ci(&snapshot, "SPIRAL_MODEL"), Some("alpha"));
    assert_eq!(
        snapshot
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(GRANT_ENV_MODE))
            .count(),
        1
    );
    Ok(())
}

// --------------------------------------- case-insensitive scrub (#2200.3)

#[test]
fn windows_cased_ambient_permission_keys_do_not_leak() -> Result<(), Box<dyn std::error::Error>> {
    let inherited = vec![
        (
            "Spiral_Permission_Mode".to_string(),
            "full-access".to_string(),
        ),
        ("sPiRaL_FuLl_AcCeSs".to_string(), "1".to_string()),
        ("OPENCODE_permission".to_string(), "allow".to_string()),
        ("Windows_PERMISSION_Mode".to_string(), "full".to_string()),
        ("spiral_grant_id".to_string(), "forged".to_string()),
        ("SPIRAL_GRANT_TOKEN".to_string(), "forged-token".to_string()),
        ("Normal_Keep_Var".to_string(), "kept".to_string()),
    ];

    // Restricted run: no grant, and every case variant is stripped.
    let env = apply_grant_env(&inherited, None);
    assert_eq!(env.len(), 1);
    assert_eq!(env[0], ("Normal_Keep_Var".to_string(), "kept".to_string()));
    for key in [
        "spiral_permission_mode",
        "SPIRAL_FULL_ACCESS",
        "opencode_permission",
        "Windows_Permission_Mode",
        "SPIRAL_GRANT_ID",
        "SPIRAL_GRANT_TOKEN",
    ] {
        assert_eq!(lookup_env_ci(&env, key), None, "{key} must not leak");
    }

    // Full-access run: ambient variants are replaced by the one canonical grant.
    let grant =
        build_grant_with_nonce(PermissionMode::FullAccess, VERSION, 8, GrantStyle::Env, 100)
            .ok_or("expected full-access grant")?;
    let mut cmd = Command::new("echo");
    cmd.env("sPiRaL_pErMiSsIoN_mOdE", "ask")
        .env("Windows_Full_Access", "true");
    apply_grant_to_command(&mut cmd, Some(&grant));
    let snapshot = command_env_snapshot(&cmd);
    assert!(verify_grant_in_env(&grant, &snapshot));
    let mode_keys: Vec<&(String, String)> = snapshot
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("sPiRaL_pErMiSsIoN_mOdE"))
        .collect();
    assert_eq!(mode_keys.len(), 1);
    assert_eq!(mode_keys[0].1, "full-access");
    assert!(!snapshot
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("Windows_Full_Access")));
    Ok(())
}

// --------------------------------- no grant for restricted modes (#2200.4)

#[test]
fn no_overlay_for_ask_read_only_tool_free_or_model_discovery(
) -> Result<(), Box<dyn std::error::Error>> {
    let polluted = vec![
        (GRANT_ENV_MODE.to_string(), "full-access".to_string()),
        (GRANT_ENV_FULL_ACCESS.to_string(), "1".to_string()),
        ("ambient_permission".to_string(), "yes".to_string()),
    ];
    for mode in [
        PermissionMode::Ask,
        PermissionMode::ReadOnly,
        PermissionMode::ToolFree,
        PermissionMode::ModelDiscovery,
    ] {
        assert!(build_grant_with_nonce(mode, VERSION, 1, GrantStyle::Env, 1).is_none());
        let env = apply_grant_env(&polluted, None);
        assert!(
            env.is_empty(),
            "restricted mode {mode} must apply no overlay"
        );
        let att = LaunchAttestation::for_env(mode, None, &env, VERSION, GrantStyle::Env);
        assert_eq!(att.mode, mode);
        assert_eq!(att.grant_id, None);
        assert!(!att.escalated);
        assert!(!att.verified);
    }
    Ok(())
}

// --------------------------------------- restart semantics (#2200.5a)

#[test]
fn env_grants_restart_on_switch_arg_grants_continue_live() -> Result<(), Box<dyn std::error::Error>>
{
    assert_eq!(
        mode_switch_action(
            GrantStyle::Env,
            PermissionMode::FullAccess,
            PermissionMode::Ask
        ),
        ModeSwitchAction::Restart
    );
    assert_eq!(
        mode_switch_action(
            GrantStyle::Env,
            PermissionMode::Ask,
            PermissionMode::FullAccess
        ),
        ModeSwitchAction::Restart
    );
    assert_eq!(
        mode_switch_action(GrantStyle::Env, PermissionMode::Ask, PermissionMode::Ask),
        ModeSwitchAction::ContinueLive
    );
    assert_eq!(
        mode_switch_action(
            GrantStyle::Arg,
            PermissionMode::FullAccess,
            PermissionMode::ReadOnly
        ),
        ModeSwitchAction::ContinueLive
    );
    Ok(())
}

// --------------------------------- kept process + relay tags (#2200.6)

#[test]
fn kept_process_without_handshake_or_annotation_is_non_escalated(
) -> Result<(), Box<dyn std::error::Error>> {
    let grant = build_grant_with_nonce(
        PermissionMode::FullAccess,
        VERSION,
        11,
        GrantStyle::Env,
        123,
    )
    .ok_or("expected full-access grant")?;
    let relay = RelayTag::for_run(Some(&grant), PermissionMode::FullAccess, VERSION);
    let full_env = apply_grant_env(&[], Some(&grant));

    // Positive control: matching handshake token + annotation verifies.
    let ok = verify_kept_process_grant(Some(&relay), &full_env);
    assert!(ok.escalated && ok.verified);
    assert_eq!(ok.grant_id.as_deref(), Some(grant.grant_id.as_str()));

    // Kept process whose env never received the handshake token: even with
    // a valid escalated relay annotation it is annotated non-escalated.
    let kept_without_token: Vec<(String, String)> = full_env
        .iter()
        .filter(|(k, _)| !k.eq_ignore_ascii_case(GRANT_ENV_TOKEN))
        .cloned()
        .collect();
    let bad = verify_kept_process_grant(Some(&relay), &kept_without_token);
    assert!(!bad.escalated);
    assert_eq!(bad.grant_id, None);
    assert!(!bad.verified);

    // Wrong handshake token also fails closed.
    let mut wrong_env = full_env.clone();
    for (k, v) in &mut wrong_env {
        if k == GRANT_ENV_TOKEN {
            *v = "hs-forged".to_string();
        }
    }
    assert!(!verify_kept_process_grant(Some(&relay), &wrong_env).escalated);

    // An unannotated relay defaults to non-escalated even if its env has tokens.
    assert!(!verify_kept_process_grant(None, &full_env).escalated);
    assert!(!effective_relay_tag(None, VERSION).is_escalated());
    assert_eq!(
        effective_relay_tag(None, VERSION).tag_string(),
        RelayTag::non_escalated(PermissionMode::Ask, VERSION).tag_string()
    );
    Ok(())
}

#[test]
fn ask_relays_and_full_access_relays_have_distinct_tags() -> Result<(), Box<dyn std::error::Error>>
{
    let grant = build_grant_with_nonce(
        PermissionMode::FullAccess,
        VERSION,
        12,
        GrantStyle::Env,
        124,
    )
    .ok_or("expected full-access grant")?;
    let fa_tag = tag_relay(Some(&grant), PermissionMode::FullAccess, VERSION);
    let ask_tag = tag_relay(None, PermissionMode::Ask, VERSION);
    assert_ne!(fa_tag, ask_tag);
    assert!(fa_tag.starts_with("relay/fa/"));
    assert!(ask_tag.starts_with("relay/ask/"));
    assert!(!RelayTag::non_escalated(PermissionMode::Ask, VERSION).is_escalated());
    Ok(())
}

// ------------------------------------------ rollback adoption (#2200.7)

#[test]
fn rollback_cannot_reuse_newer_version_or_ask_mode_relays() -> Result<(), Box<dyn std::error::Error>>
{
    let grant_v2 = build_grant_with_nonce(
        PermissionMode::FullAccess,
        "v2-newer",
        21,
        GrantStyle::Env,
        125,
    )
    .ok_or("expected full-access grant")?;
    let newer_tag = RelayTag::for_run(Some(&grant_v2), PermissionMode::FullAccess, "v2-newer");
    let grant_v1 = build_grant_with_nonce(
        PermissionMode::FullAccess,
        "v1-older",
        21,
        GrantStyle::Env,
        126,
    )
    .ok_or("expected full-access grant")?;
    let older_tag = RelayTag::for_run(Some(&grant_v1), PermissionMode::FullAccess, "v1-older");
    let ask_tag = RelayTag::non_escalated(PermissionMode::Ask, "v2-newer");

    assert!(can_adopt_escalated_relay(Some(&older_tag), "v1-older"));
    assert!(!can_adopt_escalated_relay(Some(&newer_tag), "v1-older"));
    assert!(!can_adopt_escalated_relay(Some(&ask_tag), "v1-older"));
    assert!(!can_adopt_escalated_relay(None, "v1-older"));
    Ok(())
}

// -------------------------------------------- fail-closed notes (#2200.8)

#[test]
fn unknown_or_malformed_launch_notes_fail_closed() -> Result<(), Box<dyn std::error::Error>> {
    for notes in [
        vec!["unknown-flag".to_string()],
        vec!["mode=bogus".to_string()],
        vec!["grant:".to_string()],
        vec!["".to_string()],
        vec!["full-access".to_string()],
        vec!["grant-style=magic".to_string()],
        vec!["mode=full-access".to_string(), "surprise".to_string()],
    ] {
        assert!(parse_launch_notes(&notes).is_err(), "must reject {notes:?}");
        let plan = resolve_job_launch(Mode::On, &[], &json!({"launch_notes": notes}));
        assert!(plan.is_err(), "job launch must fail closed on {notes:?}");
    }

    assert!(parse_launch_notes_value(Some(&json!("not-an-array"))).is_err());
    assert!(parse_launch_notes_value(Some(&json!(["ok", 7]))).is_err());
    assert!(parse_launch_notes_value(Some(&json!({"note": "x"}))).is_err());

    assert!(resolve_job_launch(Mode::On, &[], &json!({"permission_mode": "root"})).is_err());
    assert!(resolve_job_launch(Mode::On, &[], &json!({"permission_mode": 42})).is_err());
    assert!(resolve_job_launch(Mode::On, &["permission:superuser".into()], &json!({})).is_err());
    Ok(())
}

// ------------------------------------------------ span recording

#[test]
fn spans_record_mode_grant_and_relay_alongside_factory_version(
) -> Result<(), Box<dyn std::error::Error>> {
    let item: spiral_core::span::ItemRef =
        "owner/repo#2200".parse().map_err(|e| format!("{e:?}"))?;
    let mut span = run_started_span(
        &item,
        42,
        "issues",
        "labeled",
        &["model-a".to_string()],
        "run.log",
        "2027-01-02T00:00:00Z",
        VERSION,
        None,
        None,
        None,
        None,
        None,
    );
    let grant = build_grant_with_nonce(
        PermissionMode::FullAccess,
        VERSION,
        42,
        GrantStyle::Env,
        999,
    )
    .ok_or("expected full-access grant")?;
    let env = apply_grant_env(&[], Some(&grant));
    let att = LaunchAttestation::for_env(
        PermissionMode::FullAccess,
        Some(&grant),
        &env,
        VERSION,
        GrantStyle::Env,
    );
    stamp_span_attestation(&mut span, &att);

    assert_eq!(span.factory, VERSION);
    assert_eq!(span.attrs["permission_mode"], json!("full-access"));
    assert_eq!(span.attrs["grant_id"], json!(grant.grant_id));
    assert_eq!(span.attrs["relay_tag"], json!(att.relay_tag));
    assert_eq!(span.attrs["escalated"], json!(true));

    // Restricted span: grant id is explicit null, mode recorded.
    let mut restricted = run_started_span(
        &item,
        43,
        "issues",
        "labeled",
        &[],
        "run2.log",
        "2027-01-02T00:01:00Z",
        VERSION,
        None,
        None,
        None,
        None,
        None,
    );
    let att = LaunchAttestation::unescalated(PermissionMode::ReadOnly, VERSION, GrantStyle::Env);
    stamp_span_attestation(&mut restricted, &att);
    assert_eq!(restricted.factory, VERSION);
    assert_eq!(restricted.attrs["permission_mode"], json!("read-only"));
    assert!(restricted.attrs["grant_id"].is_null());
    assert!(restricted.attrs["relay_tag"]
        .as_str()
        .ok_or("expected string")?
        .starts_with("relay/"));
    Ok(())
}

#[test]
fn full_access_grant_env_carries_relay_and_factory_keys() -> Result<(), Box<dyn std::error::Error>>
{
    let grant = build_grant_with_nonce(PermissionMode::FullAccess, VERSION, 5, GrantStyle::Env, 77)
        .ok_or("expected full-access grant")?;
    let env = apply_grant_env(&[], Some(&grant));
    assert_eq!(lookup_env_ci(&env, GRANT_ENV_FACTORY), Some(VERSION));
    assert_eq!(
        lookup_env_ci(&env, GRANT_ENV_RELAY_TAG),
        Some(format!("relay/fa/{VERSION}/{}", grant.grant_id).as_str())
    );
    Ok(())
}
