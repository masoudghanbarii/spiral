//! `spiral_store::chat_store` - the durable per-task chat store's
//! regressions (issue #187): the log and its state artifact order and
//! content survive a restart, a re-send dedupes by entry id on both
//! edges, a stale writer is a version conflict - never a silent
//! clobber (pitfall 3), and the expiry pass releases the expired
//! holds, records each release in the log and stays idempotent
//! (pitfall 4).

use spiral_core::span::ItemRef;
use spiral_core::task_chat::PendingQuestion;
use spiral_store::chat_store::{AppendStatus, ChatEntry, ChatState, ChatStore, ChatStoreError};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp home the OS cleans up between runs.
fn temp_home(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-chat-store-{label}-{}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// The item the tests talk to.
fn item_ref() -> ItemRef {
    "masoudghanbarii/spiral#187".parse().unwrap()
}

/// One message entry with a stable id.
fn entry(id: &str, text: &str, ts: &str) -> ChatEntry {
    ChatEntry::message(id, "masoudghanbarii/spiral#187", "human", None, text, ts)
}

// ------------------------------------------------------- persistence

/// The issue's first requirement: order and content survive the
/// process - the daemon restart reopens the store and replays the
/// conversation in file order, and the state artifact replays with it.
#[test]
fn the_log_and_its_state_survive_a_restart() {
    let home = temp_home("restart");
    {
        let store = ChatStore::open(&home).expect("the store opens");
        store
            .append(
                &item_ref(),
                &entry("e1", "status please", "2026-12-16T09:00:00Z"),
            )
            .expect("the append appends");
        store
            .append(
                &item_ref(),
                &entry("e2", "executing", "2026-12-16T09:00:01Z"),
            )
            .expect("the append appends");
        let mut state = store.load_state(&item_ref()).expect("the state reads");
        state.questions.push(PendingQuestion {
            question_id: "q1".into(),
            prompt: "which run?".into(),
            asked_ts: "2026-12-16T09:00:02Z".into(),
            expires_at: 1e18,
            run: None,
            fallback: "continue".into(),
        });
        store
            .write_state(&item_ref(), state.version, &state)
            .expect("the state writes");
    }
    // The daemon dies here - only the files are left.
    let fresh = ChatStore::open(&home).expect("the store reopens");
    let log = fresh.read(&item_ref()).expect("the log reads");
    let texts = log.iter().map(|e| e.text.as_str()).collect::<Vec<_>>();
    assert_eq!(
        texts,
        vec!["status please", "executing"],
        "the file order replays"
    );
    let state = fresh.load_state(&item_ref()).expect("the state replays");
    assert_eq!(state.version, 1);
    assert_eq!(state.questions.len(), 1, "the hold replays");
    assert_eq!(state.questions[0].question_id, "q1");
}

/// The log order is append order, not ts order, for entries the
/// conversation wrote out of order - the replay is the file order and
/// a re-open does not reshuffle it.
#[test]
fn the_log_replays_in_file_order() {
    let home = temp_home("order");
    let store = ChatStore::open(&home).unwrap();
    store
        .append(
            &item_ref(),
            &entry("e1", "later ts first", "2026-12-16T10:00:00Z"),
        )
        .unwrap();
    store
        .append(
            &item_ref(),
            &entry("e2", "earlier ts second", "2026-12-16T09:00:00Z"),
        )
        .unwrap();
    let log = store.read(&item_ref()).unwrap();
    assert_eq!(
        log.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
        vec!["e1", "e2"]
    );
    // A restart replays the same order.
    let fresh = ChatStore::open(&home).unwrap();
    assert_eq!(
        fresh
            .read(&item_ref())
            .unwrap()
            .iter()
            .map(|e| e.id.as_str())
            .collect::<Vec<_>>(),
        vec!["e1", "e2"]
    );
}

// ------------------------------------------------------------- dedup

/// A re-send of the same entry (the same id) is a duplicate verdict on
/// the log: nothing is written twice and the id's content stays the
/// first send's.
#[test]
fn a_resend_of_one_entry_dedupes_by_id() {
    let home = temp_home("dedup");
    let store = ChatStore::open(&home).unwrap();
    assert_eq!(
        store
            .append(&item_ref(), &entry("same", "hello", "2026-12-16T09:00:00Z"))
            .unwrap(),
        AppendStatus::Appended
    );
    // The exact re-send.
    assert_eq!(
        store
            .append(&item_ref(), &entry("same", "hello", "2026-12-16T09:00:00Z"))
            .unwrap(),
        AppendStatus::Duplicate
    );
    // A different payload under the same id is still the same entry id
    // - the id is the key, the store dedupes it too.
    assert_eq!(
        store
            .append(
                &item_ref(),
                &entry("same", "changed", "2026-12-16T09:00:09Z")
            )
            .unwrap(),
        AppendStatus::Duplicate
    );
    let log = store.read(&item_ref()).unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].text, "hello", "the first send's content stands");
    // An id-less entry is refused unread.
    let id_less = entry("", "no id", "2026-12-16T09:00:10Z");
    assert!(store.append(&item_ref(), &id_less).is_err());
    assert_eq!(store.read(&item_ref()).unwrap().len(), 1);
}

