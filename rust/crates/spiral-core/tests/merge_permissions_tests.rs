//! spiral_core::merge_permissions — the merge step's token-scope gate
//! (issue #246). Pure tests over inline TOML and canned JSON; the
//! committed `factory/factory.toml` is read from the repo root (the
//! same posture `factory_tests.rs` holds).

use spiral_core::factory::{validate, Factory, Invariants, SCHEMA_VERSION};
use spiral_core::merge_permissions::{
    check, permission_check_span, validation_errors, Check, Level, MergeManifest, MergeScopes,
    MissingScope, RequiredScope, TokenPermissions, PERMISSION_CHECK,
};
use spiral_core::span::{ItemRef, Stage};
use std::path::PathBuf;

// ------------------------------------------------------------- levels

#[test]
fn levels_parse_the_installation_spellings() {
    assert_eq!(Level::parse("read"), Some(Level::Read));
    assert_eq!(Level::parse("write"), Some(Level::Write));
    // `admin` carries write (the elevated spelling the API answers).
    assert_eq!(Level::parse("admin"), Some(Level::Write));
    // `none` is the API's "not granted": unreadable as a level.
    assert_eq!(Level::parse("none"), None);
    assert_eq!(Level::parse(""), None);
    assert_eq!(Level::parse("read "), Some(Level::Read));
    // The order the comparison reads: write carries read.
    assert!(Level::Write > Level::Read);
}

// ---------------------------------------------------------- the scopes

#[test]
fn required_scopes_parse_and_display_the_manifest_spelling() {
    let scope = RequiredScope::parse("actions:read").expect("parses");
    assert_eq!(scope.permission, "actions");
    assert_eq!(scope.level, Level::Read);
    assert_eq!(scope.to_string(), "actions:read");
    // Whitespace round the text is trimmed.
    assert_eq!(
        RequiredScope::parse(" contents:write ")
            .expect("parses")
            .level,
        Level::Write
    );
    // The parse errors name the text — the factory check shows the
    // operator the configuration path.
    assert!(RequiredScope::parse("actions").is_err());
    assert!(RequiredScope::parse("actions:").is_err());
    assert!(RequiredScope::parse(":read").is_err());
    assert!(RequiredScope::parse("contents:read:write").is_err());
    assert!(RequiredScope::parse("contents:none").is_err());
    for text in ["actions", "contents:", ":read", "contents:none"] {
        if let Err(e) = RequiredScope::parse(text) {
            assert!(e.contains(text), "{e} names the text");
        }
    }
}

#[test]
fn the_default_manifest_names_the_three_merge_scopes() {
    let scopes = MergeScopes::default_manifest();
    assert_eq!(
        scopes.texts(),
        [
            "actions:read".to_string(),
            "contents:write".to_string(),
            "pull_requests:write".to_string(),
        ]
    );
}

#[test]
fn the_manifest_effective_reads_the_operator_list_and_the_default() {
    // An armed table without `required_scopes` falls back to the
    // shipped default.
    let empty = MergeManifest::default();
    assert_eq!(
        empty.effective().expect("parses").texts(),
        MergeScopes::default_manifest().texts()
    );
    // The operator's list replaces the default whole.
    let manifest = MergeManifest {
        required_scopes: Some(vec!["contents:write".into(), "actions:read".into()]),
    };
    assert_eq!(
        manifest.effective().expect("parses").texts(),
        ["contents:write".to_string(), "actions:read".to_string()]
    );
    // An unparseable list is an error naming the text — the factory
    // check refuses it at load, the run never sees half a manifest.
    let bad = MergeManifest {
        required_scopes: Some(vec!["actions:read".into(), "nope".into()]),
    };
    assert!(
        bad.effective().expect_err("unparseable").contains("nope"),
        "the error names the text"
    );
}

#[test]
fn the_manifest_validation_names_duplication_and_unparseable_scopes() {
    // The absent table has nothing to check.
    assert!(validation_errors(None).is_empty());
    // A duplicated permission is a configuration error.
    let dup = MergeManifest {
        required_scopes: Some(vec!["contents:read".into(), "contents:write".into()]),
    };
    let errors = validation_errors(Some(&dup));
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("contents"), "{errors:?}");
    assert!(errors[0].contains("twice"), "{errors:?}");
    // An unparseable scope names the text.
    let bad = MergeManifest {
        required_scopes: Some(vec!["actions".into()]),
    };
    let errors = validation_errors(Some(&bad));
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("actions"), "{errors:?}");
    // Different permissions are never a duplication.
    let fine = MergeManifest {
        required_scopes: Some(vec![
            "actions:read".into(),
            "contents:write".into(),
            "pull_requests:write".into(),
        ]),
    };
    assert!(validation_errors(Some(&fine)).is_empty());
}

