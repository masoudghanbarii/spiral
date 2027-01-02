//! End-to-end scenario for the shared child-inbox lookup (issue #4682,
//! handoff step 12, L1): many subagents finishing at once over a real
//! trace store, while the update handler delivers approval reply frames
//! under a held permission permit. The scenario asserts:
//!
//!   - approval replies are not delayed: every frame lands while a
//!     gated action holds the permit (the frame path waits on nothing),
//!   - no inbox entry is lost or double-processed: every delivered
//!     entry has exactly one winning claim, and the claim spans in the
//!     append-only store pin one claim per entry by span identity,
//!   - the active lookup stays bounded: every finished child is
//!     compacted, its residual counted, and the lookup ends empty,
//!   - the trace store folds the children's lifecycle states
//!     alongside the work-item states (handoff step 1), exactly like
//!     the pre-existing span kinds fold.

use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state;
use spiral_core::subagent::{
    claimed_entry_of_span, inbox_entry_claimed_span, subagent_finished_span, subagent_spawned_span,
    GatedAction, InboxEntry, SubagentFrame, SubagentId, SubagentState, SubagentSupervisor,
    UpdateEffect,
};
use spiral_store::trace::{AppendStatus, TraceStore};
use std::fs;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

const ITEM: &str = "masoudghanbarii/spiral#4682";
const VERSION: &str = "1.0.0";
const PARENT: u64 = 7;
const CHILDREN: u64 = 8;
const INITIAL_PER_CHILD: u64 = 2;
const EXTRA_PER_CHILD: u64 = 3;

static TMP_N: AtomicUsize = AtomicUsize::new(0);

/// Unwrap, once for the whole file.
fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("the scenario refused unexpectedly: {error:?}"),
    }
}

/// Join a worker thread, once for the whole file.
fn joined<T>(handle: std::thread::JoinHandle<T>) -> T {
    match handle.join() {
        Ok(value) => value,
        Err(_) => panic!("a scenario thread panicked"),
    }
}

