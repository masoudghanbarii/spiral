//! The pure sync source's contract tests (issue #182): the claim/generation
//! fencing (pitfall a), the lock-order assertion (pitfall b), the
//! service-actor registry's exclusion (pitfall d), the push coalescing's
//! positions and anchors (pitfall f), the batched enqueue's window shape,
//! and the reconciliation error classes and backoff.

use spiral_core::sync::{
    begin_attempt, check_lock_order, classify_row_error, coalesce, complete_attempt, enqueue,
    event_kind_of, member_count, next_backoff, sync_enqueued_span, unanchor_rows, AttemptFence,
    InboxEventKind, LockKind, ReconcileBounds, StaleClaim, SyncBinding, SyncSource,
};
use std::collections::BTreeSet;

fn now(t: f64) -> f64 {
    t
}

fn binding(actors: &[&str]) -> SyncBinding {
    let mut b = SyncBinding::new("octo/app", "cred-7", 0.0);
    b.actors = actors
        .iter()
        .map(|s| s.to_string())
        .collect::<BTreeSet<_>>();
    b
}

// -------------------------------------------------------- pitfall (a)

#[test]
fn an_expired_claim_cannot_complete_a_write() {
    // begin at t=0 (the claim expires at CLAIM_TIMEOUT_S).
    let source = SyncSource::zero();
    let armed = begin_attempt(&source, "worker-1", now(0.0)).expect("armed");
    let fence = AttemptFence {
        generation: armed.generation,
        holder: "worker-1".into(),
    };
    // The completion while the claim is live: the fence passes.
    complete_attempt(&armed, &fence, now(30.0)).expect("live completion");
    // The fence failing on expiry: a claim two minutes past its begin
    // cannot write — the takeover path proves the same refusal.
    let armed2 = SyncSource::zero();
    let armed2 = begin_attempt(&armed2, "worker-1", now(100.0)).expect("armed");
    let fence2 = AttemptFence {
        generation: armed2.generation,
        holder: "worker-1".into(),
    };
    let err = complete_attempt(&armed2, &fence2, now(100.0 + 130.0)).unwrap_err();
    assert_eq!(err, StaleClaim, "an expired claim's completion refuses");
}

#[test]
fn a_displaced_worker_cannot_close_out_a_newer_generation() {
    // worker-1 begins; the claim expires; worker-2 takes over (the
    // generation bumps); worker-1's delayed completion refuses — a stale
    // worker never closes out a generation claim a newer one took over.
    let taken = begin_attempt(&SyncSource::zero(), "worker-1", now(0.0)).expect("armed");
    let after = begin_attempt(
        &taken,
        "worker-2",
        now(taken.claim.as_ref().expect("").expires_at + 1.0),
    )
    .expect("takeover of a stale claim");
    assert_eq!(after.generation, taken.generation + 1);
    let stale = AttemptFence {
        generation: taken.generation,
        holder: "worker-1".into(),
    };
    assert_eq!(
        complete_attempt(&after, &stale, now(300.0)).unwrap_err(),
        StaleClaim,
        "the displaced worker never writes"
    );
    // And the newer one's own fence passes.
    let fresh = AttemptFence {
        generation: after.generation,
        holder: "worker-2".into(),
    };
    complete_attempt(&after, &fresh, now(200.0)).expect("the live holder completes");
}

// -------------------------------------------------------- pitfall (b)

#[test]
fn the_lock_order_is_asserted_binding_before_source() {
    // The annotated order passes…
    check_lock_order(&[LockKind::Binding, LockKind::Source]).expect("binding first");
    check_lock_order(&[LockKind::Binding]).expect("one-sided binding");
    check_lock_order(&[LockKind::Source]).expect("one-sided source (read paths)");
    // …a source lock taken before the binding lock is the deadlock the
    // issue names, refused.
    assert!(check_lock_order(&[LockKind::Source, LockKind::Binding]).is_err());
}

// -------------------------------------------------------- pitfall (d)

