//! `spiral_store::user_state` - the persistent user-state store's
//! regressions (issue #297): the map survives a restart and follows the
//! identity (two opens of one user read the same map), compare-and-swap
//! refuses a stale token with the current entry (nothing is silently
//! overwritten), a fresh store and a foreign schema behave fail-closed,
//! malformed names and oversized values are refused, the row lock is
//! one `Busy`, and the per-user file names never collide. No test
//! touches the network.

use serde_json::{json, Value};
use spiral_store::user_state::{Entry, UpsertOutcome, UserStateError, UserStateStore};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp home the OS cleans up between runs.
fn temp_home(label: &str) -> std::path::PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-user-state-{label}-{}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// One open store on one fresh home.
fn open(label: &str) -> UserStateStore {
    UserStateStore::open(&temp_home(label)).expect("the store opens")
}

/// Upsert with no CAS token and a now of 1_000.
fn put(store: &UserStateStore, user: &str, ns: &str, key: &str, value: Value) -> UpsertOutcome {
    store
        .upsert(user, ns, key, value, None, 1_000)
        .expect("written")
}

#[test]
fn an_uninitialized_store_is_an_empty_map() {
    let store = open("fresh");
    assert_eq!(
        store.read("who@example.com").expect("the map reads"),
        Vec::<Entry>::new(),
    );
}

#[test]
fn the_map_survives_a_restart_and_follows_the_user() {
    let home = temp_home("restart");
    {
        let store = UserStateStore::open(&home).expect("the store opens");
        put(
            &store,
            "who@example.com",
            "app",
            "onboarding_done",
            json!(true),
        );
    }
    // A fresh open (the next process) reads the same map for the same
    // identity - and nothing at all for another one.
    let store = UserStateStore::open(&home).expect("the store opens");
    assert_eq!(
        store.read("who@example.com").expect("the map reads"),
        vec![Entry {
            namespace: "app".into(),
            key: "onboarding_done".into(),
            value: json!(true),
            ts: 1_000,
        }],
    );
    assert_eq!(
        store.read("other@example.com").expect("the map reads"),
        Vec::<Entry>::new(),
    );
}

#[test]
fn an_upsert_overwrites_and_sorts_the_namespaced_keys() {
    let store = open("overwrite");
    put(&store, "u", "app", "cursor", json!("dark"));
    put(&store, "u", "app", "onboarding_done", json!(true));
    // The same key again: overwriting, not appending (idempotent rows).
    put(&store, "u", "app", "cursor", json!("light"));
    let entries = store.read("u").expect("the map reads");
    assert_eq!(
        entries
            .iter()
            .map(|e| (e.namespace.as_str(), e.key.as_str(), e.value.clone()))
            .collect::<Vec<_>>(),
        vec![
            ("app", "cursor", json!("light")),
            ("app", "onboarding_done", json!(true)),
        ],
        "namespace-and-key sorted",
    );
}

#[test]
fn a_stale_compare_and_swap_token_is_a_conflict_with_the_current_entry() {
    let store = open("cas");
    let written = put(&store, "u", "app", "flag", json!("first"));
    assert_eq!(written, UpsertOutcome::Written { ts: 1_000 });
    // The right token wins.
    let outcome = store
        .upsert("u", "app", "flag", json!("second"), Some(1_000), 2_000)
        .expect("the upsert runs");
    assert_eq!(outcome, UpsertOutcome::Written { ts: 2_000 });
    // A stale token writes nothing and answers the current entry.
    let stale = store
        .upsert("u", "app", "flag", json!("third"), Some(1_000), 3_000)
        .expect("the upsert runs");
    assert_eq!(
        stale,
        UpsertOutcome::Conflict {
            ts: 2_000,
            value: json!("second"),
        }
    );
    assert_eq!(
        store.read("u").expect("the map reads")[0].value,
        json!("second"),
        "the conflict never overwrote the current entry",
    );
    // A token on a key that does not exist yet is also a conflict: the
    // caller believes the key is at some other state, so it must not
    // silently create it.
    let fresh = store
        .upsert("u", "app", "new", json!(1), Some(7), 4_000)
        .expect("the upsert runs");
    assert_eq!(
        fresh,
        UpsertOutcome::Conflict {
            ts: 0,
            value: Value::Null,
        }
    );
}

#[test]
fn a_same_millisecond_second_write_still_advances_the_stamp() {
    // Two upserts landing in the same wall-clock millisecond must not
    // leave the stored moment unchanged: the stamp is a
    // last-modified moment, so it strictly advances (monotonic grace),
    // which keeps every same-millisecond compare-and-swap caller
    // deterministic instead of racing the clock.
    let store = open("same-ms");
    let first = store
        .upsert("u", "app", "flag", json!("first"), None, 5_000)
        .expect("written");
    assert_eq!(first, UpsertOutcome::Written { ts: 5_000 });
    // The second write arrives with the *same* millisecond as the
    // first - and a token matching the stored moment.
    let second = store
        .upsert("u", "app", "flag", json!("second"), Some(5_000), 5_000)
        .expect("written");
    assert_eq!(
        second,
        UpsertOutcome::Written { ts: 5_001 },
        "the stamp advances past a same-millisecond write",
    );
    // A token written against the *old* moment is now stale: the CAS
    // semantics stay exact.
    let stale = store
        .upsert("u", "app", "flag", json!("third"), Some(5_000), 6_000)
        .expect("the upsert runs");
    assert_eq!(
        stale,
        UpsertOutcome::Conflict {
            ts: 5_001,
            value: json!("second"),
        }
    );
}

