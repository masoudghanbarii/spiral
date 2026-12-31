//! `spiral analyze` - the engine analysis (ADR-0001 D8, issue #37). One
//! pass of the hill-climbing loop's analysis step:
//!
//!   1. load the factory (an invalid one exits 2, like `spiral run`),
//!   2. open the trace store,
//!   3. the window - the spans of the last `improve.window_items` items -
//!      its failure signatures counted and ordered,
//!   4. the open improvement issues of every target read by label, their
//!      signature hashes parsed from the marker lines,
//!   5. the candidates: min_count reached, not already open, under
//!      `improve.max_open`,
//!   6. per candidate the rendered `factory/prompts/analysis.md` prompt
//!      carried to the agent chain, the answer parsed into a proposal and
//!      validated,
//!   7. the proposal opened as a `factory-improvement`-labelled issue -
//!      under the improve capability's effective mode, so a shadowed
//!      analysis rehearses and an off one acts on nothing - and the
//!      counts appended as one `analysis_run` span.
//!
//! A project with a `spiral.factory.yaml` shows it to the agent. An answer
//! that carries a new text of it opens no issue: it is kept in
//! `<home>/proposals/` until a person approves it in the app (#4959 W91).
//!
//! `--dry-run` walks the whole flow but performs no effect and appends no
//! span: it prints what the pass found and what it would have opened.
//! `spiral run` reuses [`analyze_pass`] for its at-most-once-per-
//! `every_hours` hook.

use spiral_core::action_catalog::RunContext;
use spiral_core::decide::{Action, Capability};
use spiral_core::factory::Factory;
use spiral_core::factory_line::{check, proposal as line_change, FILE_NAME};
use spiral_core::signatures::{self, AnalysisCounts, Proposal};
use spiral_core::span::Span;
use spiral_exec::agent::{AgentRunner, OpenCodeRunner, VERIFIER_TIMEOUT_SECS};
use spiral_exec::executor::{self, Outcome};
use spiral_exec::github::{GhCli, GitHub};
use spiral_exec::prober::CurlProber;
use spiral_store::factory_files::{load_analysis_prompt, load_factory};
use spiral_store::line_proposals;
use spiral_store::trace::{spiral_home, TraceStore};
use std::collections::BTreeSet;
use std::path::Path;

/// The most signatures one analysis pass reports (`top_signatures`
/// limit): the distinct failures of the window cannot outgrow this -
/// a window holds the spans of `improve.window_items` items.
const TOP_LIMIT: usize = 4096;

/// Run the analysis command; returns the process exit code.
pub fn run(flags: &[String]) -> i32 {
    let mut dry_run = false;
    for flag in flags {
        match flag.as_str() {
            "--dry-run" => {
                if dry_run {
                    eprintln!("spiral: --dry-run given twice");
                    return 2;
                }
                dry_run = true;
            }
            other => {
                eprintln!("spiral analyze: unrecognized flag: {other}");
                return 2;
            }
        }
    }
    let (factory, factory_version) = match load_factory(Path::new(".")) {
        Ok((factory, _invariants, version)) => (factory, version),
        Err(e) => {
            eprintln!("spiral analyze: {e}");
            return 2;
        }
    };
    let store = match TraceStore::open(spiral_home()) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("spiral analyze: could not open the trace store: {e}");
            return 1;
        }
    };
    let gh = GhCli::new();
    let agent = OpenCodeRunner::from_home(&spiral_home());
    let now = crate::run::now_utc();
    let counts = analyze_pass(
        &store,
        &gh,
        &agent,
        &factory,
        &factory_version,
        &now,
        dry_run,
    );
    println!("{}", json_line(&counts, &now));
    0
}

/// The command's one JSON summary line.
fn json_line(counts: &AnalysisCounts, now: &str) -> serde_json::Value {
    serde_json::json!({
        "ts": now,
        "dry_run": counts.dry_run,
        "items": counts.items,
        "spans": counts.spans,
        "signatures": counts.signatures,
        "candidates": counts.candidates,
        "opened": counts.opened,
        "shadow": counts.shadow,
        "failed": counts.failed,
        "unusable": counts.unusable,
        "rejected": counts.rejected,
    })
}

/// One analysis pass (issue #37), the whole flow in one reusable step -
/// `spiral analyze` and the `spiral run` hook call it. The counts land
/// in the `analysis_run` span the pass appends (not in a dry run); the
/// store, the `gh` effect and the agent ride in as parameters. Errors
/// of one candidate, one read or one append are logged and the pass
/// carries on (per-item isolation, ADR-0001 D5).
pub(crate) fn analyze_pass(
    store: &TraceStore,
    gh: &dyn GitHub,
    agent: &dyn AgentRunner,
    factory: &Factory,
    factory_version: &str,
    now: &str,
    dry_run: bool,
) -> AnalysisCounts {
    analyze_pass_in(
        Path::new("."),
        store,
        gh,
        agent,
        (factory, factory_version),
        now,
        dry_run,
    )
}