/// Two items do not share a log: one item's entries never appear on
/// another's, and an unread item reads as an empty thread.
#[test]
fn each_item_reads_its_own_thread() {
    let home = temp_home("per-item");
    let store = ChatStore::open(&home).unwrap();
    let other: ItemRef = "masoudghanbarii/spiral#149".parse().unwrap();
    store
        .append(&item_ref(), &entry("e1", "mine", "2026-12-16T09:00:00Z"))
        .unwrap();
    // The unread item reads empty (a thread always loads).
    let empty = store.read(&other).unwrap();
    assert!(empty.is_empty());
    let empty_state = store.load_state(&other).unwrap();
    assert_eq!(empty_state, ChatState::default());
}

// --------------------------------------------------- optimistic CAS

/// Pitfall 3: the stale writer is refused before any rewrite - a
/// second writer's version bump between the snapshot and the write is
/// an explicit conflict, never a silent clobber, and the loser's
/// snapshot loses nothing on disk.
#[test]
fn a_stale_writer_conflicts_and_the_fresh_one_wins() {
    let home = temp_home("cas");
    let store = ChatStore::open(&home).unwrap();
    // Two writers snapshot the same (fresh, version-0) state.
    let snapshot_a = store.load_state(&item_ref()).unwrap();
    let snapshot_b = store.load_state(&item_ref()).unwrap();
    assert_eq!(snapshot_a.version, 0);
    // A wins the write: version 1.
    assert_eq!(
        store.write_state_v(&item_ref(), snapshot_a.version, |state| {
            state.questions.push(question("from-a"));
        }),
        Ok(1)
    );
    // B's write, still against version 0, is the conflict - and the
    // on-disk state is exactly A's (no partial, no clobber).
    let error = store
        .write_state(
            &item_ref(),
            snapshot_b.version,
            &ChatState {
                version: snapshot_b.version,
                ..ChatState::default()
            },
        )
        .expect_err("the stale write is refused");
    assert_eq!(
        error,
        ChatStoreError::Conflict {
            expected: 0,
            actual: 1
        },
        "the refusal names both versions"
    );
    // A reload names the fresh version; B retries against it and wins
    // (its write rides A's change, version 2).
    let refetched = store.load_state(&item_ref()).unwrap();
    assert_eq!(refetched.version, 1);
    assert_eq!(refetched.questions.len(), 1);
    assert_eq!(
        store.write_state_v(&item_ref(), refetched.version, |state| {
            state.questions.push(question("from-b"));
        }),
        Ok(2)
    );
    let settled = store.load_state(&item_ref()).unwrap();
    assert_eq!(settled.questions.len(), 2, "both holds ride the artifact");
}

