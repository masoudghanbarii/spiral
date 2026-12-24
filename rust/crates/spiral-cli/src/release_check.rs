//! `spiral release-check` (ADR-0001 D7, issue #33) — the release policy
//! of one target, printed as one JSON line and no effect performed:
//!
//! ```text
//! spiral release-check <owner/repo>
//! ```
//!
//! The decision is the pure `spiral_core::release::release_decision`,
//! fed from the trace store's fold and the factory: GitHub is read
//! (`default_branch_ci`, `pr_files`, `releases`) but nothing is written
//! — no `create_release`, no span. `{"decision":"ship", …}` or
//! `{"decision":"hold","reasons":[…]}` with exit 0; a bad argument, an
//! unreadable factory or an unknown target exits 2.
use spiral_core::factory::{Factory, Target};
use spiral_core::release::{release_decision, ReleaseDecision, ReleaseInput, SOAK_PASSED};
use spiral_core::span::{ItemRef, Span};
use spiral_core::state::{ItemState, ItemView};
use spiral_exec::github::{GhCli, GitHub};
use spiral_store::factory_files::load_factory;
use spiral_store::trace::{spiral_home, TraceStore};
use std::collections::BTreeMap;

/// How many published releases the tag read asks for (issue #33): the
/// newest ones, oldest last, are the next tag's material — gh lists
/// newest first, so the ceiling covers the highest number in practice.
/// The factory's own release cadence is far below this.
pub(crate) const RELEASE_TAG_LIMIT: usize = 30;

/// `spiral release-check`: the CLI entry point. `--` flags are
/// rejected — the command takes exactly one argument, the repo.
pub fn run(flags: &[String]) -> i32 {
    let mut repo: Option<&String> = None;
    for flag in flags {
        if flag.starts_with("--") {
            eprintln!(
                "spiral release-check: unrecognized flag: {flag}\n\nusage: spiral release-check <owner/repo>"
            );
            return 2;
        }
        if repo.is_some() {
            eprintln!(
                "spiral release-check: expected one repo, got several\n\nusage: spiral release-check <owner/repo>"
            );
            return 2;
        }
        repo = Some(flag);
    }
    let Some(repo) = repo else {
        eprintln!(
            "spiral release-check: expected the repo\n\nusage: spiral release-check <owner/repo>"
        );
        return 2;
    };

    // The factory. An invalid factory is a configuration problem (the
    // reactor loop's rule): print it and exit 2.
    let (factory, _) = match load_factory(std::path::Path::new(".")) {
        Ok((factory, _invariants, version)) => (factory, version),
        Err(e) => {
            eprintln!("spiral release-check: {e}");
            return 2;
        }
    };
    let Some(target) = factory.target.iter().find(|target| target.repo == *repo) else {
        eprintln!("spiral release-check: no target {repo} in the factory");
        return 2;
    };

    // The trace store and its fold, the span history, the read-only
    // GitHub view — all reads; the command performs no effect.
    let store = match TraceStore::open(spiral_home()) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("spiral release-check: could not open the trace store: {e}");
            return 1;
        }
    };
    let views = match views(&store) {
        Ok(views) => views,
        Err(e) => {
            eprintln!("spiral release-check: could not fold work items: {e}");
            return 1;
        }
    };
    let (_, spans) = crate::run::action_history(&store);
    let gh = GhCli::new();
    let now = crate::run::now_utc();

    let (decision, _target_sha) = decision_of_target(&factory, target, &gh, &views, &spans, &now);
    // One JSON line on stdout: a `Ship` or the `Hold`'s reasons. The
    // exit code is 0 either way — the answer is the report, not a
    // check result.
    println!("{}", decision_json(&decision));
    0
}

/// The decision as its one-line JSON (the serde form: `decision` of
/// `ship`/`hold` with the payload).
pub(crate) fn decision_json(decision: &ReleaseDecision) -> String {
    serde_json::to_string(decision).unwrap_or_default()
}

/// Fold every item of the store, in the reader's order — the batch
/// fetch's one pass (issue #179): the same views the per-item loop
/// folded, minus the per-item queries.
fn views(store: &TraceStore) -> std::io::Result<Vec<(ItemRef, ItemView)>> {
    let batch = store.read_all_items()?;
    let (spans_by_item, _) = batch.into_spans();
    let folded = spiral_core::state::fold_batch(&spans_by_item);
    Ok(folded.into_iter().collect())
}