/// The factory line of the project in `dir`, the signatures it already has a
/// proposal for, and the project's name. `None` when there is no line that
/// reads clean: a broken or secret-bearing file is not sent to an agent.
struct LineHere {
    project: String,
    text: String,
    proposed: BTreeSet<String>,
}

impl LineHere {
    fn read(dir: &Path, home: &Path) -> Option<LineHere> {
        let text = std::fs::read_to_string(dir.join(FILE_NAME)).ok()?;
        check::read(&text).ok()?;
        let project = spiral_exec::connect::project_of(dir).ok()?;
        let kept = match line_proposals::all(home) {
            Ok(all) => all.proposals,
            Err(e) => {
                eprintln!("spiral analyze: could not read the line's proposals: {e}");
                return None;
            }
        };
        // An applied one may be proposed again if the failure comes back.
        let proposed = kept
            .into_iter()
            .filter(|one| one.project == project && one.applied.is_none())
            .map(|one| one.signature)
            .collect();
        Some(LineHere {
            project,
            text,
            proposed,
        })
    }

    /// What the prompt says about the line.
    fn ask(&self) -> String {
        format!(
            "\n## The factory line\n\nThis project's {FILE_NAME}, as data:\n\n```yaml\n{}\n```\n\n\
             When the smallest durable fix is a change of this file, add the key \
             `factory_yaml` to your object: the whole new text of the file, comments \
             kept, with `paths` [\"{FILE_NAME}\"]. A person decides whether it is applied. \
             Only the `instructions`, `title` or `note` of a step that is no gate, review, \
             approval, merge or release may change; steps, routes, conditions and secrets \
             stay as they are, and a limit may only get lower. Otherwise leave the key out.\n",
            self.text
        )
    }
}