#[test]
fn service_actors_are_excluded_from_members_credentials_and_tokens() {
    let b = binding(&["octoapp[bot]", "spiral-automation", "dependabot[bot]"]);
    let members = vec![
        "lanius".to_string(),
        "octoapp[bot]".to_string(),
        "peer".to_string(),
        "dependabot[bot]".to_string(),
    ];
    // The eligible list: the actors' names never answer as members.
    let eligible = b.eligible(members.iter().map(String::as_str));
    assert_eq!(
        eligible,
        vec!["lanius", "peer"],
        "the filter keeps humans only"
    );
    // The member/collaborator count reads the same filter.
    assert_eq!(member_count(&b, &members), 2, "actors never count");
    // The credential resolution refuses an actor (the token lookup for a
    // service identity fails loudly, never a phantom member).
    assert!(b.resolve_credential("octoapp[bot]").is_err());
    assert_eq!(
        b.resolve_credential("lanius"),
        Ok("cred-7"),
        "a member resolves"
    );
}

// -------------------------------------------------------- pitfall (f)

#[test]
fn coalescing_keeps_the_attempt_position_and_claims_intact() {
    let source = SyncSource::zero();
    // A push arrives (head A, position 0); the attempt begins — the row
    // anchors — then B and C arrive mid-attempt (unanchored), then one
    // issue event rides behind them.
    let mut first =
        spiral_core::sync::enqueue_applied(&source, enqueue(&source, &["d1".to_string()], 0.0));
    first.rows[0].head = Some("aaaa".into());
    // The takeover: the anchor.
    let anchored = {
        let a = begin_attempt(&first, "worker-1", now(0.0)).expect("armed");
        assert_eq!(a.rows[0].attempt, Some(a.generation));
        a
    };
    // Mid-attempt arrivals: unanchored.
    let mut arrivals = spiral_core::sync::enqueue_applied(
        &anchored,
        enqueue(
            &anchored,
            &["d2".to_string(), "d3".to_string(), "d4".to_string()],
            1.0,
        ),
    );
    arrivals.rows[1].head = Some("bbbb".into());
    arrivals.rows[2].head = Some("cccc".into());
    arrivals.rows[3].event = "issues".into();
    arrivals.rows[3].kind = InboxEventKind::Other;

    // The boundary coalescing: the anchored push keeps its position, its
    // head and its claim; the superseded unanchored head (B) drops; the
    // newest unanchored head (C) stands; the non-push row stands.
    let coalesced = coalesce(&arrivals);
    let seqs: Vec<u64> = coalesced.rows.iter().map(|r| r.seq).collect();
    assert_eq!(
        seqs,
        vec![0, 2, 3],
        "position 0 stands, B dropped, C stands"
    );
    assert_eq!(coalesced.rows[0].head.as_deref(), Some("aaaa"));
    assert_eq!(coalesced.rows[0].attempt, anchored.rows[0].attempt);
    assert_eq!(
        coalesced.next_seq, arrivals.next_seq,
        "the queue position's high-water mark never rewinds"
    );
    // The claim is intact.
    assert_eq!(coalesced.claim, arrivals.claim);
}

#[test]
fn coalescing_collapses_a_whole_burst_to_the_latest_head() {
    let mut source = SyncSource::zero();
    let rows = ["p1", "p2", "p3", "p4", "p5"];
    let appended = enqueue(
        &source,
        &rows.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        0.0,
    );
    source = spiral_core::sync::enqueue_applied(&source, appended);
    for (row, head) in source.rows.iter_mut().zip(["a", "b", "c", "d", "e"]) {
        row.head = Some(head.into());
    }
    // No attempt: the whole unclaimed burst collapses to the newest
    // head, and only the positions the survivors carry decide the order
    // (the pushed row keeps its own position).
    let coalesced = coalesce(&source);
    assert_eq!(coalesced.rows.len(), 1, "one push leaves the burst");
    assert_eq!(coalesced.rows[0].head.as_deref(), Some("e"));
    assert_eq!(coalesced.next_seq, source.next_seq, "never rewinds");
    // One issue event riding the same window is never coalesced away.
    let mut more = spiral_core::sync::enqueue_applied(
        &coalesced,
        enqueue(&coalesced, &["d-issue".to_string()], 1.0),
    );
    more.rows[1].event = "issues".into();
    more.rows[1].kind = InboxEventKind::Other;
    let again = coalesce(&more);
    assert_eq!(again.rows.len(), 2, "the non-push row stands");
    assert_eq!(again.rows[1].seq, 5);
}

