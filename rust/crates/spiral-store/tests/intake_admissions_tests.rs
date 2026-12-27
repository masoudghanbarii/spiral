//! spiral_store::intake_admissions - the file side of the event-admission
//! ledger (issue #249): the append-only `intake/admissions.jsonl` log
//! under the store home, the insert-or-check answering exactly one
//! admission per event key whatever races, notes folding over the lead
//! record and never removing it (a failed acknowledgement keeps the
//! event consumed), and the compaction dropping only what the retention
//! window has released.

use spiral_core::admission::{Disposition, LedgerEntry};
use spiral_store::intake_admissions::{AdmissionOutcome, IntakeAdmissionStore};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path; each test owns its own.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-intake-admissions-{label}-{}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// The ledger of `home`, failing the test when the open cannot.
fn admissions_of(home: &Path) -> IntakeAdmissionStore {
    match IntakeAdmissionStore::open(home) {
        Ok(admissions) => admissions,
        Err(e) => panic!("the admission ledger opens not: {e}"),
    }
}

/// An admission record with all the fields filled: the identity the
/// lead line needs, tagged `tag`. The notes pass copies of it.
fn record(
    key: &str,
    delivery: &str,
    tag: &str,
    at: f64,
) -> spiral_core::admission::AdmissionRecord {
    spiral_core::admission::AdmissionRecord {
        event_key: key.to_string(),
        at,
        delivery: Some(delivery.to_string()),
        item: Some("o/r#7".to_string()),
        run: None,
        disposition: Some(Disposition::Admitted),
        ts: "2026-01-01T00:00:00Z".to_string(),
        tag: tag.to_string(),
    }
}

/// The entry for `key`, failing the test when the consult cannot.
fn consult_of(store: &IntakeAdmissionStore, key: &str) -> Option<LedgerEntry> {
    match store.consult(key) {
        Ok(entry) => entry,
        Err(e) => panic!("the consult of {key} fails not: {e}"),
    }
}

/// The octal permission bits of a path.
fn mode_of(path: &Path) -> u32 {
    match fs::metadata(path) {
        Ok(meta) => meta.permissions().mode() & 0o777,
        Err(e) => panic!("{} is unstattable: {e}", path.display()),
    }
}

#[test]
fn the_first_admission_wins_and_a_redelivery_is_held() {
    let home = temp_dir("first-wins");
    let store = admissions_of(&home);

    // The first attempt: the key is free, the ledger takes the record.
    let first = record(
        "o/r#7:issues:labeled|1111111111111111",
        "del-a",
        "del-a:0;10",
        10.0,
    );
    assert_eq!(store.admit(&first).unwrap(), AdmissionOutcome::Won);

    // A redelivery on a fresh GUID - new relay, restart-forgotten
    // window, a user's own re-delivery - holds against the same entry.
    let second = record(
        "o/r#7:issues:labeled|1111111111111111",
        "del-b",
        "del-b:0;20",
        20.0,
    );
    match store.admit(&second).unwrap() {
        AdmissionOutcome::Held { entry } => {
            assert_eq!(entry.delivery.as_deref(), Some("del-a"));
            assert_eq!(entry.admitted_at, 10.0);
            assert_eq!(entry.disposition, Disposition::Admitted);
        }
        other => panic!("the redelivery won the key: {other:?}"),
    }

    // The consult reads the same truth back.
    let entry = consult_of(&store, "o/r#7:issues:labeled|1111111111111111").unwrap();
    assert_eq!(entry.run, None);
    assert_eq!(entry.recency, 10.0, "a held redelivery writes nothing");
}