/// [`analyze_pass`] for the project in `dir`.
fn analyze_pass_in(
    dir: &Path,
    store: &TraceStore,
    gh: &dyn GitHub,
    agent: &dyn AgentRunner,
    (factory, factory_version): (&Factory, &str),
    now: &str,
    dry_run: bool,
) -> AnalysisCounts {
    let mut counts = AnalysisCounts {
        dry_run,
        ..AnalysisCounts::default()
    };
    // The prompt: a missing file renders the empty template and every
    // candidate's run fails once per pass until it is restored - the
    // verifier's rule of issue #29.
    let template = match load_analysis_prompt(dir) {
        Ok(text) => text,
        Err(e) => {
            eprintln!("spiral analyze: could not read factory/prompts/analysis.md: {e}");
            String::new()
        }
    };
    // The span history - every item's and the fleet's - and the settled
    // action keys it carries (the second-run guard).
    let (done_keys, spans) = crate::run::action_history(store);

    // 1. The window and its signatures.
    let window = signatures::window_spans(&spans, factory.improve.window_items as usize);
    counts.items = window
        .iter()
        .filter_map(|span| span.item.as_ref())
        .collect::<BTreeSet<_>>()
        .len();
    counts.spans = window.len();
    let top = signatures::top_signatures(&window, TOP_LIMIT);
    counts.signatures = top.len();

    // 2. The open improvement issues per target, their marker hashes.
    let mut open_hashes: Vec<String> = Vec::new();
    for target in &factory.target {
        match gh.open_issues_with_label(&target.repo, signatures::IMPROVE_LABEL) {
            Ok(issues) => {
                for issue in issues {
                    let Some(body) = issue.body.as_deref().and_then(signatures::marker_hash) else {
                        continue;
                    };
                    open_hashes.push(body);
                }
            }
            Err(e) => {
                eprintln!("spiral analyze: open issues of {}: {e}", target.repo);
            }
        }
    }

    // 3. The candidates.
    let candidates = signatures::candidates(&top, &open_hashes, &factory.improve);
    counts.candidates = candidates.len();
    let target_names: Vec<String> = factory.target.iter().map(|t| t.repo.clone()).collect();
    let mode = crate::run::effective_mode(factory, Capability::Improve, &spans);

    // The experiment ledger's gate (issue #38): while an improvement
    // experiment is in trial, this pass opens no new improvement issue -
    // the fleet judges one change at a time, and a signature proposed
    // mid-trial would not be measurable. The counting above and the
    // `analysis_run` span below are unaffected.
    let gate_open = spiral_core::experiment::can_start(&ledger_of(&spans));
    if !gate_open {
        eprintln!(
            "spiral analyze: an improvement experiment is in trial; the pass opens no issue (issue #38)"
        );
    }

    let line = LineHere::read(dir, store.home());
    for candidate in &candidates {
        if !gate_open {
            continue; // the gate: one change is being judged already
        }
        if line
            .as_ref()
            .is_some_and(|line| line.proposed.contains(&candidate.hash))
        {
            continue; // a person has it, or has said no
        }
        // The candidate's sample spans, in window order (the ids top
        // gave are store order; up to five either way).
        let ids: BTreeSet<&str> = candidate.sample_ids.iter().map(String::as_str).collect();
        let samples: Vec<Span> = window
            .iter()
            .filter(|span| ids.contains(span.id.as_str()))
            .cloned()
            .collect();
        let prompt = signatures::render_analysis_prompt(
            &template,
            &candidate.signature,
            candidate.count,
            &samples,
            &target_names,
        );
        let prompt = match &line {
            Some(line) => prompt + &line.ask(),
            None => prompt,
        };
        // The model chain, first model first, one fallback after it -
        // the verifier's rule; only an unusable answer hands over. The
        // workspace's effective chain (issue #199): the committed
        // switch source takes the head slot on the enrolled flag-on
        // path.
        let effective_chain = crate::run::effective_chain(factory);
        let chain: Vec<&String> = effective_chain.iter().take(2).collect();
        let mut proposal: Option<Proposal> = None;
        let mut new_line: Option<String> = None;
        for (n, model) in chain.iter().enumerate() {
            let last = n + 1 == chain.len();
            match agent.complete(&prompt, model, VERIFIER_TIMEOUT_SECS) {
                Ok(answer) => match parse_proposal(&answer) {
                    Some(parsed) => {
                        proposal = Some(parsed);
                        new_line = parse_line_change(&answer);
                        break;
                    }
                    None => {
                        if last {
                            counts.unusable += 1;
                            eprintln!(
                                "spiral analyze: unusable answer from {model} for {}",
                                candidate.hash
                            );
                        }
                    }
                },
                Err(e) => {
                    if last {
                        counts.unusable += 1;
                        eprintln!(
                            "spiral analyze: agent run failed for {}: {e}",
                            candidate.hash
                        );
                    }
                }
            }
        }
        let Some(proposal) = proposal else {
            // Unusable answers open nothing and count in the
            // `analysis_run` span's `unusable`.
            continue;
        };
        if let Err(e) = signatures::validate_proposal(&proposal, factory) {
            counts.rejected += 1;
            if let (false, Some(path)) = (dry_run, signatures::frozen_path(&proposal, factory)) {
                let mut blocked =
                    signatures::proposal_blocked_span(&proposal, path, now, factory_version);
                blocked
                    .attrs
                    .insert("signature".into(), candidate.hash.clone().into());
                // The same stop of the same signature is one fact, however
                // many passes meet it.
                let same = |old: &Span| {
                    old.kind == blocked.kind
                        && ["signature", "repo", "path"]
                            .iter()
                            .all(|key| old.attrs.get(*key) == blocked.attrs.get(*key))
                };
                if !spans.iter().any(same) {
                    if let Err(e) = store.append(&blocked) {
                        eprintln!("spiral analyze: could not append proposal_blocked span: {e}");
                    }
                }
            }
            eprintln!(
                "spiral analyze: rejected proposal for {}: {e}",
                candidate.hash
            );
            continue;
        }
        if let (Some(line), Some(text)) = (&line, new_line) {
            if text != line.text {
                let found = LineChange {
                    line,
                    candidate,
                    proposal: &proposal,
                    text: &text,
                };
                propose_line(&found, store, factory, mode, now, &mut counts);
                continue;
            }
        }
        let title = proposal.title.clone();
        let body = signatures::proposal_issue_body(&proposal, candidate);
        let action = Action::OpenImprovementIssue {
            repo: proposal.target_repo.clone(),
            title,
            body,
            dedupe: candidate.hash.clone(),
        };
        if dry_run {
            println!(
                "{}",
                serde_json::json!({
                    "would_open": true,
                    "signature": candidate.signature,
                    "hash": candidate.hash,
                    "count": candidate.count,
                    "repo": proposal.target_repo,
                    "title": proposal.title,
                    "mode": mode.to_string(),
                })
            );
            continue;
        }
        // A key settled by an earlier pass is not re-executed - the
        // same rule the release decisions go through; the executor
        // re-checks the store either way.
        if done_keys.contains(&action.key()) {
            continue;
        }
        match executor::execute(
            &action,
            &RunContext::guarded(mode, crate::run::factory_scope(factory)),
            store,
            gh,
            agent,
            &CurlProber::new(),
            "",
            &effective_chain,
            now,
            factory_version,
            None,
        ) {
            Outcome::Done => counts.opened += 1,
            Outcome::Shadow => counts.shadow += 1,
            Outcome::Failed => counts.failed += 1,
            Outcome::Skipped => {}
        }
    }

    // The `analysis_run` fact - a dry run appends nothing.
    if !dry_run {
        let mut ran = signatures::analysis_run_span(&counts, now, factory_version);
        ran.attrs.insert("repos".into(), target_names.into());
        if let Err(e) = store.append(&ran) {
            eprintln!("spiral analyze: could not append analysis_run span: {e}");
        }
    }
    counts
}

