//! Acceptance tests for the escaped-defect linking (issue #35,
//! ADR-0001 D8.7): one test per `link_defects` rule, the negatives the
//! issue names (an unrelated issue, a reference to an item that never
//! merged), `issue_refs`, the `escaped_defect_span` shape and the
//! `escaped` flag of the shipping run's scorecard. Every test is pure:
//! data in, links out — no I/O, no clock, no spawning (ADR-0001 D2).

use spiral_core::defects::{
    escaped_defect_span, issue_body, issue_refs, link_defects, merged_sha, LinkKind,
};
use spiral_core::scorecard::{scorecards, Outcome};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{fold, ItemView};
use std::collections::BTreeMap;

const REPO: (&str, &str) = ("masoudghanbarii", "spiral");
const FACTORY: &str = "3fa9c1e2b7d0";

/// One span of `item`, a runless fact by default (the GitHub-derived
/// kinds carry no run number, ADR-0001 F6).
fn fact(item: &ItemRef, ts: &str, kind: &str, attrs: serde_json::Value) -> Span {
    Span::new(
        span_id("github", &format!("{item}:{ts}:{kind}")),
        ts.into(),
        Some(item.clone()),
        None,
        Stage::Intake,
        kind,
        "github",
        FACTORY,
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// An item of the test repo.
fn item(issue: u64) -> ItemRef {
    ItemRef {
        owner: REPO.0.into(),
        repo: REPO.1.into(),
        issue,
    }
}

/// The item's runs, folded the way the reactor does (issue #26): the
/// views are part of `link_defects`'s input.
fn views(spans_by_item: &BTreeMap<ItemRef, Vec<Span>>) -> Vec<(ItemRef, ItemView)> {
    let mut items: Vec<&ItemRef> = spans_by_item.keys().collect();
    items.sort();
    items
        .into_iter()
        .map(|item| {
            let spans: Vec<&Span> = spans_by_item.get(item).map(|v| v.iter().collect()).unwrap();
            let mut all: Vec<Span> = spans.into_iter().cloned().collect();
            all.sort_by_key(|span| span.ts_key());
            let view = fold(&all);
            (item.clone(), view)
        })
        .collect()
}

/// A link's `reopened` link when ... — shorthand helpers of the tests.
fn links_of(spans_by_item: &BTreeMap<ItemRef, Vec<Span>>, fleet: &[Span]) -> Vec<LinkKind> {
    // `link_defects` needs the store's view order: every item, folded.
    let views = views(spans_by_item);
    link_defects(&views, spans_by_item, fleet)
        .into_iter()
        .map(|link| link.kind)
        .collect()
}

// ------------------------------------------------------------ issue_refs

/// The issue's acceptance example: duplicates collapse, order first.
#[test]
fn issue_refs_keeps_the_first_appearance_without_duplicates() {
    assert_eq!(issue_refs("fixes #12 and #12, see #7"), vec![12, 7]);
}

/// Not a reference: `##` headings, words before the `#`, `#` with no
/// number behind it. A `#` inside a word (`fixes#21`) is no reference
/// either — no word ends at the hash.
#[test]
fn issue_refs_ignores_headings_words_and_bare_hashes() {
    assert!(issue_refs("## Heading").is_empty());
    assert!(issue_refs("abc#12").is_empty());
    assert!(issue_refs("no reference here, see issue").is_empty());
    assert_eq!(issue_refs("(#34) also fixes#21"), vec![34]);
}

// ------------------------------------------------------------ rule 1

/// Rule 1 `reopened`: an `issue_reopened` span after `pr_merged`; the
/// cause is the item itself and the evidence its own issue.
#[test]
fn reopened_after_merge_links_the_item_to_itself() {
    let item = item(16);
    let spans = vec![
        fact(
            &item,
            "2026-12-10T11:00:00Z",
            "pr_merged",
            serde_json::json!({"pr": 44, "sha": "aaaaaaaaaaaa"}),
        ),
        fact(
            &item,
            "2026-12-11T08:00:00Z",
            "issue_reopened",
            serde_json::json!({}),
        ),
    ];
    let mut by_item = BTreeMap::new();
    by_item.insert(item.clone(), spans);
    let views = views(&by_item);
    let links = link_defects(&views, &by_item, &[]);
    assert_eq!(links.len(), 1, "one reopened link");
    assert_eq!(links[0].cause, item);
    assert_eq!(links[0].kind, LinkKind::Reopened);
    assert_eq!(links[0].evidence, 16, "the item's own issue");
}

/// The merge must come first: an `issue_reopened` span before the
/// item's only `pr_merged` is an intake wobble, not an escaped defect.
#[test]
fn reopened_before_the_merge_is_no_link() {
    let item = item(16);
    let spans = vec![
        fact(
            &item,
            "2026-12-10T11:00:00Z",
            "issue_reopened",
            serde_json::json!({}),
        ),
        fact(
            &item,
            "2026-12-11T08:00:00Z",
            "pr_merged",
            serde_json::json!({"pr": 44}),
        ),
    ];
    let mut by_item = BTreeMap::new();
    by_item.insert(item, spans);
    assert!(links_of(&by_item, &[]).is_empty());
}

// ------------------------------------------------------------ rule 2

/// Rule 2 `follow_up`: a later issue on the same repo references a
/// shipped item's number and names the regression; the cause is the
/// referenced item.
#[test]
fn follow_up_issue_referencing_shipped_item_names_regression() {
    let shipped = item(16);
    let follower = item(90);
    let mut by_item = BTreeMap::new();
    by_item.insert(
        shipped.clone(),
        vec![fact(
            &shipped,
            "2026-12-10T11:00:00Z",
            "pr_merged",
            serde_json::json!({"pr": 44}),
        )],
    );
    by_item.insert(
        follower.clone(),
        vec![fact(
            &follower,
            "2026-12-12T09:00:00Z",
            "issue_seen",
            serde_json::json!({
                "title": "Broke the release gate",
                "body": "a regression on #16: the gate now always fails",
            }),
        )],
    );
    let views = views(&by_item);
    let links = link_defects(&views, &by_item, &[]);
    assert_eq!(links.len(), 1, "one follow-up link");
    assert_eq!(links[0].cause, shipped, "the referenced item");
    assert_eq!(links[0].kind, LinkKind::FollowUp);
    assert_eq!(links[0].evidence, 90, "the follower's issue");
}

/// An unrelated new issue — no reference, no regression word — creates
/// no link (issue #35 acceptance).
#[test]
fn an_unrelated_issue_creates_no_link() {
    let shipped = item(16);
    let stranger = item(91);
    let mut by_item = BTreeMap::new();
    by_item.insert(
        shipped.clone(),
        vec![fact(
            &shipped,
            "2026-12-10T11:00:00Z",
            "pr_merged",
            serde_json::json!({"pr": 44}),
        )],
    );
    by_item.insert(
        stranger.clone(),
        vec![fact(
            &stranger,
            "2026-12-12T09:00:00Z",
            "issue_seen",
            serde_json::json!({
                "title": "Add a dark theme",
                "body": "the settings page needs a dark variant",
            }),
        )],
    );
    assert!(links_of(&by_item, &[]).is_empty());
}

/// A reference to an item that never shipped (`pr_merged`) creates no
/// link — regression words and all (issue #35 acceptance).
#[test]
fn a_reference_to_an_item_that_never_merged_creates_no_link() {
    let unmerged = item(16);
    let follower = item(92);
    let mut by_item = BTreeMap::new();
    by_item.insert(
        unmerged.clone(),
        vec![fact(
            &unmerged,
            "2026-12-10T11:00:00Z",
            "issue_closed",
            serde_json::json!({}),
        )],
    );
    by_item.insert(
        follower.clone(),
        vec![fact(
            &follower,
            "2026-12-12T09:00:00Z",
            "issue_seen",
            serde_json::json!({
                "title": "regression after #16",
                "body": "bug: #16 broke the gate",
            }),
        )],
    );
    assert!(links_of(&by_item, &[]).is_empty());
}

/// A follower that references the shipped item without naming the
/// regression is no link, and a same-text follower on another repo
/// references nothing.
#[test]
fn references_without_regression_words_are_no_link() {
    let shipped = item(16);
    let follower = item(93);
    let mut by_item = BTreeMap::new();
    by_item.insert(
        shipped.clone(),
        vec![fact(
            &shipped,
            "2026-12-10T11:00:00Z",
            "pr_merged",
            serde_json::json!({"pr": 44}),
        )],
    );
    by_item.insert(
        follower.clone(),
        vec![fact(
            &follower,
            "2026-12-12T09:00:00Z",
            "issue_seen",
            serde_json::json!({
                "title": "Document #16's pipeline",
                "body": "the docs miss a section about #16",
            }),
        )],
    );
    assert!(links_of(&by_item, &[]).is_empty());
}

// ------------------------------------------------------------ rule 3

/// Rule 3 `reverted`: a `revert_merged` fleet span whose title or body
/// references the shipped item's issue number or merge PR number; the
/// cause is that item.
#[test]
fn a_merged_revert_referencing_the_item_links_it() {
    let shipped = item(16);
    let mut by_item = BTreeMap::new();
    by_item.insert(
        shipped.clone(),
        vec![fact(
            &shipped,
            "2026-12-10T11:00:00Z",
            "pr_merged",
            serde_json::json!({"pr": 44, "sha": "ba5eba11cafe"}),
        )],
    );
    // One fleet span, item-less (ADR-0001 D4): the merged revert.
    let revert = Span::new(
        span_id("github", "revert_merged:masoudghanbarii/spiral:45"),
        "2026-12-12T10:00:00Z".into(),
        None,
        None,
        Stage::Merge,
        "revert_merged",
        "github",
        FACTORY,
        serde_json::json!({
            "repo": "masoudghanbarii/spiral",
            "pr": 45,
            "title": "Revert \"the #16 change\"",
            "body": "reopens the defect #16 caused",
        })
        .as_object()
        .cloned()
        .unwrap(),
    );
    let links = link_defects(&views(&by_item), &by_item, &[revert]);
    assert_eq!(links.len(), 1, "one reverted link: #16 by issue and PR");
    assert_eq!(links[0].cause, shipped);
    assert_eq!(links[0].kind, LinkKind::Reverted);
    assert_eq!(links[0].evidence, 45, "the revert PR");
}

/// A merged revert that references another repo's item is no link.
#[test]
fn a_revert_of_another_repo_creates_no_link() {
    let shipped = item(16);
    let mut by_item = BTreeMap::new();
    by_item.insert(
        shipped.clone(),
        vec![fact(
            &shipped,
            "2026-12-10T11:00:00Z",
            "pr_merged",
            serde_json::json!({"pr": 44}),
        )],
    );
    let revert = Span::new(
        span_id("github", "revert_merged:other/watch:9"),
        "2026-12-12T10:00:00Z".into(),
        None,
        None,
        Stage::Merge,
        "revert_merged",
        "github",
        FACTORY,
        serde_json::json!({
            "repo": "other/watch",
            "pr": 9,
            "title": "Revert \"the #16 change\"",
        })
        .as_object()
        .cloned()
        .unwrap(),
    );
    assert!(link_defects(&views(&by_item), &by_item, &[revert]).is_empty());
}

// ------------------------------------------------- the escaped_defect span

/// The link's span: kind `escaped_defect`, stage `improve`, source
/// `spiral`, on the cause item, with the id the issue fixes.
#[test]
fn the_escaped_defect_span_carries_the_issue_shape() {
    let cause = item(16);
    let link = spiral_core::defects::DefectLink {
        cause: cause.clone(),
        evidence: 45,
        kind: LinkKind::Reverted,
    };
    let span = escaped_defect_span(&link, "2026-12-12T11:00:00Z", FACTORY);
    assert_eq!(span.kind, "escaped_defect");
    assert_eq!(span.stage, Stage::Improve);
    assert_eq!(span.source, "spiral");
    assert_eq!(span.item.as_ref(), Some(&cause));
    assert_eq!(span.ts, "2026-12-12T11:00:00Z");
    assert_eq!(span.factory, FACTORY);
    assert_eq!(
        span.id,
        span_id("spiral", "escaped:masoudghanbarii/spiral#16:reverted:45")
    );
    assert_eq!(span.kind, "escaped_defect");
    assert!(span.validate().is_ok(), "the span validates");
}

/// The store drops repeats by id, and the id is stable: the same link
/// stamped twice is the same span (with different stamps), so a second
/// pass appends nothing.
#[test]
fn the_escaped_defect_span_id_is_stable_across_passes() {
    let cause = item(16);
    let link = spiral_core::defects::DefectLink {
        cause: cause.clone(),
        evidence: 90,
        kind: LinkKind::FollowUp,
    };
    let first = escaped_defect_span(&link, "2026-12-12T11:00:00Z", FACTORY);
    let second = escaped_defect_span(&link, "2026-12-12T12:00:00Z", FACTORY);
    assert_eq!(first.id, second.id, "the id does not carry the ts");
}

// ---------------------------------------------------------- ledger facts

/// The cause issue's body the ledger reads: `attrs.body` of the newest
/// `issue_seen` span; the merged SHA: `attrs.sha` of the newest
/// `pr_merged`.
#[test]
fn the_issue_body_and_merged_sha_read_the_item_spans() {
    let cause = item(16);
    let spans = vec![
        fact(
            &cause,
            "2026-12-09T09:00:00Z",
            "issue_seen",
            serde_json::json!({"title": "the work", "body": "## Acceptance criteria\n- [ ] done"}),
        ),
        fact(
            &cause,
            "2026-12-10T11:00:00Z",
            "pr_merged",
            serde_json::json!({"pr": 44, "sha": "ba5eba11cafe"}),
        ),
        fact(
            &cause,
            "2026-12-10T12:00:00Z",
            "pr_merged",
            serde_json::json!({"pr": 45, "sha": "feedface1234"}),
        ),
    ];
    assert_eq!(
        issue_body(&spans).as_deref(),
        Some("## Acceptance criteria\n- [ ] done"),
        "the newest issue_seen's body"
    );
    assert_eq!(
        merged_sha(&spans).as_deref(),
        Some("feedface1234"),
        "the newest pr_merged's sha"
    );
    assert!(merged_sha(&[fact(
        &cause,
        "2026-12-09T09:00:00Z",
        "issue_seen",
        serde_json::json!({})
    )])
    .is_none());
}

//---------------------------------------------- the scorecard's escaped flag

/// `escaped` is true only on the run that carries the item's
/// `pr_merged` span, when the item has an `escaped_defect` span
/// (issue #35). A `reopened`-kind escape after the ship marks that ship
/// — the scorecard of the shipping run says escaped.
#[test]
fn the_shipping_runs_scorecard_reads_escaped() {
    let cause = item(16);
    let mut by_item = BTreeMap::new();
    by_item.insert(
        cause.clone(),
        vec![
            fact(
                &cause,
                "2026-12-10T11:00:00Z",
                "pr_merged",
                serde_json::json!({"pr": 44}),
            ),
            fact(
                &cause,
                "2026-12-11T08:00:00Z",
                "issue_reopened",
                serde_json::json!({}),
            ),
        ],
    );
    let views = views(&by_item);
    let links = link_defects(&views, &by_item, &[]);
    assert_eq!(links.len(), 1, "the reopen is a link");
    let span = escaped_defect_span(&links[0], "2026-12-11T09:00:00Z", FACTORY);
    by_item
        .get_mut(&cause)
        .expect("the item's spans")
        .push(span);
    let with_run: Vec<Span> = {
        let mut spans = vec![
            Span::new(
                span_id("daemon", "run:7:started"),
                "2026-12-10T09:00:00Z".into(),
                Some(cause.clone()),
                Some(7),
                Stage::Run,
                "run_started",
                "daemon",
                FACTORY,
                Default::default(),
            ),
            Span::new(
                span_id("daemon", "run:7:finished"),
                "2026-12-10T10:30:00Z".into(),
                Some(cause.clone()),
                Some(7),
                Stage::Run,
                "run_finished",
                "daemon",
                FACTORY,
                {
                    let mut map = serde_json::Map::new();
                    map.insert("status".into(), serde_json::json!("success"));
                    map
                },
            ),
        ];
        let mut facts = by_item.remove(&cause).expect("the item's spans");
        spans.append(&mut facts);
        spans
    };
    let cards = scorecards(&with_run);
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].run, 7);
    assert_eq!(cards[0].outcome, Outcome::Shipped);
    assert!(cards[0].escaped, "the shipping run is the escaped one");
    // Without an `escaped_defect` span on the item, the same run is not
    // an escaped one.
    let plain: Vec<Span> = with_run
        .iter()
        .filter(|span| span.kind != "escaped_defect")
        .cloned()
        .collect();
    let cards = scorecards(&plain);
    assert!(!cards[0].escaped);
}