// ----------------------------------------------------------- the token

#[test]
fn token_permissions_parse_the_installation_shapes() {
    // The canonical installation shape: the `permissions` member.
    let answer: serde_json::Value = serde_json::json!({
        "id": 1_234,
        "app_slug": "spiral",
        "permissions": {
            "actions": "read",
            "contents": "write",
            "pull_requests": "write",
        },
    });
    let permissions = TokenPermissions::parse(&answer).expect("parses");
    assert_eq!(permissions.levels.get("actions"), Some(&Level::Read));
    assert_eq!(permissions.levels.get("contents"), Some(&Level::Write));
    assert_eq!(permissions.levels.get("pull_requests"), Some(&Level::Write));
    // A bare permission map answers too (the fakes hand it directly).
    let bare: serde_json::Value = serde_json::json!({ "contents": "read" });
    assert_eq!(
        TokenPermissions::parse(&bare)
            .expect("parses")
            .levels
            .get("contents"),
        Some(&Level::Read)
    );
    // `none` is the API's "not granted": the permission reads absent.
    let none: serde_json::Value =
        serde_json::json!({ "permissions": { "contents": "none", "actions": "read" } });
    let permissions = TokenPermissions::parse(&none).expect("parses");
    assert!(!permissions.levels.contains_key("contents"));
    assert_eq!(permissions.levels.get("actions"), Some(&Level::Read));
    // An empty permissions map parses — the token carries nothing, and
    // the check denies everything (fail closed by construction).
    let nothing: serde_json::Value = serde_json::json!({ "permissions": {} });
    assert_eq!(
        TokenPermissions::parse(&nothing)
            .expect("parses")
            .levels
            .len(),
        0
    );
}

#[test]
fn token_permissions_refuse_the_wrong_shapes() {
    // Not an object at all.
    assert!(TokenPermissions::parse(&serde_json::json!([])).is_err());
    // `permissions` present but not an object.
    assert!(TokenPermissions::parse(&serde_json::json!({"permissions": 3})).is_err());
    // A level that is no level text.
    let bad: serde_json::Value = serde_json::json!({"permissions": {"contents": "yes"}});
    assert!(TokenPermissions::parse(&bad).is_err());
    // A level that is not a string, inside an otherwise bare map.
    let nonstring: serde_json::Value = serde_json::json!({ "contents": 3 });
    assert!(TokenPermissions::parse(&nonstring).is_err());
    // An object with no permissions map and non-string values (the
    // bare-map fallback refuses it).
    assert!(TokenPermissions::parse(&serde_json::json!({"id": 5})).is_err());
}

// ----------------------------------------------------------- the check

#[test]
fn the_check_allows_a_token_that_carries_every_scope() {
    let manifest = MergeScopes::default_manifest();
    let token = TokenPermissions {
        levels: [
            ("actions".to_string(), Level::Read),
            ("contents".to_string(), Level::Write),
            ("pull_requests".to_string(), Level::Write),
        ]
        .into_iter()
        .collect(),
    };
    assert_eq!(check(&manifest, &token), Check::Allow);
    // `admin` carries write: a token that carries the admin spelling
    // on `contents` passes the write requirement through the parse.
    let admin = TokenPermissions::parse(&serde_json::json!({
        "permissions": { "contents": "admin", "actions": "read", "pull_requests": "write" }
    }))
    .expect("the admin spelling parses");
    assert_eq!(admin.levels.get("contents"), Some(&Level::Write));
    assert_eq!(check(&manifest, &admin), Check::Allow);
}

