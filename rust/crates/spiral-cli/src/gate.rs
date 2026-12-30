//! `spiral gate` - the deterministic merge-gate tripwire's CLI face
//! (issue #235).
//!
//! ```text
//! spiral gate evaluate --root <dir> --base <ref> [--item owner/repo#issue] [--record] [--store <dir>] [--run <n>]
//! spiral gate apply --repo <owner/name> --pr <n> --sha <sha> --root <dir> --base <ref>
//!                  [--item owner/repo#issue] [--record] [--store <dir>] [--run <n>]
//! ```
//!
//! `evaluate` runs the PR-side work: the two git diffs of `--base`
//! (NUL-terminated name-status so non-ASCII names read exact, the
//! unified one for the content lines) are evaluated against the
//! committed `[merge_gate]` rules and printed as one JSON line. In
//! `enforce` mode a verdict with a fired rule exits 1 - the hold the
//! daemon reads before it proceeds, deterministic: no judge, no grace
//! window, no override. In `observe` mode the same verdict prints and
//! exits 0 - a rehearsal the operator promotes by looking at.
//!
//! `apply` is the GitHub side: the same evaluation, then the outcome
//! posted into the pull request - the gate comment (deduplicated by
//! its hidden marker: the first post, an update after), the outcome
//! labels (the prefix's stale members die first, today's apply), and
//! the trace spans (`merge_gate_evaluated` always under `--record`,
//! `merge_gate_observed` / `merge_gate_held` per mode). Every label
//! rides the reason comment naming the fired rule ids, so a reviewer
//! never meets a bare label (the reason rule).
//!
//! The evaluation itself is [`spiral_core::merge_gate`] - pure; this
//! module is the git / gh / store edge only (ADR-0001 D2).

use spiral_core::factory::MergeGateMode;
use spiral_core::merge_gate::{self, Diff};
use spiral_core::span::ItemRef;
use spiral_exec::github::{GhCli, GitHub};
use spiral_store::factory_files::load_factory;
use spiral_store::trace::{spiral_home, AppendStatus, TraceStore};
use std::path::{Path, PathBuf};

use crate::ingest::UNVERSIONED;
use crate::run;

/// The usage block for the two `spiral gate` subcommands.
pub const USAGE: &str = "usage: spiral gate evaluate --root <dir> --base <ref> [--item owner/repo#issue] [--record] [--store <dir>] [--run <n>]\n\nevaluate the pull request's diff (--base .. worktree) against the\ncommitted [merge_gate] rules; prints one JSON line: {\"mode\", \"head\",\n\"fired\", \"warnings\", \"labels\", \"spans_recorded\"}; exit 1 in enforce\nmode when a rule fires (the hold), 0 otherwise\n\nusage: spiral gate apply --repo <owner/name> --pr <n> --sha <sha> --root <dir> --base <ref> [--item owner/repo#issue] [--record] [--store <dir>] [--run <n>]\n\npost the same evaluation into the pull request: the gate comment\n(deduplicated on its hidden marker - first post, then update), the\noutcome labels (stale-prefix cleanup first), and the trace spans;\nexit 1 when a GitHub call failed\n";

/// The `spiral gate` entry point; `args` is everything after `gate`.
pub fn run(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("evaluate") => evaluate(&args[1..]),
        Some("apply") => apply(&args[1..]),
        _ => {
            eprintln!("spiral gate: expected 'evaluate' or 'apply'\n\n{USAGE}");
            2
        }
    }
}

/// One parsed flag set: the evaluation inputs, the item and run, the
/// record flag, the checkout root, the store home, and (apply) the
/// GitHub target.
struct Flags {
    root: PathBuf,
    base: Option<String>,
    item: Option<ItemRef>,
    record: bool,
    run: Option<u64>,
    store: Option<PathBuf>,
    repo: Option<String>,
    pr: Option<u64>,
    sha: Option<String>,
}

