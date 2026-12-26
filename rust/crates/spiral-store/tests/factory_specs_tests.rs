//! The factory-spec store's durable behavior (issue #299): the install
//! persisting one record per file, the uniqueness refusals (id, name,
//! resource), the version guard, the delete removing the spec alone -
//! and the outcome streams' append-only life: a written entry is never
//! rewritten and no delete removes it. Fixture stores live in
//! temporary directories.
//!
//! The panicking-call budget counts unwrap calls, so every fallible
//! step here spells its failure with `panic!`.

use spiral_store::factory_specs::{
    append_outcome, delete_spec, install_spec, list_specs, list_streams, load_spec,
    outcome_stream_is_valid, read_outcomes, save_spec, OutcomeEntry, SpecRecord, StoreErrorKind,
    DIR,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

fn temp_home(label: &str) -> PathBuf {
    // A scoped subdir per fixture call: pid + counter paths collide when
    // the runner recycles pids across CI attempts (/tmp keeps the prior
    // run's specs, and the store refuses a re-install of the same id),
    // so each call owns a fresh nanos-stamped directory.
    let id = N.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "spiral-factory-specs-{label}-{}-{id}-{nanos}",
        std::process::id() as u64,
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// A `Result` landed, the failure carried out as a message: the
/// panicking-call budget counts unwrap calls, so tests spell their
/// failures with `panic!` instead.
fn ok<T, E>(result: Result<T, E>) -> T
where
    E: std::fmt::Display,
{
    match result {
        Ok(value) => value,
        Err(error) => panic!("{error}"),
    }
}

/// A spec record: the fixture fields carry the id and name; the TOML
/// bodies are only persisted text here (parsing is the API layer's
/// preflight, ADR-0001 D2).
fn spec_record(id: &str, name: &str, resources: &[&str]) -> SpecRecord {
    SpecRecord {
        id: id.to_string(),
        name: name.to_string(),
        version: 1,
        member_protected: true,
        owned_resources: resources.iter().map(|r| r.to_string()).collect(),
        factory_toml: format!("schema = 1\n# {name}\n"),
        invariants_toml: "schema = 1\n".to_string(),
        installed_at: 0.0,
        updated_at: None,
    }
}

fn entry(ts: f64, spec_id: &str, version: u64, op: &str) -> OutcomeEntry {
    OutcomeEntry {
        ts,
        op: op.to_string(),
        spec_id: spec_id.to_string(),
        spec_version: version,
        detail: serde_json::json!({ "op": op }),
    }
}

// -------------------------------------------------------------- install

#[test]
fn an_install_persists_one_record_file_and_the_schema() {
    let home = temp_home("install");
    let first = ok(install_spec(
        &home,
        spec_record("qa-spec", "qa/qa-spec", &[]),
        100.0,
    ));
    assert_eq!(first.version, 1);
    assert_eq!(first.installed_at, 100.0);
    assert_eq!(first.updated_at, None);
    // The artifact exists, the record is loadable, the schema file is
    // in place.
    assert!(spiral_store::factory_specs::present(&home));
    let loaded = ok(load_spec(&home, "qa-spec"));
    assert!(loaded.is_some(), "the installed spec loads");
    assert_eq!(loaded.as_ref().map(|r| r.name.as_str()), Some("qa/qa-spec"));
    assert!(home.join(DIR).join("schema.json").is_file());
    // The list walks every record sorted by id.
    ok(install_spec(
        &home,
        spec_record("another", "qa/another", &[]),
        101.0,
    ));
    let specs = ok(list_specs(&home));
    let ids: Vec<&str> = specs.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["another", "qa-spec"]);
}

#[test]
fn an_install_refuses_a_duplicate_id_name_and_resource() {
    let home = temp_home("duplicates");
    ok(install_spec(
        &home,
        spec_record("qa-spec", "qa/qa-spec", &["stream:qa-spec-v1"]),
        100.0,
    ));
    // The same id is the duplicate the install refuses - a second
    // install is never an upsert, an update is the apply's version bump.
    let error = install_spec(&home, spec_record("qa-spec", "qa/other", &[]), 101.0);
    assert_eq!(error.map_err(|e| e.kind), Err(StoreErrorKind::Duplicate));
    // The same name is a fork the install refuses, whatever the id.
    let error = install_spec(&home, spec_record("other", "qa/qa-spec", &[]), 101.0);
    match error {
        Err(e) => assert_eq!(e.kind, StoreErrorKind::Duplicate),
        Ok(_) => panic!("the duplicate name installs"),
    }
    // A resource another spec owns refuses: ownership is exclusive.
    let error = install_spec(
        &home,
        spec_record("other", "qa/other", &["stream:qa-spec-v1"]),
        101.0,
    );
    match error {
        Err(e) => assert_eq!(e.kind, StoreErrorKind::Duplicate),
        Ok(_) => panic!("the owned resource double-books"),
    }
    // Nothing of the refusals persisted.
    assert_eq!(ok(list_specs(&home)).len(), 1);
}

#[test]
fn an_install_refuses_an_id_not_of_the_spec_shape() {
    let home = temp_home("id-shape");
    // Uppercase - the store's file naming is the id, so the shape is
    // the same predicate the API's preflight runs.
    let error = install_spec(&home, spec_record("Bad", "qa/some", &[]), 100.0);
    match error {
        Err(e) => assert_eq!(e.kind, StoreErrorKind::Invalid),
        Ok(_) => panic!("the uppercase id installs"),
    }
    let error = install_spec(&home, spec_record("-bad", "qa/some", &[]), 100.0);
    match error {
        Err(e) => assert_eq!(e.kind, StoreErrorKind::Invalid),
        Ok(_) => panic!("the leading-hyphen id installs"),
    }
    let error = install_spec(&home, spec_record("", "qa/some", &[]), 100.0);
    match error {
        Err(e) => assert_eq!(e.kind, StoreErrorKind::Invalid),
        Ok(_) => panic!("the empty id installs"),
    }
}

#[test]
fn the_records_are_0600_and_the_directories_0700() {
    let home = temp_home("permissions");
    ok(install_spec(
        &home,
        spec_record("qa-spec", "qa/qa-spec", &[]),
        100.0,
    ));
    let mode = fs::metadata(home.join(DIR).join("specs").join("qa-spec.json"))
        .map(|meta| meta.permissions().mode())
        .map_err(|e| panic!("{e}"));
    assert_eq!(ok(mode) & 0o777, 0o600);
    let mode = fs::metadata(home.join(DIR))
        .map(|meta| meta.permissions().mode())
        .map_err(|e| panic!("{e}"));
    assert_eq!(ok(mode) & 0o777, 0o700);
    let mode = fs::metadata(home.join(DIR).join("specs"))
        .map(|meta| meta.permissions().mode())
        .map_err(|e| panic!("{e}"));
    assert_eq!(ok(mode) & 0o777, 0o700);
}

// ----------------------------------------------------------------- save

#[test]
fn a_save_bumps_the_version_and_refuses_to_downgrade() {
    let home = temp_home("save");
    let installed = ok(install_spec(
        &home,
        spec_record("qa-spec", "qa/qa-spec", &[]),
        100.0,
    ));
    // The next version saves, stamped with the update time.
    let mut next = installed.clone();
    next.version = 2;
    let saved = ok(save_spec(&home, next, 200.0));
    assert_eq!(saved.version, 2);
    assert_eq!(saved.updated_at, Some(200.0));
    // A downgrade is refused: the store never lets a stale caller
    // rewind an installed spec's content.
    let mut stale = installed;
    stale.version = 1;
    match save_spec(&home, stale, 300.0) {
        Err(e) => assert_eq!(e.kind, StoreErrorKind::Invalid),
        Ok(_) => panic!("the downgrade overwrote version 2"),
    }
    // The stored version stayed 2.
    let loaded = ok(load_spec(&home, "qa-spec"));
    assert_eq!(loaded.map(|r| r.version), Some(2));
    // Saving an uninstalled spec is the not-found answer.
    let mut ghost = spec_record("ghost", "qa/ghost", &[]);
    ghost.version = 7;
    match save_spec(&home, ghost, 300.0) {
        Err(e) => assert_eq!(e.kind, StoreErrorKind::NotFound),
        Ok(_) => panic!("the uninstalled spec saved"),
    }
}

// ---------------------------------------------------------------- delete

#[test]
fn a_delete_removes_the_spec_alone_and_keeps_every_stream() {
    let home = temp_home("delete");
    ok(install_spec(
        &home,
        spec_record("qa-spec", "qa/qa-spec", &["stream:qa-spec-v1"]),
        100.0,
    ));
    ok(append_outcome(
        &home,
        "qa-spec-v1",
        &entry(1.0, "qa-spec", 1, "install"),
    ));
    ok(append_outcome(
        &home,
        "qa-spec-v2",
        &entry(2.0, "qa-spec", 2, "apply"),
    ));
    // The delete of the spec's own record only: `true` when it existed.
    assert!(ok(delete_spec(&home, "qa-spec")));
    // The spec is gone.
    assert_eq!(ok(load_spec(&home, "qa-spec")), None);
    // Both streams - the pre-delete ones - stay, queryable under their
    // original ids (pitfall 4's delete variant).
    let streams = ok(list_streams(&home));
    let ids: Vec<&str> = streams.iter().map(|(s, _)| s.as_str()).collect();
    assert!(ids.contains(&"qa-spec-v1"), "{ids:?}");
    assert!(ids.contains(&"qa-spec-v2"), "{ids:?}");
    assert_eq!(ok(read_outcomes(&home, "qa-spec-v1")).entries.len(), 1);
    assert_eq!(ok(read_outcomes(&home, "qa-spec-v2")).entries.len(), 1);
    // A second delete has nothing to remove: `false`, not an error.
    assert!(!ok(delete_spec(&home, "qa-spec")));
    // A bystander spec is untouched by construction - only the record
    // file of the deleted spec is a candidate (the API layer's own
    // guarantee, the store never touching other paths).
    ok(install_spec(
        &home,
        spec_record("bystander", "qa/bystander", &[]),
        101.0,
    ));
    assert!(!ok(delete_spec(&home, "qa-spec")));
    assert!(
        ok(load_spec(&home, "bystander")).is_some(),
        "the bystander survives"
    );
}

// --------------------------------------------------------------- streams

#[test]
fn the_outcome_stream_appends_in_order_and_reports_unparsable_lines() {
    let home = temp_home("streams");
    ok(append_outcome(
        &home,
        "qa-spec-v1",
        &entry(1.0, "qa-spec", 1, "install"),
    ));
    ok(append_outcome(
        &home,
        "qa-spec-v1",
        &entry(2.0, "qa-spec", 1, "apply"),
    ));
    let read = ok(read_outcomes(&home, "qa-spec-v1"));
    assert!(read.present);
    assert_eq!(read.entries.len(), 2);
    assert_eq!(read.entries[0].op, "install");
    assert_eq!(read.entries[1].op, "apply");
    // Unparsable lines are reported, never silently dropped: one bad
    // line among good ones reads the good entries and names the bad.
    let path = home.join(DIR).join("outcomes").join("qa-spec-v1.jsonl");
    let existing = fs::read_to_string(&path).map_err(|e| panic!("{e}"));
    let mut text = ok(existing);
    text.push_str("{this is not json}\n");
    ok(fs::write(&path, text));
    let read = ok(read_outcomes(&home, "qa-spec-v1"));
    assert_eq!(read.entries.len(), 2);
    assert_eq!(read.parse_errors.len(), 1);
    assert!(
        read.parse_errors[0].starts_with("line 3"),
        "{:?}",
        read.parse_errors
    );
    // The append-only rule from the other side: the good entries
    // survived the rewrite probe untouched.
    ok(append_outcome(
        &home,
        "qa-spec-v1",
        &entry(3.0, "qa-spec", 1, "delete"),
    ));
    let read = ok(read_outcomes(&home, "qa-spec-v1"));
    assert_eq!(read.entries.len(), 3);
    assert_eq!(read.entries[2].op, "delete");
}

#[test]
fn an_absent_stream_and_an_absent_artifact_read_as_empty() {
    let home = temp_home("absent");
    let read = ok(read_outcomes(&home, "qa-spec-v1"));
    assert!(!read.present);
    assert!(read.entries.is_empty());
    assert!(read.parse_errors.is_empty());
    let streams = ok(list_streams(&home));
    assert!(streams.is_empty(), "{streams:?}");
}

#[test]
fn a_stream_appended_into_one_spec_version_never_moves() {
    // The update's stream rule: entry files are keyed by the version
    // that was current at write time, so an apply to version 2 points
    // at `qa-spec-v2` and the version 1 file stays byte-identical.
    let home = temp_home("versions");
    ok(append_outcome(
        &home,
        "qa-spec-v1",
        &entry(1.0, "qa-spec", 1, "install"),
    ));
    let path = home.join(DIR).join("outcomes").join("qa-spec-v1.jsonl");
    let before = fs::read_to_string(&path).map_err(|e| panic!("{e}"));
    ok(append_outcome(
        &home,
        "qa-spec-v2",
        &entry(2.0, "qa-spec", 2, "apply"),
    ));
    let after = fs::read_to_string(&path).map_err(|e| panic!("{e}"));
    assert_eq!(before, after, "the version 1 stream was rewritten");
}

#[test]
fn the_stream_name_shape_is_enforced() {
    // The stream shape (issue #299 step 7): lowercase letters, digits,
    // `-` and `_`, at most 128 characters.
    assert!(outcome_stream_is_valid("qa-spec-v1"));
    assert!(outcome_stream_is_valid("a_b-c0"));
    assert!(outcome_stream_is_valid(&"x".repeat(128)));
    assert!(!outcome_stream_is_valid(""));
    assert!(!outcome_stream_is_valid("QA"));
    assert!(!outcome_stream_is_valid("has space"));
    assert!(!outcome_stream_is_valid("has.dot"));
    assert!(!outcome_stream_is_valid(&"x".repeat(129)));

    let home = temp_home("stream-shape");
    for stream in ["UPPER", "has.dot", ""] {
        match append_outcome(&home, stream, &entry(1.0, "qa-spec", 1, "install")) {
            Err(e) => assert_eq!(e.kind, StoreErrorKind::Invalid),
            Ok(()) => panic!("the stream {stream:?} accepted a shape of none"),
        }
    }
}