/// The release decision of one target, read from the store's fold, the
/// span history and the factory, through `gh` — and the default branch
/// head the CI answer named, which a `Ship` publishes against (the
/// decision itself is sha-free; the executor's action carries it).
///
/// Pure reads: `default_branch_ci`, `pr_files`, `releases`. A failed
/// read degrades — CI to `unknown`, the changed files and the tags to
/// empty — never to an error: a target whose reads half-fail still
/// gets its whole answer, as the fold's readers do. Nothing is written.
///
/// A target with no candidate answers before any GitHub read — there
/// is nothing that a read could change, and `spiral release-check` and
/// the reactor loop stay free of `gh` calls while nothing waits to
/// ship: the no-candidate reason is the decision's whole answer then.
pub(crate) fn decision_of_target(
    factory: &Factory,
    target: &Target,
    gh: &dyn GitHub,
    views: &[(ItemRef, ItemView)],
    spans: &[Span],
    now: &str,
) -> (ReleaseDecision, String) {
    // The candidates of this repo, `Merged` and unreleased, in item
    // order — the same filter the pure decision applies, so the
    // `changed_files` read only asks the GitHub reads it needs.
    let candidates: Vec<&(ItemRef, ItemView)> = views
        .iter()
        .filter(|(item, view)| item_ref_repo(item) == target.repo && is_candidate(view))
        .collect();
    if candidates.is_empty() {
        return (
            ReleaseDecision::Hold {
                reasons: vec![format!(
                    "no merged and unreleased item for target {}",
                    target.repo
                )],
            },
            String::new(),
        );
    }

    let (ci, target_sha) = gh
        .default_branch_ci(&target.repo, &target.default_branch)
        .unwrap_or_else(|_| ("unknown".into(), String::new()));

    // The files each candidate's pull request changed, for the
    // soak-path matching.
    let mut changed_files: BTreeMap<ItemRef, Vec<String>> = BTreeMap::new();
    for (item, view) in candidates {
        if let Some(pr) = view.pr {
            let files = gh.pr_files(&target.repo, pr).unwrap_or_default();
            changed_files.insert(item.clone(), files);
        }
    }

    // The soaked items of this repo, from their `soak_passed` spans.
    let soaked_items: Vec<ItemRef> = spans
        .iter()
        .filter(|span| span.kind == SOAK_PASSED && item_in_repo(span.item.as_ref(), &target.repo))
        .filter_map(|span| span.item.clone())
        .collect();

    // The last rollback of this repo: the newest `rolled_back` span's
    // timestamp, or none. `ts_key` orders the comparison; `None` sorts
    // below `Some`, so a span with an unreadable ts never wins the most
    // recent slot.
    let last_rollback_ts: Option<String> = spans
        .iter()
        .filter(|span| span.kind == "rolled_back" && item_in_repo(span.item.as_ref(), &target.repo))
        .max_by_key(|span| span.ts_key())
        .map(|span| span.ts.clone());

    // The published tags, any form (`next_tag` parses).
    let existing_tags: Vec<String> = match gh.releases(&target.repo, RELEASE_TAG_LIMIT) {
        Ok(releases) => releases.into_iter().map(|release| release.tag).collect(),
        Err(_) => Vec::new(),
    };

    let input = ReleaseInput {
        target: target.clone(),
        views: views.to_vec(),
        default_branch_ci: ci,
        last_rollback_ts,
        changed_files,
        soaked_items,
        existing_tags,
        now: now.to_string(),
    };
    (release_decision(&input, factory), target_sha)
}

/// Whether `view` is a release candidate: `Merged` and the fold still
/// raising `unreleased`. Mirrors the pure decision's filter (the
/// `changed_files` gather must read the same set).
fn is_candidate(view: &ItemView) -> bool {
    view.unreleased && view.state == Some(ItemState::Merged)
}

/// The `owner/repo` half of an [`ItemRef`].
fn item_ref_repo(item: &ItemRef) -> String {
    format!("{}/{}", item.owner, item.repo)
}