/// Parse one subcommand's flags. An unrecognized flag (or a missing
/// value) prints and returns `None`.
fn flags_of(sub: &str, input: &[String]) -> Option<Flags> {
    let mut flags = Flags {
        root: PathBuf::from("."),
        base: None,
        item: None,
        record: false,
        run: None,
        store: None,
        repo: None,
        pr: None,
        sha: None,
    };
    let mut i = 0;
    while i < input.len() {
        match input[i].as_str() {
            "--root" => flags.root = PathBuf::from(next_value(input, &mut i, "--root")?),
            "--base" => flags.base = Some(next_value(input, &mut i, "--base")?),
            "--record" => flags.record = true,
            "--run" => {
                let value = next_value(input, &mut i, "--run")?;
                match value.parse::<u64>() {
                    Ok(run_id) => flags.run = Some(run_id),
                    Err(_) => {
                        eprintln!("spiral gate: --run must be a run id");
                        return None;
                    }
                }
            }
            "--item" => {
                let value = next_value(input, &mut i, "--item")?;
                match ItemRef::parse(&value) {
                    Ok(item) => flags.item = Some(item),
                    Err(e) => {
                        eprintln!("spiral gate: {e}");
                        return None;
                    }
                }
            }
            "--store" => flags.store = Some(PathBuf::from(next_value(input, &mut i, "--store")?)),
            "--repo" => flags.repo = Some(next_value(input, &mut i, "--repo")?),
            "--pr" => {
                let value = next_value(input, &mut i, "--pr")?;
                match value.parse::<u64>() {
                    Ok(pr) => flags.pr = Some(pr),
                    Err(_) => {
                        eprintln!("spiral gate: --pr must be a pull-request number");
                        return None;
                    }
                }
            }
            "--sha" => flags.sha = Some(next_value(input, &mut i, "--sha")?),
            other => {
                eprintln!("spiral gate {sub}: unrecognized flag: {other}");
                return None;
            }
        }
        i += 1;
    }
    if sub == "apply" && (flags.repo.is_none() || flags.pr.is_none() || flags.sha.is_none()) {
        eprintln!("spiral gate apply: --repo, --pr and --sha are required\n\n{USAGE}");
        return None;
    }
    if flags.base.is_none() {
        eprintln!("spiral gate {sub}: --base <ref> is required\n\n{USAGE}");
        return None;
    }
    Some(flags)
}

/// Consume the value of a flag: `input[i]` names the flag, `input[i+1]`
/// is its value. Advances `i` to the value.
fn next_value(input: &[String], i: &mut usize, name: &str) -> Option<String> {
    match input.get(*i + 1) {
        Some(value) => {
            *i += 1;
            Some(value.clone())
        }
        None => {
            eprintln!("spiral: {name} requires a value");
            None
        }
    }
}

/// The store to append to: `--store <dir>`, or the standard home.
fn store_of(store: Option<PathBuf>) -> Result<TraceStore, String> {
    TraceStore::open(store.unwrap_or_else(spiral_home))
        .map_err(|e| format!("could not open the trace store: {e}"))
}