#[test]
fn a_failed_acknowledgement_keeps_the_event_consumed() {
    let home = temp_dir("failed-ack");
    let store = admissions_of(&home);
    let key = "o/r#7:issue_comment:created:comment:7|2222222222222222";

    let lead = record(key, "del-a", "del-a:0;10", 10.0);
    assert_eq!(store.admit(&lead).unwrap(), AdmissionOutcome::Won);

    // The queued-ack comment failed: the disposition updates - by an
    // APPEND, never a removal (pitfall 2) - and the event stays
    // consumed: any re-arrival holds against the failed entry.
    let failed = spiral_core::admission::AdmissionRecord {
        event_key: key.to_string(),
        at: 12.0,
        delivery: None,
        item: None,
        run: None,
        disposition: Some(Disposition::FailedAcknowledgement),
        ts: "2026-01-01T00:00:00Z".to_string(),
        tag: String::new(),
    };
    store.note(&failed).unwrap();

    let again = record(key, "del-b", "del-b:0;30", 30.0);
    match store.admit(&again).unwrap() {
        AdmissionOutcome::Held { entry } => {
            assert_eq!(entry.disposition, Disposition::FailedAcknowledgement);
            assert_eq!(
                entry.admitted_at, 10.0,
                "the lead record stays the identity"
            );
        }
        other => panic!("a failed-acknowledged event re-admitted: {other:?}"),
    }
    // The log holds lead + note: no removal ever happened.
    assert_eq!(store.records().unwrap().len(), 2);
}

#[test]
fn the_run_note_and_later_dispositions_fold_over_the_lead() {
    let home = temp_dir("notes-fold");
    let store = admissions_of(&home);
    let key = "o/r#7:issues:opened|3333333333333333";

    let lead = record(key, "del-a", "del-a:0;10", 10.0);
    assert_eq!(store.admit(&lead).unwrap(), AdmissionOutcome::Won);
    let run_note = spiral_core::admission::AdmissionRecord {
        event_key: key.to_string(),
        at: 11.0,
        delivery: None,
        item: None,
        run: Some(7),
        disposition: None,
        ts: "2026-01-01T00:00:00Z".to_string(),
        tag: String::new(),
    };
    store.note(&run_note).unwrap();
    let acked = spiral_core::admission::AdmissionRecord {
        event_key: key.to_string(),
        at: 12.0,
        delivery: None,
        item: None,
        run: None,
        disposition: Some(Disposition::Acknowledged),
        ts: "2026-01-01T00:00:00Z".to_string(),
        tag: String::new(),
    };
    store.note(&acked).unwrap();

    let entry = consult_of(&store, key).unwrap();
    assert_eq!(entry.run, Some(7));
    assert_eq!(entry.disposition, Disposition::Acknowledged);
    assert_eq!(entry.admitted_at, 10.0);
    assert_eq!(entry.recency, 12.0, "the newest write is the recency");
    assert_eq!(
        store.entries().unwrap().len(),
        1,
        "the fold answers one entry per key"
    );
}

#[test]
fn racing_writers_answer_exactly_one_won() {
    let home = temp_dir("racing");
    let store = admissions_of(&home);
    let key = "o/r#7:issues:labeled|4444444444444444".to_string();

    // Eight writers racing one key on distinct deliveries and tags:
    // a burst of redeliveries of one event, or relays. The
    // consult-append-re-read leaves exactly one admission the winner.
    let handles: Vec<_> = (0..8)
        .map(|n| {
            let store = store.clone();
            let key = key.clone();
            std::thread::spawn(move || {
                let delivery = format!("del-{n}");
                let tag = format!("del-{n}:0;{n}");
                let lead = record(&key, &delivery, &tag, n as f64);
                store.admit(&lead).unwrap()
            })
        })
        .collect();
    let outcomes: Vec<AdmissionOutcome> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let won = outcomes
        .iter()
        .filter(|o| matches!(o, AdmissionOutcome::Won))
        .count();
    assert_eq!(won, 1, "{won} of 8 racing writers won the key");

    // And the file stays one entry: the fold never invents admissions.
    let entries = store.entries().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].key, key);
}

#[test]
fn the_file_lives_beside_the_claims_and_keeps_the_owner_modes() {
    let home = temp_dir("modes");
    let store = admissions_of(&home);
    let lead = record("o/r#7:issues:opened|5555555555555555", "del-a", "t", 10.0);
    assert_eq!(store.admit(&lead).unwrap(), AdmissionOutcome::Won);

    let path = home.join("intake").join("admissions.jsonl");
    assert!(path.is_file(), "the log lives at intake/admissions.jsonl");
    assert_eq!(mode_of(&path), 0o600, "the log is owner-only (D12)");
    assert_eq!(
        mode_of(&home.join("intake")),
        0o700,
        "the intake dir is owner-only"
    );
    assert_eq!(
        fs::read_to_string(&path).unwrap().lines().count(),
        1,
        "one record per line, append order"
    );

    // Reopening tightens a lax directory back (ADR-0001 D12).
    let lax = mode_of(&home) | 0o022;
    fs::set_permissions(&home, fs::Permissions::from_mode(lax)).unwrap();
    drop(admissions_of(&home));
    assert_eq!(mode_of(&home), 0o700, "the reopen re-tightens the home");
}