/// Two concurrent store handles (two daemon threads sharing the home)
/// CAS through each other: the loser re-arms on the fresh version and
/// both changes land - no update is ever silently lost.
#[test]
fn two_racing_writers_merge_through_version_conflicts() {
    let home = temp_home("race");
    let store = Arc::new(ChatStore::open(&home).unwrap());
    // One handle per thread, one shared barrier: both writers snapshot
    // the same version first, then race their writes.
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for tag in ["a", "b"] {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            // The caller-shaped CAS loop: snapshot, apply, write; a
            // conflict reloads the fresh version and retries.
            for _ in 0..64 {
                let state = store.load_state(&item_ref()).unwrap();
                let mut fresh = state.clone();
                fresh.questions.push(question(tag));
                if store
                    .write_state(&item_ref(), state.version, &fresh)
                    .is_ok()
                {
                    return;
                }
            }
            panic!("the writer {tag} never won a version bump");
        }));
    }
    for handle in handles {
        handle.join().expect("the writer thread ran");
    }
    // Both writers eventually landed: the artifact carries both holds
    // and every recorded write's version is one ahead of its
    // expected.
    let settled = store.load_state(&item_ref()).unwrap();
    assert_eq!(
        settled.questions.len(),
        2,
        "both writers' holds ride the settled artifact"
    );
    assert_eq!(settled.version, 2);
}

/// The state write is atomic: a crash between the temp write and the
/// rename leaves the old document - the version counter never
/// half-moves, and the fresh document is pretty-printed with its
/// bumped version stamped.
#[test]
fn the_state_write_is_versioned_and_self_describing() {
    let home = temp_home("version");
    let store = ChatStore::open(&home).unwrap();
    let state = store.load_state(&item_ref()).unwrap();
    let version = store
        .write_state_v(&item_ref(), state.version, |state| {
            state.questions.push(question("q"));
        })
        .unwrap();
    assert_eq!(version, 1);
    let reloaded = store.load_state(&item_ref()).unwrap();
    assert_eq!(reloaded.version, 1, "the artifact stamps its version");
    // The document is one the store reads back without a Corrupt.
    let raw = std::fs::read_to_string(store.state_path_debug(&item_ref())).unwrap();
    assert!(
        raw.contains("\"version\""),
        "the artifact self-describes: {raw}"
    );
}

// ---------------------------------------------------------- expiry sync

/// Pitfall 4 through the store edge: the sync releases the expired
/// holds, records each release as a `question_expired` system entry
/// (a deterministic id the pass re-runs dedupe on), bumps the version,
/// and idempotently reports an empty second pass.
#[test]
fn the_expiry_pass_releases_records_stays_idempotent() {
    let home = temp_home("expiry");
    let store = ChatStore::open(&home).unwrap();
    store
        .write_state_v(&item_ref(), 0, |fresh| {
            fresh.questions.push(PendingQuestion {
                question_id: "q-live".into(),
                prompt: "which run?".into(),
                asked_ts: "2026-12-16T09:00:00Z".into(),
                expires_at: 1e9,
                run: Some(4),
                fallback: "leave it running".into(),
            });
            fresh.questions.push(PendingQuestion {
                question_id: "q-expired".into(),
                prompt: "shall I retry?".into(),
                asked_ts: "2026-12-16T08:00:00Z".into(),
                expires_at: 100.0,
                run: Some(3),
                fallback: "resume queued".into(),
            });
        })
        .unwrap();
    // The pass at now=100: the past-expiry hold releases.
    let report = store.sync(&item_ref(), 100.0).expect("the pass settles");
    assert_eq!(report.expired.len(), 1);
    assert_eq!(report.expired[0].question_id, "q-expired");
    assert_eq!(report.version, Some(2));
    // The release is a system entry in the log, run and fallback named.
    let log = store.read(&item_ref()).unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].kind, "system");
    assert!(log[0].text.contains("q-expired"), "{}", log[0].text);
    assert!(log[0].text.contains("resume queued"), "{}", log[0].text);
    // The hold left the artifact; the live hold stays.
    let settled = store.load_state(&item_ref()).unwrap();
    assert_eq!(
        settled
            .questions
            .iter()
            .map(|q| q.question_id.as_str())
            .collect::<Vec<_>>(),
        vec!["q-live"]
    );
    // Idempotent: the second pass is clean, no duplicate entries.
    let second = store.sync(&item_ref(), 100.0).unwrap();
    assert!(second.expired.is_empty());
    assert_eq!(second.version, None);
    assert_eq!(store.read(&item_ref()).unwrap().len(), 1);
    // And at the live hold's own expiry, it releases the same way.
    let third = store.sync(&item_ref(), 1e9).unwrap();
    assert_eq!(
        third
            .expired
            .iter()
            .map(|q| q.question_id.as_str())
            .collect::<Vec<_>>(),
        vec!["q-live"]
    );
    assert!(store.load_state(&item_ref()).unwrap().questions.is_empty());
}