/// Run one git command of the checkout, its stdout trimmed; `None` when
/// git is missing or the command fails - an unreadable diff fails the
/// evaluation loudly (exit 1), never silently green.
fn git_output(root: &Path, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Parse the two git diff outputs (name-status `-z` first - the paths -
/// and the unified one - the content) through the pure module, with the
/// head sha stamped on.
fn git_diff_of(root: &Path, base: &str) -> Option<Diff> {
    let name_status = git_output(
        root,
        &["diff", "-M", "-z", "--name-status", "--no-color", base],
    )?;
    // The content is read as committed (issue #5159): no `-diff` or binary
    // attribute, external driver or textconv may hide or rewrite a line.
    let unified = git_output(
        root,
        &[
            "diff",
            "-M",
            "--no-color",
            "--text",
            "--no-ext-diff",
            "--no-textconv",
            base,
        ],
    )?;
    let mut diff =
        merge_gate::diff_from_files(&merge_gate::parse_name_status(&name_status), &unified);
    diff.head = git_output(root, &["rev-parse", "HEAD"]).unwrap_or_default();
    Some(diff)
}

/// The factory of a checkout; a definition problem exits 2 - a gate
/// over an invalid definition is not a gate.
fn factory_of(root: &Path) -> Result<spiral_core::factory::Factory, i32> {
    match load_factory(root) {
        Ok((factory, _, _)) => Ok(factory),
        Err(e) => {
            eprintln!("spiral gate: {}", e.errors.join("; "));
            Err(2)
        }
    }
}

/// The factory version for appended spans; "unversioned" with a stderr
/// warning when the checkout has no loadable definition, exactly as
/// `spiral ingest` stamps.
fn version_stamped(root: &Path) -> String {
    match load_factory(root) {
        Ok((_, _, version)) => version,
        Err(_) => {
            eprintln!(
                "spiral gate: warning: factory files could not be loaded; \
                 stamping spans as {UNVERSIONED:?}"
            );
            UNVERSIONED.to_string()
        }
    }
}

/// `--record` with no `--item` is a bad invocation in both
/// subcommands.
fn item_required(flags: &Flags) -> bool {
    flags.record && flags.item.is_none()
}

/// The prefix the labels answer to: the definition's, or the default.
fn prefix_of(gate: &spiral_core::factory::MergeGate) -> String {
    gate.label_prefix
        .clone()
        .unwrap_or_else(|| "gate-".to_string())
}

/// Append the gate's spans under `--record` (issue #235): the
/// `merge_gate_evaluated` span always, the observed or held one when a
/// rule fired. Returns how many landed new (a duplicate is the
/// idempotency guarantee, ADR-0001 D4, not counted).
fn record_spans(
    flags: &Flags,
    factory_version: &str,
    verdict: &merge_gate::Verdict,
    mode: MergeGateMode,
) -> usize {
    let Ok(store) = store_of(flags.store.clone()) else {
        eprintln!("spiral gate: could not open the trace store");
        return 0;
    };
    let ts = run::now_utc();
    let item = flags.item.clone();
    let mut spans = vec![merge_gate::evaluated_span(
        item.clone(),
        flags.run,
        &ts,
        factory_version,
        verdict,
        mode,
    )];
    if verdict.held() {
        spans.push(match mode {
            MergeGateMode::Enforce => {
                merge_gate::held_span(item, flags.run, &ts, factory_version, verdict)
            }
            _ => merge_gate::observed_span(item, flags.run, &ts, factory_version, verdict),
        });
    }
    let mut recorded = 0;
    for span in spans {
        match store.append(&span) {
            Ok(AppendStatus::Appended) => recorded += 1,
            Ok(AppendStatus::Duplicate) => {}
            Ok(AppendStatus::Superseded) => {}
            Err(e) => {
                eprintln!("spiral gate: could not append a gate span: {e}");
                break;
            }
        }
    }
    recorded
}

/// `spiral gate evaluate` - the hold's decision face.
fn evaluate(input: &[String]) -> i32 {
    let Some(flags) = flags_of("evaluate", input) else {
        return 2;
    };
    if item_required(&flags) {
        eprintln!("spiral gate: --record requires --item owner/repo#issue");
        return 2;
    }
    let factory = match factory_of(&flags.root) {
        Ok(factory) => factory,
        Err(code) => return code,
    };
    let base = flags.base.clone().unwrap_or_default();
    let Some(diff) = git_diff_of(&flags.root, &base) else {
        eprintln!("spiral gate: could not read the diff of {base}");
        return 1;
    };
    let verdict = merge_gate::evaluate(&factory.merge_gate, &diff);
    let mode = factory.merge_gate.mode;
    let prefix = prefix_of(&factory.merge_gate);
    let labels: Vec<String> = verdict
        .fired
        .iter()
        .map(|fired| merge_gate::rule_label(&prefix, &fired.id))
        .collect();
    let spans_recorded = if flags.record {
        record_spans(&flags, &version_stamped(&flags.root), &verdict, mode)
    } else {
        0
    };
    println!(
        "{}",
        serde_json::json!({
            "mode": merge_gate::mode_word(mode),
            "head": verdict.head,
            "fired": verdict.fired,
            "warnings": verdict.warnings,
            "advisories": verdict.advisories,
            "labels": labels,
            "spans_recorded": spans_recorded,
        })
    );
    match mode {
        // The hold: enforce exits 1 on a fired rule - the deterministic
        // answer no judge overrides.
        MergeGateMode::Enforce if verdict.held() => 1,
        _ => 0,
    }
}

/// `spiral gate apply` - the GitHub outcome face: the comment (deduped
/// on the marker), the labels (stale cleanup first), the spans.
fn apply(input: &[String]) -> i32 {
    let Some(flags) = flags_of("apply", input) else {
        return 2;
    };
    if item_required(&flags) {
        eprintln!("spiral gate: --record requires --item owner/repo#issue");
        return 2;
    }
    let factory = match factory_of(&flags.root) {
        Ok(factory) => factory,
        Err(code) => return code,
    };
    let base = flags.base.clone().unwrap_or_default();
    let Some(diff) = git_diff_of(&flags.root, &base) else {
        eprintln!("spiral gate: could not read the diff of {base}");
        return 1;
    };
    // `--sha` names the evaluated head: the marker's sha is the
    // caller's authority (the PR head the daemon knows); an absent
    // `rev-parse` falls to it, so the caller may also read the head
    // from the apply's JSON output.
    let head = flags.sha.clone().unwrap_or_else(|| diff.head.clone());
    let verdict = merge_gate::Verdict {
        head,
        ..merge_gate::evaluate(&factory.merge_gate, &diff)
    };
    let mode = factory.merge_gate.mode;
    let repo = flags.repo.clone().unwrap_or_default();
    let Some(pr) = flags.pr else {
        // Unreachable: flags_of enforces it; the checker wants its arm.
        return 2;
    };
    let prefix = prefix_of(&factory.merge_gate);
    let gh = GhCli::new();
    let outcome = github_outcome(&gh, &repo, pr, &verdict, mode, &prefix);
    if outcome.comment_failed {
        eprintln!("spiral gate: could not post the gate comment");
        return 1;
    }
    if flags.record {
        record_spans(&flags, &version_stamped(&flags.root), &verdict, mode);
    }
    println!("{}", apply_report(&verdict, mode, &outcome));
    0
}

/// The one JSON line `apply` prints.
fn apply_report(
    verdict: &merge_gate::Verdict,
    mode: MergeGateMode,
    outcome: &Outcome,
) -> serde_json::Value {
    serde_json::json!({
        "mode": merge_gate::mode_word(mode),
        "head": verdict.head,
        "fired": verdict.fired,
        "advisories": verdict.advisories,
        "comment_updated": outcome.comment_written,
        "labels_added": outcome.labels_added,
        "labels_removed": outcome.labels_removed,
        "labels": outcome.labels,
        "labels_error": outcome.labels_error,
    })
}

/// The GitHub-side outcome of one apply (issue #235): whether the
/// verdict's comment landed (posted fresh or edited in place), whether a
/// required post failed, the label churn, and the labels the fired
/// rules carried.
struct Outcome {
    /// Whether a gate comment landed - posted fresh or edited in place.
    /// `false` simply when nothing fired (a green gate is silence).
    comment_written: bool,
    /// Whether a *required* comment post failed (a verdict with fired
    /// rules must say so on the pull request - pitfall 8); the apply
    /// exits 1 on this.
    comment_failed: bool,
    labels_added: usize,
    labels_removed: usize,
    labels_error: bool,
    /// The labels today's fired rules apply, in evaluation order.
    labels: Vec<String>,
}

/// The GitHub edge of `apply` over any [`GitHub`] implementation: the
/// comment (deduplicated on its marker - update in place, never a
/// second gate comment), then the labels (the prefix's stale members
/// die before today's apply, each addition riding the reason comment).
/// Generic so the regressions run the exact code the `gh` face runs -
/// the `gh` process itself stays out of the tests (ADR-0001 D2).
///
/// A label read that fails is a skipped cleanup, recorded as
/// `labels_error` - the next re-run retries it; a comment post that
/// fails with fired rules is a failed apply (the hold must be loud).
fn github_outcome<G: GitHub>(
    gh: &G,
    repo: &str,
    pr: u64,
    verdict: &merge_gate::Verdict,
    mode: MergeGateMode,
    prefix: &str,
) -> Outcome {
    let mut outcome = Outcome {
        comment_written: false,
        comment_failed: false,
        labels_added: 0,
        labels_removed: 0,
        labels_error: false,
        labels: Vec::new(),
    };
    outcome.labels = verdict
        .fired
        .iter()
        .map(|fired| merge_gate::rule_label(prefix, &fired.id))
        .collect();

    // The comment: update in place when the marker already landed
    // (pitfall 3 - a re-run never posts a second gate comment); post
    // fresh when it did not; post nothing when no rule fired.
    if verdict.held() {
        let body = merge_gate::comment_body(verdict, mode);
        let written = match gh.comment_id_for(repo, pr, &verdict.marker()) {
            Ok(Some(comment_id)) => gh.edit_comment(repo, comment_id, &body).is_ok(),
            Ok(None) => gh.comment(repo, pr, &body).is_ok(),
            Err(_) => false,
        };
        outcome.comment_written = written;
        outcome.comment_failed = !written;
    }

    // The labels (pitfall 4 + 8): prefix-scoped stale cleanup first.
    match gh.issue_labels(repo, pr) {
        Ok(current) => {
            for label in &current {
                let stale =
                    merge_gate::is_gate_label(prefix, label) && !outcome.labels.contains(label);
                if stale && gh.remove_label(repo, pr, label).is_ok() {
                    outcome.labels_removed += 1;
                }
            }
            for label in &outcome.labels {
                if gh.add_label(repo, pr, label).is_ok() {
                    outcome.labels_added += 1;
                }
            }
        }
        Err(_) => outcome.labels_error = true,
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_core::merge_gate::Fired;
    use spiral_exec::github::FakeGitHub;

    const REPO: &str = "spiral/tests";
    const PR: u64 = 42;

    /// One fired rule with the id a test names, carrying its reason.
    fn fired(id: &str) -> Fired {
        Fired {
            id: id.to_string(),
            reason: format!("the {id} reason"),
            paths: vec![],
            hits: vec![],
            sizes: vec![],
        }
    }

    /// A verdict with the given fired rules on one head.
    fn verdict(ids: &[&str]) -> merge_gate::Verdict {
        merge_gate::Verdict {
            fired: ids.iter().map(|id| fired(id)).collect(),
            warnings: Vec::new(),
            head: "abc123".to_string(),
            advisories: Vec::new(),
        }
    }

    #[test]
    fn the_apply_report_carries_the_advisories() {
        let mut verdict = verdict(&[]);
        verdict.advisories = vec!["a personal file".to_string()];
        let outcome = github_outcome(
            &FakeGitHub::default(),
            "o/r",
            1,
            &verdict,
            MergeGateMode::Enforce,
            "gate-",
        );
        let report = apply_report(&verdict, MergeGateMode::Enforce, &outcome);
        assert_eq!(report["advisories"][0], "a personal file");
    }

    /// Neither a `-diff` attribute nor a NUL byte hides a line from the
    /// scan (issue #5159).
    #[test]
    fn attributes_and_binary_bytes_do_not_hide_added_lines() -> std::io::Result<()> {
        let root =
            std::env::temp_dir().join(format!("spiral-gate-text-diff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root)?;
        let git = |args: &[&str]| {
            let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
            git_output(&root, &[&identity[..], args].concat())
        };
        git(&["init", "-q"]);
        std::fs::write(root.join(".gitattributes"), "*.json -diff\n")?;
        git(&["add", "-A"]);
        git(&["commit", "-qm", "base"]);
        std::fs::write(root.join("a.json"), "hidden-by-attribute\n")?;
        std::fs::write(root.join("b.md"), "\0\nhidden-by-nul\n")?;
        git(&["add", "-A"]);
        let lines: Vec<String> = git_diff_of(&root, "HEAD")
            .into_iter()
            .flat_map(|diff| diff.files)
            .flat_map(|file| file.lines)
            .map(|(_, text)| text)
            .collect();
        let _ = std::fs::remove_dir_all(&root);
        for needle in ["hidden-by-attribute", "hidden-by-nul"] {
            assert!(
                lines.iter().any(|line| line == needle),
                "{needle}: {lines:?}"
            );
        }
        Ok(())
    }

    /// Whether exactly one comment of the PR carries `needle`.
    fn comments_with(gh: &FakeGitHub, needle: &str) -> usize {
        gh.comments()
            .iter()
            .filter(|call| call.body.contains(needle))
            .count()
    }

    /// Observe mode applies the labels and the observe comment: the
    /// first apply posts, the fake's readback answers the labels.
    #[test]
    fn first_apply_posts_the_comment_and_the_labels() {
        let gh = FakeGitHub::new();
        let outcome = github_outcome(
            &gh,
            REPO,
            PR,
            &verdict(&["frozen-paths", "oversized-diff"]),
            MergeGateMode::Observe,
            "gate-",
        );
        assert!(outcome.comment_written);
        assert!(!outcome.comment_failed);
        assert_eq!(
            outcome.labels,
            vec!["gate-frozen-paths", "gate-oversized-diff"]
        );
        assert_eq!(outcome.labels_added, 2);
        assert_eq!(
            gh.issue_labels(REPO, PR).ok(),
            Some(vec![
                "gate-frozen-paths".to_string(),
                "gate-oversized-diff".to_string()
            ])
        );
        assert_eq!(
            comments_with(
                &gh,
                "<!-- spiral:merge-gate v1 sha=abc123 rules=frozen-paths,oversized-diff -->"
            ),
            1
        );
    }

    /// A re-run with the same verdict edits the existing comment in
    /// place - the marker dedup (pitfall 3): still exactly one comment,
    /// the posted comment count flat.
    #[test]
    fn a_rerun_edits_in_place_and_never_posts_twice() {
        let gh = FakeGitHub::new();
        let first = github_outcome(
            &gh,
            REPO,
            PR,
            &verdict(&["frozen-paths"]),
            MergeGateMode::Enforce,
            "gate-",
        );
        assert!(first.comment_written);
        let posts_before = comments_with(&gh, "Merge gate");
        let second = github_outcome(
            &gh,
            REPO,
            PR,
            &verdict(&["frozen-paths"]),
            MergeGateMode::Enforce,
            "gate-",
        );
        assert!(second.comment_written);
        assert!(!second.comment_failed);
        assert_eq!(comments_with(&gh, "Merge gate"), posts_before);
        // The labels: the re-run's identical set adds nothing and
        // removes nothing - idempotent.
        assert_eq!(second.labels_added, 1);
        assert_eq!(second.labels_removed, 0);
    }

    /// The prefix's stale labels die before today's fresh apply (pitfall
    /// 4); the labels outside the prefix stay untouched.
    #[test]
    fn stale_prefix_labels_die_and_foreign_labels_survive() {
        let gh = FakeGitHub::new().with_issue_labels(
            REPO,
            PR,
            vec![
                "gate-stale-rule".to_string(),
                "operator-approved".to_string(),
            ],
        );
        let outcome = github_outcome(
            &gh,
            REPO,
            PR,
            &verdict(&["frozen-paths"]),
            MergeGateMode::Observe,
            "gate-",
        );
        assert_eq!(outcome.labels_removed, 1);
        assert_eq!(
            gh.issue_labels(REPO, PR).ok(),
            Some(vec![
                "operator-approved".to_string(),
                "gate-frozen-paths".to_string()
            ])
        );
    }

    /// A gh failure on the comment ride fails the outcome (the hold
    /// must be loud, pitfall 8's fail-hard side).
    #[test]
    fn a_failed_comment_is_a_failed_outcome() {
        let gh = FakeGitHub::new().with_failing_repo(REPO);
        let outcome = github_outcome(
            &gh,
            REPO,
            PR,
            &verdict(&["frozen-paths"]),
            MergeGateMode::Enforce,
            "gate-",
        );
        assert!(outcome.comment_failed);
        assert!(!outcome.comment_written);
    }

    /// The green verdict posts nothing and applies nothing (a green
    /// gate is silence) - not even a failed lookup can turn it into a
    /// failed apply.
    #[test]
    fn a_green_gate_is_silence() {
        let gh = FakeGitHub::new();
        let outcome = github_outcome(
            &gh,
            REPO,
            PR,
            &verdict(&[]),
            MergeGateMode::Observe,
            "gate-",
        );
        assert!(!outcome.comment_written);
        assert!(!outcome.comment_failed);
        assert_eq!(outcome.labels_added, 0);
        assert!(gh.comments().is_empty());
    }

    /// A failed label read that fails is a skipped cleanup, `labels_error`
    /// not a failed apply (a green verdict too: no comment failure in
    /// the way).
    #[test]
    fn a_failed_label_read_is_recorded_not_fatal() {
        let outcome = github_outcome(
            &FakeGitHub::new().with_failing_repo(REPO),
            REPO,
            PR,
            &verdict(&[]),
            MergeGateMode::Observe,
            "gate-",
        );
        assert!(outcome.labels_error);
        assert!(outcome.labels.is_empty());
        assert_eq!(outcome.labels_added, 0);
    }

    /// The `run` dispatch: unknown subcommands and missing flags exit 2.
    #[test]
    fn run_rejects_unknown_subcommands_and_missing_flags() {
        assert_eq!(run(&[]), 2);
        assert_eq!(run(&["wat".to_string()]), 2);
        assert_eq!(run(&["evaluate".to_string()]), 2);
        assert_eq!(
            run(&[
                "evaluate".to_string(),
                "--root".to_string(),
                ".".to_string()
            ]),
            2
        );
        assert_eq!(
            run(&[
                "apply".to_string(),
                "--base".to_string(),
                "master".to_string()
            ]),
            2
        );
    }

    /// A smoke test of the definition: the shipped `[merge_gate]`
    /// (observe) parses, validates, and its rule set covers the
    /// sensitive probes - the factory's own configuration keeps its
    /// glob gaps at none.
    #[test]
    fn the_shipped_factory_configures_an_observe_gate() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let gate = match load_factory(&root) {
            Ok((factory, _, _)) => factory.merge_gate,
            Err(errors) => panic!(
                "the shipped factory does not read: {}",
                errors.errors.join("; ")
            ),
        };
        assert_eq!(merge_gate::mode_word(gate.mode), "observe");
        assert!(!gate.rules.is_empty());
        assert!(merge_gate::glob_gap_warnings(&gate).is_empty());
    }
}