#[test]
fn malformed_lines_are_skipped_never_fatal() {
    let home = temp_dir("malformed");
    let store = admissions_of(&home);
    let key = "o/r#7:issues:opened|6666666666666666";
    let lead = record(key, "del-a", "del-a:0;10", 10.0);
    assert_eq!(store.admit(&lead).unwrap(), AdmissionOutcome::Won);

    // A half-written line (a torn tail from a crashed write) rides in
    // the file: the reader skips it, the ledger keeps answering.
    let path = home.join("intake").join("admissions.jsonl");
    let mut content = fs::read_to_string(&path).unwrap();
    content.push_str("{\"event_key\": \"torn\", \"at\": 9");
    fs::write(&path, content).unwrap();
    assert_eq!(store.records().unwrap().len(), 1, "the torn line skipped");

    let again = record(key, "del-b", "del-b:0;20", 20.0);
    assert!(
        matches!(store.admit(&again).unwrap(), AdmissionOutcome::Held { .. }),
        "the consult survives the torn line"
    );
}

#[test]
fn compaction_drops_only_what_retention_released_and_keeps_the_identity() {
    let home = temp_dir("compaction");
    let store = admissions_of(&home);
    let old_key = "o/r#7:issues:opened|7777777777777777";
    let new_key = "o/r#8:issues:opened|8888888888888888";

    // The old admission: admitted, run-noted, acknowledged, then
    // untouched for past the retention window.
    let old_lead = record(old_key, "del-old", "del-old:0;1", 1.0);
    assert_eq!(store.admit(&old_lead).unwrap(), AdmissionOutcome::Won);
    let old_note = spiral_core::admission::AdmissionRecord {
        event_key: old_key.to_string(),
        at: 2.0,
        delivery: None,
        item: None,
        run: Some(3),
        disposition: Some(Disposition::Acknowledged),
        ts: "2026-01-01T00:00:00Z".to_string(),
        tag: String::new(),
    };
    store.note(&old_note).unwrap();

    // The fresh admission, inside the window.
    let new_lead = record(new_key, "del-new", "del-new:0;5000", 5000.0);
    assert_eq!(store.admit(&new_lead).unwrap(), AdmissionOutcome::Won);
    assert_eq!(store.records().unwrap().len(), 3);

    // Retention 3600s at now 5100: the old entry (recency 2) is long
    // past, the new one (recency 5000) inside. Compaction is one
    // consolidated line per retained key, atomically.
    let removed = store.compact(3600.0, 5100.0).unwrap();
    assert_eq!(removed, 2, "the old lead and its note both released");

    assert_eq!(
        consult_of(&store, old_key),
        None,
        "the released key is gone"
    );
    let kept = consult_of(&store, new_key).unwrap();
    assert_eq!(kept.delivery.as_deref(), Some("del-new"));
    assert_eq!(kept.disposition, Disposition::Admitted);
    assert_eq!(kept.admitted_at, 5000.0);
    assert_eq!(
        kept.tag, "del-new:0;5000",
        "the identity survives the rewrite"
    );

    // Compact again inside the window: nothing to release, no rewrite.
    assert_eq!(store.compact(3600.0, 5100.0).unwrap(), 0);
    assert_eq!(store.records().unwrap().len(), 1);
}

#[test]
fn an_empty_or_missing_ledger_opens_and_answers_empty() {
    let home = temp_dir("empty");
    let store = admissions_of(&home);
    assert!(store.records().unwrap().is_empty());
    assert!(store.entries().unwrap().is_empty());
    assert_eq!(consult_of(&store, "any"), None);
    // An admission still lands after the empty reads.
    let lead = record("o/r#7:issues:opened|9999999999999999", "del-a", "t", 1.0);
    assert_eq!(store.admit(&lead).unwrap(), AdmissionOutcome::Won);
}
