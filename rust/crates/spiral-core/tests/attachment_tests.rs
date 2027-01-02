//! Regression tests for per-run attachment isolation (issue #1720),
//! pure core layer: policy parsing, reference resolution, prompt audits,
//! manifest hash chain, span schema, state fold, scorecards and signatures.

use serde_json::json;
use spiral_core::attachment::PromptViolation;
use spiral_core::attachment::{
    attachment_isolation_span, attachment_manifest_span, audit_prompt, check_entry_rel_path,
    parse_reference, prompt_section, resolve_in_manifests, AttachmentError, AttachmentManifest,
    AttachmentManifestEntry, AttachmentPolicy, AttachmentScope, CrossRunGrant,
};
use spiral_core::factory::{Factory, Mode};
use spiral_core::scorecard::{scorecards, Outcome};
use spiral_core::span::{parse_line, to_line, ItemRef, Span, Stage};
use spiral_core::state::{fold, ItemState};

const FACTORY_V: &str = "0123456789ab";

fn item(n: u64) -> ItemRef {
    ItemRef {
        owner: "octo".into(),
        repo: "spiral".into(),
        issue: n,
    }
}

fn policy_on() -> AttachmentPolicy {
    AttachmentPolicy {
        mode: Mode::On,
        allow_shared: false,
    }
}

fn manifest_for(
    run: u64,
    msg: &str,
    sha: &str,
    bytes: u64,
) -> Result<AttachmentManifest, AttachmentError> {
    let mut m = AttachmentManifest::new(FACTORY_V, item(7), run, "abcdef0123456789");
    m.upsert(AttachmentManifestEntry {
        message_id: msg.to_string(),
        source: format!("test:{msg}"),
        sha256: sha.to_string(),
        bytes,
        rel_path: spiral_core::attachment::content_rel_path(&item(7), run, msg)?
            .to_string_lossy()
            .into_owned(),
    })?;
    Ok(m)
}

#[test]
fn factory_attachment_policy_parses_modes_and_target_overrides(
) -> Result<(), Box<dyn std::error::Error>> {
    // Inline table syntax at root (`attachment_policy = { ... }`), and
    // appended `[[target]]` override on a unique repo name.
    let base = include_str!("../../../../factory/factory.toml");
    let with_policy = format!(
        "attachment_policy = {{ mode = \"shadow\", allow_shared = false }}\n{base}\n\
         [[target]]\nrepo = \"octo/unique-1720-repo\"\ndefault_branch = \"master\"\nrelease = \"tag\"\ncd = false\n\
         attachment_policy = {{ mode = \"on\", allow_shared = true }}\n"
    );
    let parsed = Factory::parse(&with_policy)?;
    assert_eq!(parsed.attachment_policy.mode, Mode::Shadow);
    assert!(!parsed.attachment_policy.allow_shared);
    assert_eq!(
        parsed.attachment_policy_for("octo/unique-1720-repo").mode,
        Mode::On
    );
    assert!(
        parsed
            .attachment_policy_for("octo/unique-1720-repo")
            .allow_shared
    );
    assert_eq!(
        parsed.attachment_policy_for("octo/other-unlisted"),
        parsed.attachment_policy
    );

    // Top-level `attachment_policy` is omitted from TOML when default (off).
    let default_factory = Factory::parse(base)?;
    assert_eq!(default_factory.attachment_policy.mode, Mode::Off);
    let exported = default_factory.to_toml()?;
    assert!(!exported.contains("attachment_policy"));
    assert_eq!(
        Factory::parse(&exported)?.attachment_policy,
        default_factory.attachment_policy
    );

    // `[attachment_policy]` table header syntax also parses.
    let table_form = format!("{base}\n[attachment_policy]\nmode = \"on\"\nallow_shared = false\n");
    assert_eq!(
        Factory::parse(&table_form)?.attachment_policy.mode,
        Mode::On
    );

    // Bad mode and unknown key are both refused by serde.
    let bad_mode = with_policy.replacen("mode = \"shadow\"", "mode = \"latest\"", 1);
    assert!(Factory::parse(&bad_mode).is_err());
    let bad_key = format!(
        "attachment_policy = {{ mode = \"on\", allow_shared = false, newest_first = true }}\n{base}"
    );
    assert!(Factory::parse(&bad_key).is_err());

    Ok(())
}