#[test]
fn the_check_denies_missing_and_downgraded_scopes_in_manifest_order() {
    let manifest = MergeScopes::default_manifest();
    // The token carries pull_requests at read (a downgrade of the
    // required write) and no actions at all.
    let token = TokenPermissions {
        levels: [("pull_requests".to_string(), Level::Read)]
            .into_iter()
            .collect(),
    };
    match check(&manifest, &token) {
        Check::Denied { missing } => {
            assert_eq!(missing.len(), 3);
            // In manifest order: actions first.
            assert_eq!(missing[0].permission, "actions");
            assert_eq!(missing[0].required, Level::Read);
            assert_eq!(missing[0].actual, None);
            assert_eq!(missing[1].permission, "contents");
            assert_eq!(missing[1].required, Level::Write);
            assert_eq!(missing[1].actual, None);
            // The third miss is the downgrade: the token carries the
            // permission, not the level.
            assert_eq!(missing[2].permission, "pull_requests");
            assert_eq!(missing[2].required, Level::Write);
            assert_eq!(missing[2].actual, Some(Level::Read));
        }
        other => panic!("denied, got {other:?}"),
    }
    // The write-requires-read comparison: a read token passes a read
    // requirement and fails a write one.
    let write_required = MergeScopes {
        scopes: vec![RequiredScope::parse("contents:write").expect("parses")],
    };
    let read_token = TokenPermissions {
        levels: [("contents".to_string(), Level::Read)]
            .into_iter()
            .collect(),
    };
    assert!(matches!(
        check(&write_required, &read_token),
        Check::Denied { .. }
    ));
    assert!(matches!(
        check(
            &MergeScopes {
                scopes: vec![RequiredScope::parse("contents:read").expect("parses")]
            },
            &read_token
        ),
        Check::Allow
    ));
}

#[test]
fn the_verdict_spells_the_attr_and_the_missing_texts() {
    let denied = Check::Denied {
        missing: vec![MissingScope {
            permission: "contents".into(),
            required: Level::Write,
            actual: None,
        }],
    };
    assert_eq!(denied.verdict(), "deny");
    assert_eq!(denied.missing_texts(), ["contents:write".to_string()]);
    assert_eq!(Check::Allow.verdict(), "allow");
    assert!(Check::Allow.missing_texts().is_empty());
    assert_eq!(
        Check::Unverified {
            reason: "404".into()
        }
        .verdict(),
        "unverified"
    );
}

#[test]
fn the_diagnostic_names_every_missing_scope_and_the_level() {
    let denied = Check::Denied {
        missing: vec![MissingScope {
            permission: "actions".into(),
            required: Level::Read,
            actual: None,
        }],
    };
    let text = denied.diagnostic().expect("a denied check diagnoses");
    assert!(text.contains("`actions`"), "{text}");
    assert!(text.contains("read"), "{text}");
    assert!(text.contains("Merge aborted"), "{text}");
    // An unverified check names the reason.
    let unverified = Check::Unverified {
        reason: "gh exited non-zero: 404".into(),
    };
    let text = unverified
        .diagnostic()
        .expect("an unverified check diagnoses");
    assert!(
        text.contains("unverified") || text.contains("could not be verified"),
        "{text}"
    );
    assert!(text.contains("404"), "{text}");
    // The allow verdict diagnoses nothing.
    assert_eq!(Check::Allow.diagnostic(), None);
}

// ------------------------------------------------------------- the span

#[test]
fn the_permission_check_span_routes_the_merge_stage_verdict() {
    let item: ItemRef = "owner/name#246".parse().expect("owner/repo#issue");
    let manifest = MergeScopes::default_manifest();
    let verdict = Check::Denied {
        missing: vec![MissingScope {
            permission: "actions".into(),
            required: Level::Read,
            actual: None,
        }],
    };
    let span = permission_check_span(
        &item,
        9,
        &verdict,
        &manifest,
        "2026-12-14T00:00:00Z",
        "fac-1",
    );
    assert_eq!(span.kind, PERMISSION_CHECK);
    assert_eq!(span.stage, Stage::Merge);
    assert_eq!(span.item.as_ref(), Some(&item));
    assert_eq!(span.run, Some(9));
    assert_eq!(span.id.len(), 16, "the id is the 16-hex span id");
    assert_eq!(span.attrs.get("verdict"), Some(&serde_json::json!("deny")));
    assert_eq!(
        span.attrs.get("missing"),
        Some(&serde_json::json!(["actions:read"]))
    );
    assert_eq!(
        span.attrs.get("scopes"),
        Some(&serde_json::json!([
            "actions:read",
            "contents:write",
            "pull_requests:write"
        ]))
    );
    // The reason rides only the unverified verdict.
    assert!(!span.attrs.contains_key("reason"), "{span:?}");

    let allow = permission_check_span(
        &item,
        9,
        &Check::Allow,
        &manifest,
        "2026-12-14T00:00:00Z",
        "fac-1",
    );
    assert_eq!(
        allow.attrs.get("verdict"),
        Some(&serde_json::json!("allow"))
    );
    assert_eq!(
        allow.attrs.get("missing"),
        Some(&serde_json::json!([] as [String; 0]))
    );

    let unverified = permission_check_span(
        &item,
        9,
        &Check::Unverified {
            reason: "gh exited non-zero: 404".into(),
        },
        &manifest,
        "2026-12-14T00:00:00Z",
        "fac-1",
    );
    assert_eq!(
        unverified.attrs.get("reason"),
        Some(&serde_json::json!("gh exited non-zero: 404"))
    );
}