/// Whether the span's item (when the span carries one) belongs to
/// `repo` — the spans an unowned item produced never count for a
/// target's policy.
fn item_in_repo(item: Option<&ItemRef>, repo: &str) -> bool {
    item.map(|item| item_ref_repo(item) == repo)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_core::verify::Overall;
    use spiral_exec::github::FakeGitHub;

    use serde_json::{json, Value};

    /// A `Ship`'s JSON line: the tag, the items, the notes.
    #[test]
    fn decision_json_ships_one_lines() {
        let item: ItemRef = "octo/sp#7".parse().expect("owner/repo#issue");
        let ship = ReleaseDecision::Ship {
            tag: "v0.1.0".into(),
            items: vec![item],
            notes: "- octo/sp#7".into(),
        };
        let value: Value = serde_json::from_str(&decision_json(&ship)).expect("the JSON parses");
        assert_eq!(value["decision"], json!("ship"));
        assert_eq!(value["tag"], json!("v0.1.0"));
        assert_eq!(value["items"], json!(["octo/sp#7"]));
        assert_eq!(value["notes"], json!("- octo/sp#7"));

        let hold = ReleaseDecision::Hold {
            reasons: vec!["no merged and unreleased item for target octo/sp".into()],
        };
        let value: Value = serde_json::from_str(&decision_json(&hold)).expect("the JSON parses");
        assert_eq!(value["decision"], json!("hold"));
        assert_eq!(
            value["reasons"],
            json!(["no merged and unreleased item for target octo/sp"])
        );
    }

    /// The target gather: a soak_path touch without a soak holds, the
    /// same item soaked ships, and the head sha rides out for the
    /// publisher. Nothing is written to GitHub (`releases_created`
    /// stays empty) — `release-check` performs no effect.
    #[test]
    fn decision_of_target_soak_and_no_effects() {
        let item: ItemRef = "octo/sp#7".parse().expect("owner/repo#issue");
        let gh = FakeGitHub::new()
            .with_branch_ci("octo/sp", "master", "success", "abc123")
            .with_files("octo/sp", 5, vec!["nyx-agent/src/a.rs".into()]);
        let factory = crate::run::test_factory();
        let target = factory.target[0].clone();
        // A merged, unreleased item, whose PR changed a soak path.
        let view = merged_unreleased(&item, Some(5));
        let views = vec![(item.clone(), view)];
        // Sober span history: one merge, no soak span.
        let spans = vec![Span::new(
            spiral_core::span::span_id("spiral", "merged:1"),
            "2026-12-10T10:00:00Z".into(),
            Some(item.clone()),
            Some(3),
            spiral_core::span::Stage::Merge,
            "pr_merged",
            "ingest",
            "v3",
            serde_json::Map::new(),
        )];

        let (decision, sha) = decision_of_target(&factory, &target, &gh, &views, &spans, NOW);
        assert_eq!(sha, "abc123");
        let ReleaseDecision::Hold { reasons } = decision else {
            panic!("an unsoaked soak touch holds");
        };
        assert!(
            reasons.iter().any(|reason| reason.contains("soak path")),
            "the soak reason is named: {reasons:?}"
        );

        // Soaked now: the same gather ships — and recorded no GitHub
        // write, no release creation, no comment, no status.
        let soaked = vec![Span::new(
            spiral_core::span::span_id("spiral", "soak:1"),
            "2026-12-10T11:00:00Z".into(),
            Some(item.clone()),
            Some(3),
            spiral_core::span::Stage::Release,
            "soak_passed",
            "ingest",
            "v3",
            serde_json::Map::new(),
        )];
        let mut spans = spans;
        spans.extend(soaked);
        let (decision, _) = decision_of_target(&factory, &target, &gh, &views, &spans, NOW);
        let ReleaseDecision::Ship { tag, items, notes } = decision else {
            panic!("a soaked candidate ships");
        };
        assert_eq!(tag, "v0.1.0");
        assert_eq!(items, vec![item.clone()]);
        assert_eq!(notes, "- octo/sp#7");
        assert!(gh.releases_created().is_empty());
        assert!(gh.statuses().is_empty());
        assert!(gh.comments().is_empty());
    }

    /// A rollback inside the quiet window holds; outside it, ships.
    #[test]
    fn decision_of_target_reads_the_quiet_window() {
        let item: ItemRef = "octo/sp#7".parse().expect("owner/repo#issue");
        let gh = FakeGitHub::new()
            .with_branch_ci("octo/sp", "master", "success", "abc123")
            .with_releases(
                "octo/sp",
                vec![spiral_exec::github::Release::new(
                    "v1.2.3",
                    "2026-12-01T00:00:00Z",
                    None,
                )],
            );
        let factory = crate::run::test_factory();
        let target = factory.target[0].clone();
        let views = vec![(item.clone(), merged_unreleased(&item, None))];

        // The rollback two minutes before now: inside the 5-minute
        // window, the reason names it.
        let rollback = vec![Span::new(
            spiral_core::span::span_id("spiral", "rollback:1"),
            "2026-12-10T09:58:00Z".into(),
            Some(item.clone()),
            Some(3),
            spiral_core::span::Stage::Deploy,
            "rolled_back",
            "ingest",
            "v3",
            serde_json::Map::new(),
        )];
        let (decision, _) = decision_of_target(&factory, &target, &gh, &views, &rollback, NOW);
        match decision {
            ReleaseDecision::Hold { reasons } => assert!(
                reasons.iter().any(|reason| reason.contains("quiet")),
                "the quiet-window reason is named: {reasons:?}"
            ),
            _ => panic!("a rolled-back pass holds"),
        }

        // Ten minutes before: shipped, and the tag is `v1.2.3`'s next.
        let rollback: Vec<Span> = rollback
            .into_iter()
            .map(|mut span| {
                span.ts = "2026-12-10T09:50:00Z".into();
                span
            })
            .collect();
        let (decision, _) = decision_of_target(&factory, &target, &gh, &views, &rollback, NOW);
        match decision {
            ReleaseDecision::Ship { tag, .. } => assert_eq!(tag, "v1.2.4"),
            _ => panic!("a quiet window long past ships"),
        }
    }

    /// The CLI entry point rejects unknown flags and a missing repo
    /// before anything loads — no factory read, no GitHub call.
    #[test]
    fn release_check_entry_point_rejects_bad_args() {
        assert_eq!(run(&["--not-a-flag".into()]), 2);
        assert_eq!(run(&[]), 2);
        assert_eq!(run(&["octo/sp".into(), "octo/other".into()]), 2);
    }

    /// The CI read failing reads as `unknown`, which holds the release
    /// with the CI reason — never an effect, never a crash.
    #[test]
    fn decision_of_target_ci_failure_holds() {
        let item: ItemRef = "octo/sp#1".parse().expect("owner/repo#issue");
        let gh = FakeGitHub::new().with_failing_repo("octo/bad");
        let factory = crate::run::test_factory();
        let target = factory.target[0].clone();
        let views = vec![(item.clone(), merged_unreleased(&item, None))];
        let (decision, sha) = decision_of_target(&factory, &target, &gh, &views, &[], NOW);
        assert!(sha.is_empty());
        match decision {
            ReleaseDecision::Hold { reasons } => assert!(
                reasons.iter().any(|r| r.contains("CI")),
                "the CI reason is named: {reasons:?}"
            ),
            _ => panic!("an unreadable CI holds"),
        }
    }

    /// A target with no candidate answers before any read: `gh.calls()`
    /// stays at zero — the `gh`-free contract `spiral release-check`
    /// and the reactor loop carry while nothing waits to ship (the
    /// binary contract test relies on it: no read, no process, no
    /// network).
    #[test]
    fn a_target_without_candidates_reads_nothing_from_github() {
        let gh = FakeGitHub::new();
        let factory = crate::run::test_factory();
        let target = factory.target[0].clone();

        let (decision, sha) = decision_of_target(&factory, &target, &gh, &[], &[], NOW);
        assert_eq!(sha, "", "no read, no sha to publish against");
        match decision {
            ReleaseDecision::Hold { reasons } => {
                assert_eq!(reasons.len(), 1, "the no-candidate reason alone");
                assert!(reasons[0].contains("no merged and unreleased item"));
            }
            _ => panic!("a target with nothing to ship holds"),
        }
        assert_eq!(gh.calls(), 0, "no candidate, no read");
    }

    /// `2026-12-10T10:00:00Z`, the `now` of the decision tests.
    const NOW: &str = "2026-12-10T10:00:00Z";

    /// A merged, unreleased view of `item`, with `pr` and a head sha,
    /// whose latest verdict is `pass`.
    fn merged_unreleased(item: &ItemRef, pr: Option<u64>) -> ItemView {
        ItemView {
            item: Some(item.clone()),
            state: Some(ItemState::Merged),
            pr,
            head_sha: Some("abc123".into()),
            unreleased: true,
            verdict: Some(Overall::Pass),
            last_ts: Some(NOW.into()),
            ..ItemView::default()
        }
    }
}