/// The new text of the factory line an answer carries, when it does.
fn parse_line_change(answer: &str) -> Option<String> {
    let text = answer.trim();
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    let value: serde_json::Value = serde_json::from_str(text.get(start..=end)?).ok()?;
    let new = value.get("factory_yaml")?.as_str()?;
    (!new.trim().is_empty()).then(|| new.to_string())
}

/// A new text of the line, and the failure and answer it came from.
struct LineChange<'a> {
    line: &'a LineHere,
    candidate: &'a signatures::SignatureCount,
    proposal: &'a Proposal,
    text: &'a str,
}

/// Keep a proposed line for a person to decide on. It has no effect on the
/// project, and a shadowed or off capability keeps none.
fn propose_line(
    found: &LineChange,
    store: &TraceStore,
    factory: &Factory,
    mode: spiral_core::factory::Mode,
    now: &str,
    counts: &mut AnalysisCounts,
) {
    let LineChange {
        line,
        candidate,
        proposal,
        text,
    } = *found;
    use spiral_core::factory::Mode;
    let file = Proposal {
        paths: vec![FILE_NAME.into()],
        ..proposal.clone()
    };
    let refused = signatures::validate_proposal(&file, factory)
        .err()
        .or_else(|| {
            check::read(text)
                .err()
                .map(|all| all.first().map(ToString::to_string).unwrap_or_default())
        });
    if let Some(why) = refused {
        counts.rejected += 1;
        eprintln!(
            "spiral analyze: rejected line proposal for {}: {why}",
            candidate.hash
        );
        return;
    }
    if counts.dry_run {
        println!(
            "{}",
            serde_json::json!({
                "would_propose": true,
                "hash": candidate.hash,
                "title": proposal.title,
                "mode": mode.to_string(),
            })
        );
        return;
    }
    match mode {
        Mode::Off => return,
        Mode::Shadow => {
            counts.shadow += 1;
            return;
        }
        Mode::On => {}
    }
    let created = spiral_exec::connect::now();
    let redact = spiral_core::redact::redact;
    let one = line_change::Proposal {
        id: format!(
            "p-{}-{}",
            candidate.hash,
            &spiral_core::automation::sha256_hex(format!("{}{now}{text}", line.project).as_bytes())
                [..8]
        ),
        project: line.project.clone(),
        signature: candidate.hash.clone(),
        title: redact(&proposal.title),
        reasoning: redact(&format!(
            "{}\n\n{}\n\nSeen {} time(s): {}",
            proposal.hypothesis, proposal.proposed_change, candidate.count, candidate.signature
        )),
        base: line.text.clone(),
        text: text.to_string(),
        created,
        decision: None,
        applied: None,
    };
    match line_proposals::add(store.home(), &one) {
        Ok(()) => counts.opened += 1,
        Err(e) => {
            counts.failed += 1;
            eprintln!("spiral analyze: could not keep the line proposal: {e}");
        }
    }
}