// ------------------------------------------------------------- factory

/// A valid factory body with the given `extra` tables appended — the
/// same minimal factory `factory_tests.rs` builds.
fn factory_text(extra: &str) -> String {
    format!(
        "schema = 1\ntrusted_authors = [\"a\"]\n[modes]\nverify = \"on\"\nrelease = \"shadow\"\n\
         rollback = \"shadow\"\nimprove = \"shadow\"\nintake = \"off\"\n[promotion]\nafter = 5\n\
         [budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n[models]\n\
         chain = [\"m1\", \"m2\"]\n[release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n\
         [improve]\nmax_open = 3\ntrial_items = 10\n[frozen]\npaths = [\".github/workflows/**\", \
         \"factory/invariants.toml\"]\n{extra}"
    )
}

const INVARIANTS_OK: &str = "schema = 1\n[ceilings]\nretries_per_item = 5\nrun_minutes = 60\n\
                             runs_per_hour = 10\nimprove_max_open = 5\n[frozen]\npaths = \
                             [\".github/workflows/**\", \"factory/invariants.toml\"]\n";

#[test]
fn the_merge_table_is_an_optional_factory_key() {
    // The table absent: the field is None and the pair validates —
    // existing configurations stay valid unchanged.
    let factory = Factory::parse(&factory_text("")).expect("parses");
    assert!(factory.merge.is_none());
    let invariants = Invariants::parse(INVARIANTS_OK).expect("parses");
    assert!(validate(&factory, &invariants).is_ok());

    // The table present: the operator's list reads whole.
    let factory = Factory::parse(&factory_text(
        "[merge]\nrequired_scopes = [\"contents:write\", \"actions:read\"]\n",
    ))
    .expect("parses");
    let manifest = factory.merge.as_ref().expect("the table rides");
    assert_eq!(
        manifest.effective().expect("parses").texts(),
        ["contents:write".to_string(), "actions:read".to_string()]
    );
    assert!(validate(&factory, &invariants).is_ok());

    // An armed table without `required_scopes` defaults the manifest.
    let factory = Factory::parse(&factory_text("[merge]\n")).expect("parses");
    let manifest = factory.merge.as_ref().expect("the table rides");
    assert_eq!(
        manifest.effective().expect("parses").texts(),
        MergeScopes::default_manifest().texts()
    );
}

#[test]
fn the_factory_check_refuses_an_unparseable_merge_manifest() {
    let factory = Factory::parse(&factory_text("[merge]\nrequired_scopes = [\"nope\"]\n"))
        .expect("the table parses; the scope text is read lazily");
    let invariants = Invariants::parse(INVARIANTS_OK).expect("parses");
    let errors = validate(&factory, &invariants).expect_err("refused");
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("merge.required_scopes"), "{errors:?}");
    assert!(errors[0].contains("nope"), "{errors:?}");

    // A duplicated permission is refused too.
    let factory = Factory::parse(&factory_text(
        "[merge]\nrequired_scopes = [\"contents:read\", \"contents:write\"]\n",
    ))
    .expect("parses");
    let errors = validate(&factory, &Invariants::parse(INVARIANTS_OK).expect("parses"))
        .expect_err("refused");
    assert!(
        errors
            .iter()
            .any(|e| e.contains("contents") && e.contains("twice")),
        "{errors:?}"
    );
}

#[test]
fn the_merge_table_rejects_unknown_keys_and_the_committed_factory_is_inert() {
    // The schema denies unknown keys, as the factory's parse does (the
    // same posture as the factory's own tables).
    assert!(
        Factory::parse(&factory_text("[merge]\nunknown = true\n")).is_err(),
        "an unknown key in [merge] is rejected"
    );

    // The committed factory.toml carries no `[merge]` table: the
    // operator has not armed the gate, the gate runs nowhere.
    let text = std::fs::read_to_string(repo_root().join("factory/factory.toml"))
        .expect("factory/factory.toml exists on the default branch");
    let factory = Factory::parse(&text).expect("the committed factory.toml parses");
    // The schema range (issue #199): the committed definition is not
    // required to carry the newest stamp — only `[switch]` demands it.
    assert!((1..=SCHEMA_VERSION).contains(&factory.schema));
    assert!(
        factory.merge.is_none(),
        "the committed factory has no [merge] table: the gate stays inert"
    );
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}