/// A temporary store home, unique per construction (process id +
/// counter), removed on drop - even when the test body panics.
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new() -> TempHome {
        let id = TMP_N.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "spiral-subagent-inbox-test-{}-{id}",
            std::process::id() as u64 + (id as u64) * 1_000_000,
        ));
        // The system uses process ids again: an old run may have left
        // this one.
        let _ = fs::remove_dir_all(&path);
        TempHome { path }
    }

    fn store(&self) -> TraceStore {
        match TraceStore::open(&self.path) {
            Ok(store) => store,
            Err(e) => panic!("fresh store opens: {e}"),
        }
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        if self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn item() -> ItemRef {
    match ItemRef::from_str(ITEM) {
        Ok(item) => item,
        Err(e) => panic!("the fixture item parses: {e}"),
    }
}

fn child(n: u64) -> SubagentId {
    SubagentId::new(PARENT, n)
}

/// A fresh approval reply entry with a globally unique id.
fn reply(id: &str) -> InboxEntry {
    InboxEntry::new(
        id.to_string(),
        "approval_reply".to_string(),
        spiral_core::serde_json::json!({"reply": "grant", "id": id}),
        "2026-12-27T10:00:00Z",
    )
}

/// The store append that must always be a fresh write.
fn expect_appended(store: &TraceStore, span: &Span) {
    match store.append(span) {
        Ok(AppendStatus::Appended) => {}
        other => panic!("expected an append, got {other:?}"),
    }
}

/// A staged timestamp so the fold's `ts` order is the writer's order.
fn ts(minute: u64, index: u64) -> String {
    format!("2026-12-27T10:{minute:02}:{index:02}Z")
}

/// A claim-shaped span from a foreign source - the reader's inertness.
fn foreign_claim() -> Span {
    let mut attrs = spiral_core::serde_json::Map::new();
    attrs.insert("subagent".into(), spiral_core::serde_json::json!("7.1"));
    attrs.insert("entry".into(), spiral_core::serde_json::json!("a1.0"));
    Span::new(
        span_id("qa", "fake:claim"),
        "2026-12-27T10:00:00Z".to_string(),
        Some(item()),
        Some(PARENT),
        Stage::Run,
        "inbox_entry_claimed".to_string(),
        "qa",
        VERSION,
        attrs,
    )
}

#[test]
fn many_subagents_finish_at_once_and_every_entry_is_claimed_exactly_once() {
    let temp = TempHome::new();
    let store = temp.store();
    let item = item();

    // ------------------------------------------------------------- setup
    let sup = Arc::new(SubagentSupervisor::new(PARENT));
    for n in 1..=CHILDREN {
        sup.spawn(child(n));
        expect_appended(
            &store,
            &subagent_spawned_span(child(n), &item, VERSION, &ts(0, n)),
        );
    }
    for n in 1..=CHILDREN {
        for k in 0..INITIAL_PER_CHILD {
            let effect = ok(sup.deliver(child(n), reply(&format!("a{n}.{k}"))));
            assert!(matches!(effect, UpdateEffect::Delivered { .. }));
        }
    }

    // ---------------------------------------- a gated action in flight
    // The main thread holds the permission permit while the update
    // handler delivers the extra approval replies: every frame lands
    // under the hold - the frame path neither waits on the permit nor
    // resolves anything.
    let hold = ok(sup.acquire_permit(
        child(1),
        GatedAction::ApplyApprovalReply {
            entry: "a1.0".into(),
        },
    ));
    let landed = Arc::new(AtomicU64::new(0));
    let sup_frames = Arc::clone(&sup);
    let frame_landed = Arc::clone(&landed);
    let frames = std::thread::spawn(move || {
        for n in 1..=CHILDREN {
            for k in 0..EXTRA_PER_CHILD {
                assert!(
                    sup_frames.permit_seat().is_some(),
                    "the gated action holds while the frame lands"
                );
                let effect = ok(sup_frames.handle_update(SubagentFrame::Delivered {
                    to: child(n),
                    entry: reply(&format!("x{n}.{k}")),
                }));
                assert!(
                    matches!(effect, UpdateEffect::Delivered { .. }),
                    "the approval reply landed under the hold"
                );
                frame_landed.fetch_add(1, Ordering::SeqCst);
            }
        }
    });
    joined(frames);
    let extras = CHILDREN * EXTRA_PER_CHILD;
    assert_eq!(
        landed.load(Ordering::SeqCst),
        extras,
        "every frame landed under the hold"
    );
    drop(hold);

    // --------------------------------------- the finishers, together
    let all = CHILDREN * (INITIAL_PER_CHILD + EXTRA_PER_CHILD);
    let sup_finishers = Arc::clone(&sup);
    let mut finishers = Vec::new();
    for n in 1..=CHILDREN {
        let sup = Arc::clone(&sup_finishers);
        finishers.push(std::thread::spawn(move || {
            sup.finish_flow(
                child(n),
                GatedAction::ApplyApprovalReply {
                    entry: String::new(),
                },
                SubagentState::Succeeded,
                |_claimed| {},
            )
        }));
    }
    let mut total_claimed = 0usize;
    for n in 1..=CHILDREN {
        let outcome = joined(finishers.remove(0));
        let outcome = ok(outcome);
        let span_child = child(n);
        for claimed in &outcome.claimed {
            total_claimed += 1;
            expect_appended(
                &store,
                &inbox_entry_claimed_span(span_child, &claimed.id, &item, VERSION, &ts(30, 0)),
            );
        }
        expect_appended(
            &store,
            &subagent_finished_span(
                span_child,
                SubagentState::Succeeded,
                &item,
                VERSION,
                &ts(40, n),
            ),
        );
    }
    assert_eq!(
        total_claimed as u64, all,
        "the winner outcomes cover every entry"
    );

    // ------------------------------------------------------ the evidence
    let stats = sup.stats();
    assert_eq!(
        stats.delivered_total, all,
        "every entry was delivered exactly once"
    );
    assert_eq!(stats.refused_total, 0, "no frame was refused");
    assert_eq!(
        stats.claims_won_total, all,
        "every entry was claimed exactly once"
    );
    assert_eq!(
        stats.archived_unclaimed_total, 0,
        "no entry was archived unclaimed - nothing was lost"
    );
    assert_eq!(stats.active_children, 0, "every child terminal-ed");
    assert_eq!(stats.active_lookup_len, 0, "the active lookup ended empty");
    assert_eq!(
        stats.archived_len, 8,
        "one retained archive record per child"
    );
    assert!(stats.scans_total >= 1, "the lookup resolved at least once");
    assert_eq!(sup.permit_seat(), None, "no permit leak");
    assert_eq!(
        stats.permit_holds_total,
        1 + CHILDREN,
        "one hold for the frames' flight, one per finishing child"
    );

    // The store's claim spans: exactly one per entry id - the
    // append-only store's span identity pins exactly-once.
    let trace = store.read_item(&item);
    let mut claimed: Vec<String> = Vec::new();
    for span in &trace.spans {
        if let Some((_, entry_id)) = claimed_entry_of_span(span) {
            claimed.push(entry_id);
        }
    }
    let unique_claims = {
        let mut sorted = claimed.clone();
        sorted.sort();
        sorted.dedup();
        sorted.len() as u64
    };
    assert_eq!(unique_claims, all, "one claim span per delivered entry");
    assert_eq!(
        claimed.len() as u64,
        all,
        "no entry was claimed twice in the store"
    );

    // The trace store folds the children's lifecycle states alongside
    // the work-item states: eight terminal children, in identity order.
    let view = state::fold(&trace.spans);
    assert_eq!(view.subagents.len(), 8, "every child folded");
    let folded: Vec<&str> = view
        .subagents
        .iter()
        .map(|subagent| subagent.id.as_str())
        .collect();
    assert_eq!(
        folded,
        vec!["7.1", "7.2", "7.3", "7.4", "7.5", "7.6", "7.7", "7.8"],
        "the children fold in identity order"
    );
    assert!(
        view.subagents
            .iter()
            .all(|subagent| subagent.state == SubagentState::Succeeded),
        "every child folded to its terminal state"
    );
    assert_eq!(
        view.state, None,
        "a subagent record never moves the item's state"
    );

    // The claim reader stays honest about a foreign pose.
    assert!(claimed_entry_of_span(&foreign_claim()).is_none());
}