#[test]
fn two_users_never_share_a_row() {
    let store = open("users");
    put(&store, "a@x.dev", "app", "flag", json!("a"));
    put(&store, "b@x.dev", "app", "flag", json!("b"));
    assert_eq!(
        store.read_namespace("a@x.dev", "app").expect("a's map")[0].value,
        json!("a"),
    );
    assert_eq!(
        store.read_namespace("b@x.dev", "app").expect("b's map")[0].value,
        json!("b"),
    );
}

#[test]
fn the_namespace_filter_narrows_the_read() {
    let store = open("ns");
    put(&store, "u", "app", "flag", json!(true));
    put(&store, "u", "dashboard", "layout", json!("dense"));
    let app = store.read_namespace("u", "app").expect("the map reads");
    assert_eq!(app.len(), 1);
    assert_eq!(app[0].key, "flag");
    assert_eq!(
        store.read_namespace("u", "none").expect("the map reads"),
        Vec::<Entry>::new()
    );
}

#[test]
fn malformed_names_identities_and_oversized_values_are_refused() {
    let store = open("refuse");
    let refused = |err: &UserStateError| matches!(err, UserStateError::Refused(_));
    assert!(refused(
        &store.read("").expect_err("an empty identity is refused")
    ));
    assert!(refused(
        &store
            .upsert("u", "", "flag", json!(true), None, 1)
            .expect_err("an empty namespace is refused")
    ));
    assert!(refused(
        &store
            .upsert("u", "App", "flag", json!(true), None, 1)
            .expect_err("a uppercase namespace is refused")
    ));
    assert!(refused(
        &store
            .upsert("u", "app", "has space", json!(true), None, 1)
            .expect_err("a key with a space is refused")
    ));
    assert!(refused(
        &store
            .upsert("u", "app", "ключ", json!(true), None, 1)
            .expect_err("a non-ASCII key is refused")
    ));
    let big = "x".repeat(9_000);
    assert!(refused(
        &store
            .upsert("u", "app", "flag", json!(big), None, 1)
            .expect_err("an oversized value is refused")
    ));
    // Nothing refused left a row behind.
    assert_eq!(store.read("u").expect("the map reads"), Vec::<Entry>::new());
}

#[test]
fn a_held_row_lock_is_busy_and_a_crash_releases_it() {
    let dir = std::env::temp_dir().join(format!("spiral-user-state-busy-{}", std::process::id()));
    let store = UserStateStore::open_dir(&dir).expect("the store opens");
    // A held lock (a foreign flock on the same file) answers Busy at
    // once - never a blocking wait.
    let holder = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join("lock"))
        .expect("the lock file opens");
    holder.try_lock().expect("the test holds the lock");
    let busy = store.upsert("u", "app", "flag", json!(true), None, 1);
    assert!(matches!(busy, Err(UserStateError::Busy(_))));
    drop(holder);
    // The release (the kernel's drop) lets the next writer through.
    put(&store, "u", "app", "flag", json!(true));
    assert_eq!(
        store.read("u").expect("the map reads")[0].value,
        json!(true)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_foreign_schema_is_fail_closed() {
    let home = temp_home("schema");
    let store = UserStateStore::open(&home).expect("the store opens");
    put(&store, "u", "app", "flag", json!(true));
    let path = home
        .join("user_state")
        .join("users")
        .join(spiral_store::user_state::encoded("u"));
    let body = std::fs::read_to_string(path).expect("the document reads");
    let broken = body.replace("\"schema\":1", "\"schema\":999");
    std::fs::write(
        home.join("user_state")
            .join("users")
            .join(spiral_store::user_state::encoded("u")),
        broken,
    )
    .expect("the document rewrites");
    assert_eq!(
        store.read("u").expect_err("a foreign schema never reads"),
        UserStateError::Schema(999),
    );
}

#[test]
fn a_stored_document_of_another_user_is_refused() {
    let home = temp_home("foreign-user");
    let store = UserStateStore::open(&home).expect("the store opens");
    put(&store, "u", "app", "flag", json!(true));
    let path = home
        .join("user_state")
        .join("users")
        .join(spiral_store::user_state::encoded("u"));
    std::fs::write(path, r#"{"schema":1,"user":"someone-else","entries":[]}"#)
        .expect("the document rewrites");
    assert!(matches!(
        store
            .read("u")
            .expect_err("a foreign user's doc never reads"),
        UserStateError::Refused(_),
    ));
}

#[test]
fn encoded_identities_never_collide_on_file_names() {
    let spelling = spiral_store::user_state::encoded;
    assert_eq!(spelling("who@example.com"), "who_example.com-x40");
    assert_ne!(spelling("a.b"), spelling("a/b"), "`.` and `/` differ");
    assert_ne!(spelling("a b"), spelling("a-b"), "space and dash differ");
    assert_ne!(spelling("a:b"), spelling("a;b"), "different bytes differ");
    // One raw spelling maps to exactly one name, every time.
    assert_eq!(spelling("a/b"), spelling("a/b"));
}
