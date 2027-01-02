//! Secret-store listing, daemon-load validation and trace-store
//! `secret_scope` ingestion/indexing for issue #470.

trait TestMust {
    type Out;
    fn tmust(self) -> Self::Out;
}

impl<T, E: std::fmt::Debug> TestMust for Result<T, E> {
    type Out = T;
    fn tmust(self) -> Self::Out {
        match self {
            Ok(value) => value,
            Err(err) => panic!("expected Ok, got Err: {err:?}"),
        }
    }
}

impl<T> TestMust for Option<T> {
    type Out = T;
    fn tmust(self) -> Self::Out {
        match self {
            Some(value) => value,
            None => panic!("expected Some, got None"),
        }
    }
}

use spiral_core::span::{ItemRef, Span, Stage};
use spiral_store::factory_files::{load_factory, load_factory_for_daemon, LoadErrorKind};
use spiral_store::secrets::{list_secret_names, AclBackend, SecretsDir, SimulatedAclBackend};
use spiral_store::trace::TraceStore;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;

fn write_factory(root: &Path, factory_body: &str) {
    let factory_dir = root.join("factory");
    fs::create_dir_all(&factory_dir).tmust();
    fs::write(
        factory_dir.join("factory.toml"),
        format!(
            "{}\n{factory_body}\n",
            include_str!("../../../../factory/factory.toml")
        ),
    )
    .tmust();
    fs::write(
        factory_dir.join("invariants.toml"),
        include_str!("../../../../factory/invariants.toml"),
    )
    .tmust();
}

#[test]
fn daemon_loader_validates_secret_ids_against_secret_store() {
    let root = tempfile::tempdir().tmust();
    let checkout = root.path().join("checkout");
    let data_root = root.path().join("data");
    fs::create_dir_all(&data_root).tmust();

    let backend: Arc<dyn AclBackend> = Arc::new(SimulatedAclBackend::new());
    let dir = SecretsDir::open_with(&data_root, backend.clone()).tmust();
    dir.write_secret("ci.token", b"ci-value-secret").tmust();
    dir.write_secret("deploy.key", b"deploy-value-secret")
        .tmust();

    // Unknown identifier is rejected at load time with LoadErrorKind::Invalid.
    write_factory(&checkout, "[agent]\nsecrets = [\"missing.secret\"]");
    let err = match load_factory_for_daemon(&checkout, &data_root, backend.clone()) {
        Ok(_) => panic!("unknown secret identifier must be refused"),
        Err(err) => err,
    };
    assert_eq!(err.kind, LoadErrorKind::Invalid);
    assert!(
        err.errors.iter().any(|e| e.contains("missing.secret")),
        "{:?}",
        err.errors
    );

    // Pure `load_factory` also rejects invalid identifier syntax.
    write_factory(&checkout, "[agent]\nsecrets = [\"../bad\"]");
    assert!(load_factory(&checkout).is_err());

    // Known identifiers load and survive the definition::import path with
    // their exact declared values.
    write_factory(
        &checkout,
        "[agent]\nsecrets = [\"ci.token\", \"deploy.key\"]\n\
         [[target]]\nrepo = \"octo/docs\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n\
         agent = { secrets = [\"ci.token\"] }",
    );
    let (loaded, _) = load_factory_for_daemon(&checkout, &data_root, backend).tmust();
    assert_eq!(loaded.factory.secret_scope("octo/docs"), vec!["ci.token"]);
    assert_eq!(
        loaded.factory.secret_scope("octo/unlisted"),
        vec!["ci.token", "deploy.key"]
    );

    // Non-array `secrets` is still treated as credential material and
    // stripped on import (never treated as a scope).
    write_factory(&checkout, "[agent]\nsecrets = \"raw-secret-value\"");
    let loaded = load_factory(&checkout).tmust();
    assert_eq!(loaded.0.agent.secrets, None);
}

#[test]
fn secret_store_lists_identifiers_only_and_trace_indexes_secret_scope() {
    let root = tempfile::tempdir().tmust();
    let data_root = root.path().join("data");
    fs::create_dir_all(&data_root).tmust();
    let dir = SecretsDir::open_with(&data_root, Arc::new(SimulatedAclBackend::new())).tmust();
    for name in ["alpha", "bravo", "charlie"] {
        dir.write_secret(name, format!("value-of-{name}").as_bytes())
            .tmust();
    }
    let expected: BTreeSet<String> = ["alpha", "bravo", "charlie"]
        .into_iter()
        .map(str::to_string)
        .collect();
    assert_eq!(dir.list_secrets(), expected);
    assert_eq!(list_secret_names(&data_root), expected);

    let trace_home = root.path().join("traces-home");
    let store = TraceStore::open(&trace_home).tmust();
    let item: ItemRef = "octo/app#1".parse().tmust();
    let mut s1 = Span::new(
        "1111111111111111".to_string(),
        "2027-01-02T00:00:01Z".to_string(),
        Some(item.clone()),
        Some(11),
        Stage::Build,
        "run_started",
        "daemon",
        "factory",
        serde_json::Map::new(),
    );
    s1.set_secret_scope(&["alpha".to_string(), "bravo".to_string()]);
    let mut s2 = Span::new(
        "2222222222222222".to_string(),
        "2027-01-02T00:01:00Z".to_string(),
        Some(item.clone()),
        Some(12),
        Stage::Build,
        "run_started",
        "daemon",
        "factory",
        serde_json::Map::new(),
    );
    s2.set_secret_scope(&["alpha".to_string()]);
    store.append(&s1).tmust();
    store.append(&s2).tmust();

    // Persisted JSONL carries top-level `secret_scope`, never the values.
    let raw = fs::read_to_string(store.item_file_path(&item)).tmust();
    assert!(
        raw.contains("\"secret_scope\":[\"alpha\",\"bravo\"]"),
        "{raw}"
    );
    assert!(!raw.contains("value-of-alpha"));

    let mut expected_index = BTreeMap::new();
    expected_index.insert("alpha".to_string(), vec![11, 12]);
    expected_index.insert("bravo".to_string(), vec![11]);
    assert_eq!(store.secret_scope_index().tmust(), expected_index);
    assert_eq!(store.reader().secret_scope_index().tmust(), expected_index);
}