/// The proposal of one agent answer (issue #37): the answer's one JSON
/// object, read leniently - surrounding fences or prose are skipped, the
/// first `{` to the last `}` tries second when the whole text does not
/// parse. A missing field, a wrong type or no JSON object at all is an
/// unusable answer.
fn parse_proposal(answer: &str) -> Option<Proposal> {
    let text = answer.trim();
    let value = serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .or_else(|| {
            let start = text.find('{')?;
            let end = text.rfind('}')?;
            if end < start {
                return None;
            }
            serde_json::from_str::<serde_json::Value>(&text[start..=end]).ok()
        })?;
    let object = value.as_object()?;
    let string = |key: &str| object.get(key)?.as_str().map(str::to_string);
    let strings = |key: &str| -> Vec<String> {
        object
            .get(key)
            .and_then(|value| value.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    Some(Proposal {
        title: string("title")?,
        hypothesis: string("hypothesis")?,
        fix_kind: string("fix_kind")?,
        target_repo: string("target_repo")?,
        paths: strings("paths"),
        proposed_change: string("proposed_change")?,
        acceptance_criteria: strings("acceptance_criteria"),
    })
}

/// The experiment ledger of one span history (issue #38): the spans
/// grouped per item, [`spiral_core::experiment::experiments_from_spans`]
/// over them - the pass's gate reads the trials' statuses from it.
fn ledger_of(spans: &[Span]) -> Vec<spiral_core::experiment::Experiment> {
    let mut spans_by_item: std::collections::BTreeMap<spiral_core::span::ItemRef, Vec<Span>> =
        Default::default();
    for span in spans {
        if let Some(item) = &span.item {
            spans_by_item
                .entry(item.clone())
                .or_default()
                .push(span.clone());
        }
    }
    spiral_core::experiment::experiments_from_spans(&spans_by_item)
}

#[cfg(test)]
mod tests {
    //! The analysis flow against the fakes (issue #37): one qualifying
    //! signature opens exactly one issue, the second run opens nothing,
    //! an unusable answer opens nothing and is recorded, a dry run
    //! performs no effect and appends no span, a shadowed pass opens
    //! nothing and rehearses under `capability: improve`.

    use super::*;
    use spiral_core::experiment::{experiment_started_span, Experiment, ExperimentStatus};
    use spiral_core::factory::{Factory, Mode};
    use spiral_core::signatures::ANALYSIS_RUN;
    use spiral_core::span::{span_id, ItemRef, Stage};
    use spiral_exec::agent::FakeAgentRunner;
    use spiral_exec::github::FakeGitHub;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A unique temporary home for one test's store.
    fn temp_home(label: &str) -> std::path::PathBuf {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let home = std::env::temp_dir().join(format!(
            "spiral-analyze-{}-{}-{}",
            label,
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed),
        ));
        // An old run whose process had this id may have left its folder.
        let _ = std::fs::remove_dir_all(&home);
        home
    }

    /// The store of a fresh temporary home.
    fn fresh_store(label: &str) -> TraceStore {
        let home = temp_home(label);
        TraceStore::open(&home).expect("a fresh store")
    }

    /// The factory of these tests: one target `octo/sp`, the improve
    /// capability's mode and `[improve]` keys as the test needs.
    fn factory(mode: Mode) -> Factory {
        let mode = match mode {
            Mode::On => "on",
            Mode::Shadow => "shadow",
            Mode::Off => "off",
        };
        Factory::parse(&format!(
            "schema = 1\ntrusted_authors = [\"a\"]\n[modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\nimprove = \"{mode}\"\nintake = \"off\"\n[promotion]\nafter = 5\n[budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n[models]\nchain = [\"m1\", \"m2\"]\n[release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n[improve]\nmax_open = 3\ntrial_items = 10\nmin_count = 1\nwindow_items = 30\nevery_hours = 24\n[frozen]\npaths = [\".github/workflows/**\", \"factory/invariants.toml\"]\n[[target]]\nrepo = \"octo/sp\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n"
        ))
        .expect("the test factory parses")
    }

    /// Seeded traces: three identical `parked` failures - the one
    /// qualifying signature - across three items, one span each.
    fn seed_failures(store: &TraceStore) {
        for n in 1..=3u64 {
            let item: spiral_core::span::ItemRef = format!("octo/sp#{n}").parse().unwrap();
            let ts = format!("2026-12-10T09:0{n}:00Z");
            let span = spiral_core::span::Span::new(
                span_id("spiral", &format!("parked:{item}:{ts}")),
                ts,
                Some(item),
                None,
                Stage::Verify,
                "parked",
                "spiral",
                "fac0",
                serde_json::json!({"note": "verifier down", "key": "x"})
                    .as_object()
                    .unwrap()
                    .clone(),
            );
            store.append(&span).expect("the span appends");
        }
    }

    /// The agent answer the tests carry: one valid proposal object.
    const ANSWER: &str = r#"{"title": "Fix the verifier outage handling", "hypothesis": "the verifier cannot be reached and nothing retries it", "fix_kind": "test", "target_repo": "octo/sp", "paths": ["tests/verifier.rs"], "proposed_change": "add the retry check", "acceptance_criteria": ["the verifier outage check passes twice in a row"]}"#;

    fn signature_of_tests() -> String {
        "verify/parked/verifier down".to_string()
    }

    #[test]
    fn one_qualifying_signature_opens_exactly_one_issue() {
        let store = fresh_store("one");
        seed_failures(&store);
        let gh = FakeGitHub::new();
        let agent = FakeAgentRunner::new().with_answer("m1", ANSWER);
        let factory = factory(Mode::On);
        let counts = analyze_pass(
            &store,
            &gh,
            &agent,
            &factory,
            "fac0",
            "2026-12-10T12:00:00Z",
            false,
        );
        assert_eq!(counts.candidates, 1);
        assert_eq!(counts.opened, 1);
        assert_eq!(counts.failed, 0);
        assert_eq!(counts.unusable, 0);
        let issues = gh.issues_created();
        assert_eq!(issues.len(), 1, "exactly one OpenIssue");
        assert_eq!(issues[0].repo, "octo/sp");
        assert_eq!(issues[0].title, "Fix the verifier outage handling");
        assert_eq!(issues[0].labels, vec!["factory-improvement"]);
        assert!(
            issues[0].body.ends_with("<!-- spiral:signature:") || {
                // The marker is the last line; ends_with across the
                // newline: compare on the marker itself.
                issues[0]
                    .body
                    .lines()
                    .last()
                    .map(|line| line.starts_with("<!-- spiral:signature:"))
                    == Some(true)
            },
            "the body ends with the marker: {:?}",
            issues[0].body
        );
        // The `analysis_run` span recorded the pass.
        let fleet = store.fleet_spans();
        let runs = fleet.iter().filter(|span| span.kind == ANALYSIS_RUN);
        let mut runs = runs.peekable();
        assert!(runs.next().is_some(), "one analysis_run span");
        assert!(runs.next().is_none(), "exactly one analysis_run span");
        // The opened issue's key (improve:octo/sp:<hash>) is settled,
        // and the improvement issue itself is open.
        let hash = spiral_core::signatures::signature_hash(&signature_of_tests());
        let key = format!("improve:octo/sp:{hash}");
        assert!(
            fleet.iter().any(|span| {
                span.attrs.get("key").and_then(serde_json::Value::as_str) == Some(key.as_str())
                    && spiral_core::decide::is_settled_kind(&span.kind)
            }),
            "the improve key settled: {:?}",
            fleet
        );
    }

    #[test]
    fn a_proposal_stopped_again_is_recorded_once() {
        let store = fresh_store("blocked-once");
        seed_failures(&store);
        let gh = FakeGitHub::new();
        let answer = ANSWER.replace("tests/verifier.rs", "factory/invariants.toml");
        let agent = FakeAgentRunner::new().with_answer("m1", &answer);
        let factory = factory(Mode::On);
        for now in ["2026-12-10T12:00:00Z", "2026-12-11T12:00:00Z"] {
            let counts = analyze_pass(&store, &gh, &agent, &factory, "fac0", now, false);
            assert_eq!(counts.rejected, 1);
        }
        let fleet = store.fleet_spans();
        let blocked = spiral_core::dashboard::PROPOSAL_BLOCKED;
        assert_eq!(fleet.iter().filter(|span| span.kind == blocked).count(), 1);
        let ran = fleet.iter().find(|span| span.kind == ANALYSIS_RUN);
        let repos = ran.and_then(|span| span.attrs.get("repos"));
        assert_eq!(repos, Some(&serde_json::json!(["octo/sp"])));
    }

    #[test]
    fn the_second_run_opens_nothing() {
        let store = fresh_store("second");
        seed_failures(&store);
        let gh = FakeGitHub::new();
        let agent = FakeAgentRunner::new().with_answer("m1", ANSWER);
        let factory = factory(Mode::On);
        let counts = analyze_pass(
            &store,
            &gh,
            &agent,
            &factory,
            "fac0",
            "2026-12-10T12:00:00Z",
            false,
        );
        assert_eq!(counts.opened, 1);
        // The same trace history, the same now: the signature is open
        // (the created issue is read back) and the key is settled.
        let counts = analyze_pass(
            &store,
            &gh,
            &agent,
            &factory,
            "fac0",
            "2026-12-10T12:00:00Z",
            false,
        );
        assert_eq!(counts.opened, 0, "the second run opens nothing");
        assert_eq!(counts.candidates, 0, "the open hash is skipped");
        assert_eq!(gh.issues_created().len(), 1, "still exactly one issue");
        // And at most once per every_hours from `spiral run`'s side:
        // the just-appended analysis_run span stops a due check.
        let (done_keys, spans) = crate::run::action_history(&store);
        let _ = done_keys;
        assert!(
            !spiral_core::signatures::analysis_due(
                &spans,
                "2026-12-10T12:00:00Z",
                factory.improve.every_hours
            ),
            "the pass's own analysis_run span stops an immediate re-run"
        );
    }

    #[test]
    fn an_unusable_answer_opens_nothing_and_is_recorded() {
        let store = fresh_store("unusable");
        seed_failures(&store);
        let gh = FakeGitHub::new();
        // Not a JSON object at all.
        let agent = FakeAgentRunner::new().with_fallthrough("no answer here");
        let factory = factory(Mode::On);
        let counts = analyze_pass(
            &store,
            &gh,
            &agent,
            &factory,
            "fac0",
            "2026-12-10T12:00:00Z",
            false,
        );
        assert_eq!(counts.opened, 0);
        assert_eq!(
            counts.unusable, 1,
            "both chain models failed, one unusable count"
        );
        assert!(gh.issues_created().is_empty());
        // The count is in the analysis_run span.
        let fleet = store.fleet_spans();
        let run = fleet
            .iter()
            .find(|span| span.kind == ANALYSIS_RUN)
            .expect("the pass recorded itself");
        assert_eq!(
            run.attrs.get("unusable"),
            Some(&serde_json::Value::from(1usize))
        );
        // A parsed but invalid proposal is rejected, not unusable: a
        // proposal outside the frozen paths' rules.
        let bad = r#"{"title": "t", "hypothesis": "h", "fix_kind": "test", "target_repo": "octo/sp", "paths": [".github/workflows/ci.yml"], "proposed_change": "c", "acceptance_criteria": ["criterion"]}"#;
        let store = fresh_store("rejected");
        seed_failures(&store);
        let gh = FakeGitHub::new();
        let agent = FakeAgentRunner::new().with_answer("m1", bad);
        let counts = analyze_pass(
            &store,
            &gh,
            &agent,
            &factory,
            "fac0",
            "2026-12-10T12:00:00Z",
            false,
        );
        assert_eq!(counts.rejected, 1);
        assert_eq!(counts.unusable, 0);
        assert!(gh.issues_created().is_empty());
    }

    #[test]
    fn a_dry_run_performs_no_effect_and_appends_no_span() {
        let store = fresh_store("dry");
        seed_failures(&store);
        let gh = FakeGitHub::new();
        let agent = FakeAgentRunner::new().with_answer("m1", ANSWER);
        let factory = factory(Mode::On);
        let counts = analyze_pass(
            &store,
            &gh,
            &agent,
            &factory,
            "fac0",
            "2026-12-10T12:00:00Z",
            true,
        );
        assert!(counts.dry_run);
        assert_eq!(counts.candidates, 1, "the candidate was found");
        assert_eq!(counts.opened, 0);
        assert!(gh.issues_created().is_empty(), "no GitHub write");
        assert!(gh.issues_created().is_empty());
        assert_eq!(
            store
                .fleet_spans()
                .iter()
                .filter(|span| span.kind == ANALYSIS_RUN)
                .count(),
            0,
            "no analysis_run span either",
        );
    }

    #[test]
    fn a_shadowed_pass_opens_nothing_and_records_capability_improve() {
        let store = fresh_store("shadow");
        seed_failures(&store);
        let gh = FakeGitHub::new();
        let agent = FakeAgentRunner::new().with_answer("m1", ANSWER);
        let factory = factory(Mode::Shadow);
        let counts = analyze_pass(
            &store,
            &gh,
            &agent,
            &factory,
            "fac0",
            "2026-12-10T12:00:00Z",
            false,
        );
        assert_eq!(counts.shadow, 1);
        assert_eq!(counts.opened, 0);
        assert!(gh.issues_created().is_empty(), "shadow opens no issue");
        // The rehearsal is the improve capability's evidence - never
        // a rollback span (ADR-0001 D10): the action_shadow span
        // carries capability `improve`.
        let fleet = store.fleet_spans();
        let shadows = fleet
            .iter()
            .filter(|span| span.kind == spiral_core::decide::ACTION_SHADOW)
            .collect::<Vec<_>>();
        assert_eq!(shadows.len(), 1);
        assert_eq!(
            shadows[0]
                .attrs
                .get("capability")
                .and_then(serde_json::Value::as_str),
            Some("improve")
        );
    }

    /// The ledger gate (issue #38): a pass while an improvement
    /// experiment is in trial counts its candidate, opens no issue and
    /// still records itself - the `analysis_run` span keeps the
    /// `every_hours` throttle maintained.
    #[test]
    fn a_pass_while_a_trial_is_in_flight_opens_no_issue_but_still_records_itself() {
        let store = fresh_store("gated");
        seed_failures(&store);
        // One past improvement, merged and started: its trial is
        // in flight.
        let trial_item: ItemRef = "octo/sp#88".parse().unwrap();
        store
            .append(&span_id_item(
                &trial_item,
                "2026-12-01T09:00:00Z",
                "pr_merged",
            ))
            .unwrap();
        let experiment = Experiment {
            id: trial_item,
            issue: 88,
            signature_hash: "abcd1234abcdef01".to_string(),
            started_ts: "2026-12-01T12:00:00Z".to_string(),
            baseline: spiral_core::metrics::fleet_metrics(&[]),
            status: ExperimentStatus::Trial,
        };
        store
            .append(&experiment_started_span(
                &experiment,
                "2026-12-01T13:00:00Z",
                "fac0",
            ))
            .unwrap();
        let gh = FakeGitHub::new();
        let agent = FakeAgentRunner::new().with_answer("m1", ANSWER);
        let factory = factory(Mode::On);
        let counts = analyze_pass(
            &store,
            &gh,
            &agent,
            &factory,
            "fac0",
            "2026-12-10T12:00:00Z",
            false,
        );
        assert_eq!(counts.candidates, 1, "the counting still counts");
        assert_eq!(counts.opened, 0, "the gate opens no issue");
        assert!(gh.issues_created().is_empty());
        // The pass recorded itself: the throttle stays.
        let fleet = store.fleet_spans();
        assert_eq!(
            fleet
                .iter()
                .filter(|span| span.kind == ANALYSIS_RUN)
                .count(),
            1,
            "one analysis_run span"
        );
    }

    /// One merged-fact span of one item, the gate test's merge.
    fn span_id_item(item: &ItemRef, ts: &str, kind: &str) -> Span {
        Span::new(
            span_id("github", &format!("{kind}:{item}:{ts}")),
            ts.to_string(),
            Some(item.clone()),
            None,
            Stage::Merge,
            kind,
            "github",
            "fac0",
            serde_json::json!({"sha": "0123456789abcdef"})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        )
    }

    #[test]
    fn an_answer_with_a_new_line_waits_for_a_person() -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_home("line-project");
        std::fs::create_dir_all(&dir)?;
        let base = spiral_core::factory_line::draft::TEMPLATES[0].1;
        std::fs::write(dir.join(FILE_NAME), base)?;
        let text = base.replace("# Canvas and file", "# The canvas and the file");
        let mut answer: serde_json::Value = serde_json::from_str(ANSWER)?;
        answer["factory_yaml"] = text.clone().into();
        let agent = FakeAgentRunner::new().with_answer("m1", &answer.to_string());
        let store = fresh_store("line");
        seed_failures(&store);
        let gh = FakeGitHub::new();
        let pass = |mode: Mode, dry: bool| {
            analyze_pass_in(
                &dir,
                &store,
                &gh,
                &agent,
                (&factory(mode), "fac0"),
                "2026-12-10T12:00:00Z",
                dry,
            )
        };
        let kept = || line_proposals::all(store.home()).map(|all| all.proposals);
        pass(Mode::On, true);
        pass(Mode::Shadow, false);
        assert!(kept()?.is_empty(), "a rehearsal keeps nothing");
        assert_eq!(pass(Mode::On, false).opened, 1);
        assert!(gh.issues_created().is_empty(), "no issue for it");
        let one = kept()?;
        assert_eq!(one.len(), 1);
        assert_eq!(
            (one[0].base.as_str(), one[0].text.as_str()),
            (base, text.as_str())
        );
        assert!(one[0].decision.is_none());
        assert_eq!(
            std::fs::read_to_string(dir.join(FILE_NAME)).ok().as_deref(),
            Some(base)
        );
        assert_eq!(pass(Mode::On, false).opened, 0, "not proposed twice");
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn parse_proposal_reads_the_answer_leniently() {
        let value = parse_proposal(ANSWER).expect("a plain object parses");
        assert_eq!(value.fix_kind, "test");
        // Fenced, with prose: the first `{` to the last `}` still reads.
        let fenced = format!("Here is my proposal:\n```json\n{ANSWER}\n```\ndone");
        let value = parse_proposal(&fenced).expect("a fenced answer parses");
        assert_eq!(value.target_repo, "octo/sp");
        // A missing field is unusable.
        let missing = r#"{"title": "t"}"#;
        assert!(parse_proposal(missing).is_none());
        // No JSON at all is unusable.
        assert!(parse_proposal("").is_none());
        assert!(parse_proposal("[]").is_none(), "an array is not a proposal");
    }
}