#[test]
fn the_abort_unanchors_the_rows_and_releases_the_claim() {
    let source = SyncSource::zero();
    let rows = ["d1"];
    let applied = spiral_core::sync::enqueue_applied(
        &source,
        enqueue(
            &source,
            &rows.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            0.0,
        ),
    );
    let armed = begin_attempt(&applied, "worker-1", now(0.0)).expect("armed");
    assert!(armed.rows[0].attempt.is_some());
    // The abort's shape, as the store's abort path folds it: the claim
    // released AND the rows unanchored, positions and seqs standing.
    let released = unanchor_rows(&spiral_core::sync::release_claim(&armed));
    assert_eq!(released.rows[0].attempt, None, "the anchors cleared");
    assert!(released.claim.is_none(), "the abort releases the claim");
    // The rows' positions and seqs are untouched by either.
    assert_eq!(released.rows[0].seq, armed.rows[0].seq);
}

// --------------------------------------------------- batched enqueue

#[test]
fn a_burst_enqueues_in_one_batch_with_contiguous_positions() {
    let source = SyncSource::zero();
    let rows: Vec<String> = (0..25).map(|i| format!("delivery-{i}")).collect();
    let appended = enqueue(&source, &rows, 7.0);
    assert_eq!(appended.len(), 25, "the whole burst rides the flush");
    assert_eq!(appended.first().expect("").seq, 0);
    assert_eq!(appended.last().expect("").seq, 24, "contiguous positions");
    // The same delivery in one window is the host's retry: deduplicated
    // against the applied record.
    let applied = spiral_core::sync::enqueue_applied(&source, appended);
    assert_eq!(applied.depth(), 25);
    assert_eq!(applied.version, source.version + 1, "one mutation");
    let again = enqueue(
        &applied,
        &rows[..3].iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        8.0,
    );
    assert!(again.is_empty(), "a repeat delivery is not a second event");
}

#[test]
fn the_flush_span_is_one_line_per_batch() {
    // The span shape: rows and the seq range ride; `batched` true only
    // when more than one row rode.
    let span = sync_enqueued_span("octo/app", 5, Some((7, 11)), "2026-12-15T00:00:00Z", "fac");
    assert_eq!(span.kind, "sync_enqueued");
    assert_eq!(span.attrs.get("rows"), Some(&serde_json::json!(5)));
    assert_eq!(span.attrs.get("batched"), Some(&serde_json::json!(true)));
    let single = sync_enqueued_span("octo/app", 1, Some((3, 3)), "2026-12-15T00:00:00Z", "fac");
    assert_eq!(single.attrs.get("batched"), None, "a window of one is one");
}

// ------------------------------------------------ reconciliation bits

#[test]
fn the_row_errors_classify_and_the_backoff_moves() {
    assert_eq!(
        classify_row_error("gh exited non-zero: HTTP 404: Not Found", true),
        spiral_core::sync::SyncRowClass::PrDeleted,
        "a per-row not-found names the removed PR"
    );
    assert_eq!(
        classify_row_error("gh exited non-zero: HTTP 404: Not Found", false),
        spiral_core::sync::SyncRowClass::RepoDeleted,
        "a binding-level not-found names the removed repository"
    );
    assert_eq!(
        classify_row_error("API rate limit exceeded for user", true),
        spiral_core::sync::SyncRowClass::RateLimited,
        "a rate-limit phrase names the backoff"
    );
    assert_eq!(
        classify_row_error("could not start gh: not on PATH", true),
        spiral_core::sync::SyncRowClass::Unreachable,
        "everything else is transport"
    );
    let bounds = ReconcileBounds::default();
    // A rate-limited pass doubles the previous backoff…
    let doubled = next_backoff(true, 60.0, &bounds);
    assert!((doubled - 120.0).abs() < f64::EPSILON);
    // …capped…
    let capped = next_backoff(true, 3000.0, &bounds);
    assert!((capped - bounds.backoff_max_s).abs() < f64::EPSILON);
    // …and a healthy pass resets to the floor.
    let reset = next_backoff(false, 1200.0, &bounds);
    assert!((reset - bounds.backoff_floor_s).abs() < f64::EPSILON);
}

#[test]
fn the_event_kinds_spell_one_vocabulary() {
    assert_eq!(event_kind_of("push"), InboxEventKind::Push);
    assert_eq!(event_kind_of("pull_request"), InboxEventKind::Pull);
    assert_eq!(event_kind_of("issues"), InboxEventKind::Other);
}