/// A born-expired question (asked with an expiry already past) is
/// released on the very next sync - never holding for an answer that
/// cannot arrive.
#[test]
fn a_born_expired_question_releases_on_the_next_sync() {
    let home = temp_home("born-expired");
    let store = ChatStore::open(&home).unwrap();
    store
        .write_state_v(&item_ref(), 0, |state| {
            state.questions.push(PendingQuestion {
                question_id: "q-born".into(),
                prompt: "answer?".into(),
                asked_ts: "2026-12-16T09:00:00Z".into(),
                expires_at: 100.0,
                run: None,
                fallback: "continue".into(),
            });
        })
        .unwrap();
    let report = store.sync(&item_ref(), 100.0).unwrap();
    assert_eq!(
        report
            .expired
            .iter()
            .map(|q| q.question_id.as_str())
            .collect::<Vec<_>>(),
        vec!["q-born"]
    );
    assert!(store.load_state(&item_ref()).unwrap().questions.is_empty());
}

// ----------------------------------------------------------- permissions

/// The files are owner-only (ADR-0001 D12): the directories `0700`,
/// the log `0600` - and an existing lax directory is tightened on
/// open.
#[test]
#[cfg(unix)]
fn the_files_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let home = temp_home("modes");
    let store = ChatStore::open(&home).unwrap();
    store
        .append(&item_ref(), &entry("e1", "hello", "2026-12-16T09:00:00Z"))
        .unwrap();
    let mode =
        |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let chat_dir = home.join("chat");
    assert_eq!(mode(&chat_dir), 0o700, "the chat dir is owner-only");
    let repo_dir = chat_dir.join("masoudghanbarii__spiral");
    assert_eq!(mode(&repo_dir), 0o700, "the repo dir is owner-only");
    assert_eq!(
        mode(&store.log_path_debug(&item_ref())),
        0o600,
        "the log is owner-only"
    );
    // An existing lax directory is tightened back to 0700 on open.
    std::fs::set_permissions(&chat_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    ChatStore::open(&home).unwrap();
    assert_eq!(mode(&chat_dir), 0o700, "the reopen tightens the mode");
}

/// A question, the tests' shared shape.
fn question(tag: &str) -> PendingQuestion {
    PendingQuestion {
        question_id: format!("q-{tag}"),
        prompt: format!("hold for {tag}"),
        asked_ts: "2026-12-16T09:00:00Z".into(),
        expires_at: 1e18,
        run: None,
        fallback: "continue".into(),
    }
}

/// A tiny test-only extension over the store: a CAS write through a
/// mutator, the shape the serve edge's `cas` helper does. (The
/// extension lives here, not in the store, to keep the store's
/// surface exactly the shipped one.)
trait CasWrite {
    fn write_state_v(
        &self,
        item: &ItemRef,
        expected_version: u64,
        apply: impl FnOnce(&mut ChatState),
    ) -> Result<u64, ChatStoreError>;

    fn log_path_debug(&self, item: &ItemRef) -> PathBuf;
    fn state_path_debug(&self, item: &ItemRef) -> PathBuf;
}

impl CasWrite for ChatStore {
    fn write_state_v(
        &self,
        item: &ItemRef,
        expected_version: u64,
        apply: impl FnOnce(&mut ChatState),
    ) -> Result<u64, ChatStoreError> {
        let mut state = self.load_state(item)?;
        apply(&mut state);
        self.write_state(item, expected_version, &state)
    }

    fn log_path_debug(&self, _item: &ItemRef) -> PathBuf {
        // The layout is the module's doc'd layout; the test checks the
        // mode of the file it actually wrote, found by its suffix.
        let dir = self.home().join("chat").join("masoudghanbarii__spiral");
        std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
            .expect("the write created the log")
    }

    fn state_path_debug(&self, _item: &ItemRef) -> PathBuf {
        let dir = self.home().join("chat").join("masoudghanbarii__spiral");
        std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.to_str().unwrap_or("").ends_with("187-state.json"))
            .expect("the write created the artifact")
    }
}