#[test]
fn recency_and_free_form_references_never_resolve() -> Result<(), Box<dyn std::error::Error>> {
    for bad in [
        "the latest attachment",
        "latest",
        "latest-attachment",
        "attachment://latest",
        "../other/content",
        "/abs/path",
        "owner/repo/attachment",
        "two words",
        "",
        ".",
        "..",
    ] {
        assert!(parse_reference(bad).is_err(), "{bad:?} must not parse");
    }

    let current = manifest_for(1, "msg-1", &"a".repeat(64), 3)?;
    let other = manifest_for(2, "msg-foreign", &"b".repeat(64), 3)?;
    let scope = AttachmentScope::new(FACTORY_V, item(7), 1);
    let pol = policy_on();
    assert!(
        resolve_in_manifests(&scope, "the latest attachment", &pol, &current, None, None).is_err()
    );
    assert!(
        resolve_in_manifests(&scope, "msg-foreign", &pol, &current, Some(&other), None).is_err()
    );
    assert!(spiral_core::attachment::resolve_latest(&scope).is_err());

    // Explicit grant still refuses when allow_shared is false.
    let grant = CrossRunGrant {
        factory_version: FACTORY_V.into(),
        item: item(7),
        run: 2,
        message_id: "msg-foreign".into(),
        sha256: "b".repeat(64),
    };
    assert!(resolve_in_manifests(
        &scope,
        "msg-foreign",
        &pol,
        &current,
        Some(&other),
        Some(&grant)
    )
    .is_err());

    // With allow_shared + explicit grant it resolves that exact entry.
    let shared = AttachmentPolicy {
        mode: Mode::On,
        allow_shared: true,
    };
    let resolved = resolve_in_manifests(
        &scope,
        "attachment://msg-foreign",
        &shared,
        &current,
        Some(&other),
        Some(&grant),
    )?;
    assert_eq!(resolved.scope.run, 2);
    assert_eq!(resolved.entry.message_id, "msg-foreign");

    // Tampered grant hash never resolves.
    let bad_grant = CrossRunGrant {
        sha256: "c".repeat(64),
        ..grant
    };
    assert!(resolve_in_manifests(
        &scope,
        "msg-foreign",
        &shared,
        &current,
        Some(&other),
        Some(&bad_grant)
    )
    .is_err());

    Ok(())
}

#[test]
fn manifest_rejects_traversal_and_tampering_and_reuse() -> Result<(), Box<dyn std::error::Error>> {
    let item7 = item(7);
    for bad_path in [
        "../2/msg-1/content",
        "attachments/octo__spiral__7/../2/msg-1/content",
        "/etc/passwd",
        "attachments\\octo__spiral__7\\1\\msg-1\\content",
        "attachments/octo__spiral__7/2/msg-1/content",
        "attachments/octo__spiral__7/1/other/content",
    ] {
        assert!(
            check_entry_rel_path(&item7, 1, "msg-1", bad_path).is_err(),
            "{bad_path}"
        );
        let mut m = manifest_for(1, "ok", &"a".repeat(64), 1)?;
        assert!(m
            .upsert(AttachmentManifestEntry {
                message_id: "msg-1".into(),
                source: "s".into(),
                sha256: "a".repeat(64),
                bytes: 1,
                rel_path: bad_path.into(),
            })
            .is_err());
    }

    let mut m = manifest_for(1, "m1", &"a".repeat(64), 4)?;
    assert!(m.verify(FACTORY_V, &item7, 1).is_ok());
    // Wrong run -> reuse detected.
    assert!(matches!(
        m.verify(FACTORY_V, &item7, 2),
        Err(AttachmentError::ManifestReuse { .. })
    ));
    // Tamper bytes field -> chain mismatch.
    m.entries[0].bytes = 99;
    assert!(matches!(
        m.verify(FACTORY_V, &item7, 1),
        Err(AttachmentError::ManifestReuse { .. })
    ));

    Ok(())
}

#[test]
fn prompt_audit_flags_foreign_ids_and_paths() -> Result<(), Box<dyn std::error::Error>> {
    let current = manifest_for(11, "m-own", &"a".repeat(64), 4)?;
    let scope = AttachmentScope::new(FACTORY_V, item(7), 11);
    let section = prompt_section(&current, |e| e.rel_path.clone());
    assert!(section.contains("attachment://m-own"));
    assert!(audit_prompt(&section, &scope, &current, &policy_on(), &[]).is_empty());

    let foreign_ref = "attachment://m-other-run";
    let prompt = format!("Read {foreign_ref} please");
    let v = audit_prompt(&prompt, &scope, &current, &policy_on(), &[]);
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].reason, "out_of_scope_reference");

    let cross_path = "attachments/octo__spiral__7/12/m-other/content";
    let v2 = audit_prompt(cross_path, &scope, &current, &policy_on(), &[]);
    assert!(v2.iter().any(|x| x.reason == "cross_run_path"));

    let traversal = "attachments/octo__spiral__7/../12/m/content";
    let v3 = audit_prompt(traversal, &scope, &current, &policy_on(), &[]);
    assert!(v3.iter().any(|x| x.reason == "path_traversal"));

    let latest = "attachment://latest";
    let v4 = audit_prompt(latest, &scope, &current, &policy_on(), &[]);
    assert_eq!(v4.len(), 1);
    assert_eq!(v4[0].reason, "invalid_reference");

    Ok(())
}

fn run_started(run: u64) -> Span {
    let mut attrs = serde_json::Map::new();
    attrs.insert("status".into(), json!("building"));
    Span::new(
        format!("{run:016x}"),
        "2027-01-02T03:00:00Z".to_string(),
        Some(item(7)),
        Some(run),
        Stage::Build,
        "run_started",
        "daemon",
        FACTORY_V,
        attrs,
    )
}

#[test]
fn spans_validate_fold_into_state_scorecards_and_signatures(
) -> Result<(), Box<dyn std::error::Error>> {
    let clean = manifest_for(5, "issue-body", &"a".repeat(64), 4)?;
    let manifest_span = attachment_manifest_span(&clean, "wt-5", Mode::On, "2027-01-02T03:01:00Z");
    assert_eq!(manifest_span.factory, FACTORY_V);
    assert_eq!(
        manifest_span
            .attrs
            .get("factory_version")
            .ok_or("factory_version attr")?,
        FACTORY_V
    );
    assert!(manifest_span.validate().is_ok());
    let roundtrip = parse_line(&to_line(&manifest_span))?;
    assert_eq!(roundtrip, manifest_span);

    let fail_span = attachment_isolation_span(
        &item(7),
        5,
        FACTORY_V,
        Mode::On,
        &PromptViolation {
            reason: "foreign_reference".into(),
            reference: "attachment://other".into(),
            detail: "foreign reference".into(),
        },
        "failed",
        "2027-01-02T03:02:00Z",
    );
    assert!(fail_span.validate().is_ok());

    let spans = vec![run_started(5), manifest_span.clone(), fail_span.clone()];
    let view = fold(&spans);
    assert_eq!(view.state, Some(ItemState::Failed));
    assert_eq!(view.run_attachments.len(), 1);
    assert_eq!(view.run_attachments[0].run, 5);
    assert_eq!(view.run_attachments[0].entries[0].message_id, "issue-body");

    let cards = scorecards(&spans);
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].cross_run_attachment_attempts, 1);
    assert_eq!(cards[0].attachment_shadow_attempts, 0);
    assert_eq!(cards[0].outcome, Outcome::Failed);
    assert!(cards[0].classification.is_failure);

    let sig = spiral_core::signatures::signature(&fail_span)
        .ok_or("isolation span has failure signature")?;
    assert!(sig.contains("attachment_isolation"), "{sig}");
    assert!(sig.contains("cross_run_attachment_access"), "{sig}");

    // Parked disposition parks state and scores Parked.
    let park_span = attachment_isolation_span(
        &item(7),
        5,
        FACTORY_V,
        Mode::On,
        &PromptViolation {
            reason: "cross_run_attachment_access".into(),
            reference: "p".into(),
            detail: "parked reason".into(),
        },
        "parked",
        "2027-01-02T03:03:00Z",
    );
    assert_eq!(
        fold(&[run_started(5), park_span.clone()]).state,
        Some(ItemState::Parked)
    );
    let park_cards = scorecards(&[run_started(5), park_span]);
    assert_eq!(park_cards[0].outcome, Outcome::Parked);
    assert_eq!(park_cards[0].cross_run_attachment_attempts, 1);

    // Shadow logs on trail and in a separate scorecard counter, never failing.
    let shadow_span = attachment_isolation_span(
        &item(7),
        5,
        FACTORY_V,
        Mode::Shadow,
        &PromptViolation {
            reason: "cross_run_attachment_access".into(),
            reference: "s".into(),
            detail: "shadow".into(),
        },
        "shadow",
        "2027-01-02T03:04:00Z",
    );
    assert_eq!(
        fold(&[run_started(5), shadow_span.clone()]).state,
        Some(ItemState::Building)
    );
    let shadow_cards = scorecards(&[run_started(5), shadow_span.clone()]);
    assert_eq!(shadow_cards[0].cross_run_attachment_attempts, 0);
    assert_eq!(shadow_cards[0].attachment_shadow_attempts, 1);
    assert_eq!(shadow_cards[0].outcome, Outcome::InFlight);
    assert!(spiral_core::signatures::signature(&shadow_span).is_none());

    Ok(())
}

#[test]
fn two_staged_runs_manifests_timeline_and_scorecards_never_cross(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut m1 = AttachmentManifest::new(FACTORY_V, item(77), 101, "aaaaaaaaaaaaaaaa");
    m1.upsert(AttachmentManifestEntry {
        message_id: "msg-a".into(),
        source: "test:a".into(),
        sha256: spiral_core::attachment::sha256_hex(b"alpha"),
        bytes: 5,
        rel_path: spiral_core::attachment::content_rel_path(&item(77), 101, "msg-a")?
            .to_string_lossy()
            .into_owned(),
    })?;
    let mut m2 = AttachmentManifest::new(FACTORY_V, item(77), 202, "bbbbbbbbbbbbbbbb");
    m2.upsert(AttachmentManifestEntry {
        message_id: "msg-b".into(),
        source: "test:b".into(),
        sha256: spiral_core::attachment::sha256_hex(b"beta"),
        bytes: 4,
        rel_path: spiral_core::attachment::content_rel_path(&item(77), 202, "msg-b")?
            .to_string_lossy()
            .into_owned(),
    })?;

    let start_at = |run: u64, ts: &str, n: u64| -> Span {
        Span::new(
            format!("{n:016x}"),
            ts.to_string(),
            Some(item(77)),
            Some(run),
            Stage::Build,
            "run_started",
            "daemon",
            FACTORY_V,
            serde_json::Map::new(),
        )
    };
    let finish_at = |run: u64, ts: &str, n: u64| -> Span {
        let mut attrs = serde_json::Map::new();
        attrs.insert("status".into(), json!("success"));
        Span::new(
            format!("{n:016x}"),
            ts.to_string(),
            Some(item(77)),
            Some(run),
            Stage::Build,
            "run_finished",
            "runtime",
            FACTORY_V,
            attrs,
        )
    };
    let ms1 = attachment_manifest_span(&m1, "wt-a", Mode::On, "2027-01-02T03:01:00Z");
    let ms2 = attachment_manifest_span(&m2, "wt-b", Mode::On, "2027-01-02T03:11:00Z");
    // Interleaved arrivals from two overlapping staged runs.
    let spans = vec![
        start_at(101, "2027-01-02T03:00:00Z", 101),
        start_at(202, "2027-01-02T03:10:00Z", 202),
        ms1.clone(),
        finish_at(101, "2027-01-02T03:05:00Z", 1001),
        ms2.clone(),
        finish_at(202, "2027-01-02T03:15:00Z", 2002),
    ];
    // Sort by ts like the trace store reader does.
    let mut spans = spans;
    spans.sort_by(|a, b| a.ts.cmp(&b.ts).then(a.id.cmp(&b.id)));

    let view = fold(&spans);
    assert_eq!(view.run_attachments.len(), 2);
    let r101 = view
        .run_attachments
        .iter()
        .find(|m| m.run == 101)
        .ok_or("run 101 manifest")?;
    let r202 = view
        .run_attachments
        .iter()
        .find(|m| m.run == 202)
        .ok_or("run 202 manifest")?;
    assert_eq!(r101.entries.len(), 1);
    assert_eq!(r101.entries[0].message_id, "msg-a");
    assert_eq!(r202.entries.len(), 1);
    assert_eq!(r202.entries[0].message_id, "msg-b");

    let groups = spiral_core::app::timeline(&spans);
    let g101 = groups
        .iter()
        .find(|g| g.run == Some(101))
        .ok_or("timeline group 101")?;
    let g202 = groups
        .iter()
        .find(|g| g.run == Some(202))
        .ok_or("timeline group 202")?;
    assert!(g101.rows.iter().any(|r| r.id == ms1.id));
    assert!(!g101.rows.iter().any(|r| r.id == ms2.id));
    assert!(g202.rows.iter().any(|r| r.id == ms2.id));
    assert!(!g202.rows.iter().any(|r| r.id == ms1.id));
    assert!(groups
        .iter()
        .flat_map(|g| &g.rows)
        .all(|r| r.kind != "attachment_isolation"));

    let cards = scorecards(&spans);
    assert_eq!(cards.len(), 2);
    for card in &cards {
        assert_eq!(card.cross_run_attachment_attempts, 0);
        assert_eq!(card.attachment_shadow_attempts, 0);
        assert!(!card.classification.is_failure);
        assert_eq!(card.factory, FACTORY_V);
    }
    assert!(top_sig_clean(&spans));

    Ok(())
}

fn top_sig_clean(spans: &[Span]) -> bool {
    spiral_core::signatures::top_signatures(spans, 10)
        .iter()
        .all(|s| !s.signature.contains("attachment_isolation"))
}
