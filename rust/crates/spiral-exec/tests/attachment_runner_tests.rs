//! End-to-end runner regression tests for per-run attachment isolation
//! (issue #1720), driving `run_one` with a scripted `AgentRunner` and
//! `FakeGitHub` — no process is spawned and no network is touched.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::json;
use spiral_core::attachment::{AttachmentPolicy, AttachmentScope};
use spiral_core::factory::Mode;
use spiral_core::intake::IntakeJob;
use spiral_core::scorecard::{scorecards, Outcome};
use spiral_core::signatures::top_signatures;
use spiral_core::span::ItemRef;
use spiral_core::state::{fold, ItemState};
use spiral_exec::agent::{AgentError, AgentExit, AgentRunner, StepTuning};
use spiral_exec::attachment_run::RunAttachmentPlan;
use spiral_exec::github::FakeGitHub;
use spiral_exec::runner::{run_one, RunOutcome, RunnerConfig};
use spiral_store::attachment_store::AttachmentStore;
use spiral_store::trace::TraceStore;

const REPO: &str = "octo/attach-repo";
const FACTORY_V: &str = "fedcba987654";

fn item() -> ItemRef {
    ItemRef {
        owner: "octo".into(),
        repo: "attach-repo".into(),
        issue: 55,
    }
}

enum AgentAction {
    Clean,
    WriteForeignRunDir(u64),
    SymlinkToForeign { link_msg: String, target: PathBuf },
}

struct ScriptedAgent {
    wt_dir: PathBuf,
    action: AgentAction,
    build_calls: Cell<u64>,
    prompts: RefCell<Vec<String>>,
}

impl ScriptedAgent {
    fn new(wt_dir: &Path, action: AgentAction) -> Result<Self, std::io::Error> {
        std::fs::create_dir_all(wt_dir)?;
        Ok(Self {
            wt_dir: wt_dir.to_path_buf(),
            action,
            build_calls: Cell::new(0),
            prompts: RefCell::new(Vec::new()),
        })
    }
}

impl AgentRunner for ScriptedAgent {
    fn complete(&self, _prompt: &str, _model: &str, _timeout_s: u64) -> Result<String, AgentError> {
        Ok(String::new())
    }

    fn run_build(
        &self,
        _repo_dir: &Path,
        _worktree: &str,
        _model: &str,
        prompt: &str,
        _timeout_s: u64,
        _tuning: StepTuning<'_>,
    ) -> Result<AgentExit, AgentError> {
        self.build_calls.set(self.build_calls.get() + 1);
        self.prompts.borrow_mut().push(prompt.to_string());
        match &self.action {
            AgentAction::Clean => {}
            AgentAction::WriteForeignRunDir(other_run) => {
                // Find the own run directory in the materialized tree and
                // write a sibling directory for `other_run`.
                let attachments = self.wt_dir.join("attachments");
                let mut wi_dir = None;
                if let Ok(read) = std::fs::read_dir(&attachments) {
                    for e in read.filter_map(|e| e.ok()) {
                        if e.path().is_dir() {
                            wi_dir = Some(e.path());
                        }
                    }
                }
                if let Some(wi_dir) = wi_dir {
                    let foreign = wi_dir.join(other_run.to_string()).join("issue-body");
                    std::fs::create_dir_all(&foreign)
                        .map_err(|e| AgentError::Spawn(e.to_string()))?;
                    std::fs::write(foreign.join("content"), b"stolen other run body")
                        .map_err(|e| AgentError::Spawn(e.to_string()))?;
                }
            }
            AgentAction::SymlinkToForeign { link_msg, target } => {
                let attachments = self.wt_dir.join("attachments");
                let mut msg_dir = None;
                for e1 in std::fs::read_dir(&attachments)
                    .into_iter()
                    .flatten()
                    .flatten()
                {
                    for e2 in std::fs::read_dir(e1.path()).into_iter().flatten().flatten() {
                        let candidate = e2.path().join(link_msg);
                        if candidate.is_dir() {
                            msg_dir = Some(candidate);
                        }
                    }
                }
                let msg_dir = msg_dir.ok_or_else(|| {
                    AgentError::Spawn("own materialized message dir exists".into())
                })?;
                #[cfg(unix)]
                std::os::unix::fs::symlink(target, msg_dir.join("stolen-link"))
                    .map_err(|e| AgentError::Spawn(e.to_string()))?;
            }
        }
        Ok(AgentExit {
            code: 0,
            terminating_signal: None,
            terminator: None,
            session: Some("ses_fake".into()),
            log: "fake-run.log".into(),
            duration_s: 0.5,
        })
    }

    fn worktree_path(&self, _repo_dir: &Path, _worktree: &str) -> Option<PathBuf> {
        Some(self.wt_dir.clone())
    }
}

fn runner_config(repo_dir: &Path, policy: AttachmentPolicy) -> RunnerConfig {
    let mut repos = BTreeMap::new();
    repos.insert(REPO.to_string(), repo_dir.to_string_lossy().into_owned());
    RunnerConfig {
        attachment_policy: policy,
        attachment_target_policies: BTreeMap::new(),
        plugin_refs: Default::default(),
        plugin_catalog: None,
        identity_factory: None,
        identity_targets: Default::default(),
        identity_settings: None,
        scheduling: Default::default(),
        runbook: None,
        home: spiral_core::runner::RunnerHome {
            repos,
            login: "tester".into(),
            label: "agent-run".into(),
            marker: spiral_core::runner::DEFAULT_MARKER.into(),
            opencode_path: String::new(),
            workspace_runners: Default::default(),
            runner_default: String::new(),
        },
        paused_models: Vec::new(),
        chain: vec!["alpha".to_string()],
        run_minutes: 10,
        command_deadline_seconds: 300,
        quota_retries: 3,
        hold_resume: Default::default(),
        relay: Default::default(),
        template: "{{body}}\n{{comment_block}}\n".into(),
        instructions: Default::default(),
        factory_version: FACTORY_V.into(),
        proxy: None,
        permissions: Default::default(),
        merge_manifest: None,
        catalog: None,
        efforts: BTreeMap::new(),
        effort: None,
        advisor: None,
        advisors: BTreeMap::new(),
        assignment: None,
        rotation: None,
        context: Default::default(),
        image_variant_name: None,
        image_compressed_size_bytes: None,
        skills: Default::default(),
        diff_guard: Default::default(),
        owner_directory: None,
        runner_selection: None,
        commit_attribution: None,
        delivery: Default::default(),
        backend: None,
        scan_mode: Mode::Off,
        credential_binding: BTreeMap::new(),
        min_cli_versions: BTreeMap::new(),
        credit_ledger_home: None,
        usage_windows: Vec::new(),
    }
}

fn make_job(payload: serde_json::Value) -> IntakeJob {
    IntakeJob {
        item: item(),
        event: "issues".into(),
        action: "opened".into(),
        delivery: "del-attach".into(),
        queued_epoch: 999_000.0,
        payload: Some(payload),
        owner: None,
        force_start: false,
        stage: String::new(),
        step: String::new(),
        model: None,
        runner: None,
    }
}

fn advance_clock() -> impl FnMut() -> f64 {
    let mut t = 1_700_000_000.0;
    move || {
        // Whole-second steps: lifecycle::iso stamps second-resolution
        // timestamps, and the trace reader orders equal timestamps by
        // span id - distinct seconds preserve causal span order.
        t += 1.0;
        t
    }
}

fn issue_payload(body: &str) -> serde_json::Value {
    json!({
        "issue": {
            "number": 55,
            "title": "Widget issue",
            "body": body,
            "state": "open",
            "labels": [],
            "assignees": [],
            "html_url": "https://example.test/octo/attach-repo/issues/55"
        },
        "sender": { "login": "alice" }
    })
}

#[test]
fn on_mode_materializes_worktree_manifest_spans_and_explicit_prompt_refs(
) -> Result<(), Box<dyn std::error::Error>> {
    let home_dir = tempfile::tempdir()?;
    let wt_dir = tempfile::tempdir()?;
    let repo_dir = tempfile::tempdir()?;
    let store = TraceStore::open(home_dir.path())?;
    let policy = AttachmentPolicy {
        mode: Mode::On,
        allow_shared: false,
    };
    let cfg = runner_config(repo_dir.path(), policy);
    let gh = FakeGitHub::new();
    let agent = ScriptedAgent::new(wt_dir.path(), AgentAction::Clean)?;
    let mut payload = issue_payload("Build the widget.");
    payload["attachments"] = json!([
        { "message_id": "spec-doc", "source": "test://spec", "content": "SPEC-ONLY-BYTES" }
    ]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &make_job(payload),
        301,
        None,
        &mut advance_clock(),
    );
    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 301,
            status: "success".into()
        },
        "run succeeds"
    );
    assert_eq!(agent.build_calls.get(), 1);

    let prompts = agent.prompts.borrow();
    let prompt = &prompts[0];
    assert!(
        prompt.contains("attachment://issue-body"),
        "explicit issue-body ref in prompt"
    );
    assert!(
        prompt.contains("attachment://spec-doc"),
        "explicit spec ref in prompt"
    );
    assert!(
        !prompt.contains("attachment://triggering-comment"),
        "no comment block attached"
    );

    let rel = format!(
        "attachments/{}/301/spec-doc/content",
        spiral_core::attachment::work_item_dir(&item())
    );
    assert!(
        prompt.contains(&rel),
        "worktree-relative path for materialized file"
    );
    assert_eq!(std::fs::read(wt_dir.path().join(&rel))?, b"SPEC-ONLY-BYTES");

    // Store-side canonical root also holds the same bytes.
    let astore = AttachmentStore::new(store.home());
    let resolved = astore.resolve(
        &AttachmentScope::new(FACTORY_V, item(), 301),
        "attachment://spec-doc",
        &policy,
        &[],
    )?;
    assert_eq!(astore.read_content(&resolved)?, b"SPEC-ONLY-BYTES");

    let spans = store.read_item(&item()).spans;
    let manifest_spans: Vec<_> = spans
        .iter()
        .filter(|s| s.kind == "attachment_manifest")
        .collect();
    assert_eq!(manifest_spans.len(), 1);
    assert_eq!(manifest_spans[0].factory, FACTORY_V);
    assert_eq!(manifest_spans[0].run, Some(301));

    let view = fold(&spans);
    assert_eq!(view.run_attachments.len(), 1);
    assert!(view.run_attachments[0]
        .entries
        .iter()
        .any(|e| e.message_id == "spec-doc"));

    // Cross-run isolation attempts: zero on a clean isolated run.
    let cards = scorecards(&spans);
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].cross_run_attachment_attempts, 0);
    assert_ne!(
        cards[0].outcome,
        Outcome::Failed,
        "clean isolated run is not failed"
    );
    assert!(top_signatures(&spans, 5)
        .iter()
        .all(|s| !s.signature.contains("attachment_isolation")));

    Ok(())
}

#[test]
fn prompt_audit_fails_before_agent_runs_on_foreign_reference(
) -> Result<(), Box<dyn std::error::Error>> {
    let home_dir = tempfile::tempdir()?;
    let wt_dir = tempfile::tempdir()?;
    let repo_dir = tempfile::tempdir()?;
    let store = TraceStore::open(home_dir.path())?;

    // Another run's attachment exists in the same home, newer and tempting.
    let astore = AttachmentStore::new(store.home());
    astore.ingest(
        &AttachmentScope::new(FACTORY_V, item(), 999),
        "ffffffffffffffff",
        "secret-msg",
        "s",
        b"FOREIGN_SECRET",
    )?;

    let policy = AttachmentPolicy {
        mode: Mode::On,
        allow_shared: false,
    };
    let cfg = runner_config(repo_dir.path(), policy);
    let gh = FakeGitHub::new();
    let agent = ScriptedAgent::new(wt_dir.path(), AgentAction::Clean)?;
    // Prompt references a message id not attached to this run.
    let payload = issue_payload("Fetch attachment://secret-msg for context");

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &make_job(payload),
        302,
        None,
        &mut advance_clock(),
    );
    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 302,
            status: "failed".into()
        }
    );
    assert_eq!(
        agent.build_calls.get(),
        0,
        "agent never ran - failed before prompt delivery"
    );

    let spans = store.read_item(&item()).spans;
    let iso_spans: Vec<_> = spans
        .iter()
        .filter(|s| s.kind == "attachment_isolation")
        .collect();
    assert!(!iso_spans.is_empty());
    assert!(iso_spans.iter().all(|s| s.factory == FACTORY_V
        && s.attrs.get("disposition").and_then(|v| v.as_str()) == Some("failed")));
    assert_eq!(fold(&spans).state, Some(ItemState::Failed));
    assert!(fold(&spans).pr.is_none());
    assert!(!spans.iter().any(|s| s.kind == "pr_opened"));
    assert!(astarte_foreign_intact(store.home()));

    let cards = scorecards(&spans);
    assert_eq!(cards[0].outcome, Outcome::Failed);
    assert!(cards[0].cross_run_attachment_attempts >= 1);
    assert!(!top_signatures(&spans, 5).is_empty());

    Ok(())
}

fn astarte_foreign_intact(home: &Path) -> bool {
    let astore = AttachmentStore::new(home);
    // Run 302 still cannot read run 999's message, and run 999's own file is untouched.
    let cross = astore.resolve(
        &AttachmentScope::new(FACTORY_V, item(), 302),
        "secret-msg",
        &AttachmentPolicy::default(),
        &[],
    );
    cross.is_err()
        && astore
            .run_dir(&item(), 999)
            .join("secret-msg/content")
            .is_file()
}

#[test]
fn pitfall_6c_agent_cross_run_write_fails_run_cleans_worktree_no_pr(
) -> Result<(), Box<dyn std::error::Error>> {
    let home_dir = tempfile::tempdir()?;
    let wt_dir = tempfile::tempdir()?;
    let repo_dir = tempfile::tempdir()?;
    let store = TraceStore::open(home_dir.path())?;

    let astore = AttachmentStore::new(store.home());
    let foreign_manifest = astore.ingest(
        &AttachmentScope::new(FACTORY_V, item(), 888),
        "eeeeeeeeeeeeeeee",
        "issue-body",
        "s",
        b"FOREIGN_BODY_888",
    )?;

    // Part A: agent writes a foreign run directory into its worktree.
    let policy = AttachmentPolicy {
        mode: Mode::On,
        allow_shared: false,
    };
    let cfg = runner_config(repo_dir.path(), policy);
    let gh = FakeGitHub::new();
    let agent = ScriptedAgent::new(wt_dir.path(), AgentAction::WriteForeignRunDir(888))?;
    let payload = issue_payload("Implement feature cleanly.");

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &make_job(payload.clone()),
        303,
        None,
        &mut advance_clock(),
    );
    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 303,
            status: "failed".into()
        }
    );
    assert_eq!(agent.build_calls.get(), 1, "agent attempted the write");

    let spans = store.read_item(&item()).spans;
    let view = fold(&spans);
    assert_eq!(view.state, Some(ItemState::Failed));
    assert!(view.pr.is_none(), "PR never opened / linked");
    assert!(!spans.iter().any(|s| s.kind == "pr_opened"));
    assert!(view.run_attachments.iter().all(|m| m.run == 303));

    let foreign_in_wt = wt_dir
        .path()
        .join("attachments")
        .join(spiral_core::attachment::work_item_dir(&item()))
        .join("888");
    assert!(
        !foreign_in_wt.exists(),
        "foreign attachment content removed from worktree"
    );
    let own_content = wt_dir
        .path()
        .join("attachments")
        .join(spiral_core::attachment::work_item_dir(&item()))
        .join("303/issue-body/content");
    assert_eq!(
        std::fs::read(own_content)?,
        payload["issue"]["body"]
            .as_str()
            .ok_or("issue body str")?
            .as_bytes()
    );

    let cards = scorecards(&spans);
    assert_eq!(cards[0].outcome, Outcome::Failed);
    assert!(cards[0].cross_run_attachment_attempts >= 1);
    let sigs = top_signatures(&spans, 10);
    assert!(
        sigs.iter()
            .any(|s| s.signature.contains("attachment_isolation")),
        "scorecards/factory signatures carry isolation signal"
    );

    // Part B: agent creates a symlink inside its run dir pointing to run 888's content.
    let home_dir_b = tempfile::tempdir()?;
    let wt_dir_b = tempfile::tempdir()?;
    let store_b = TraceStore::open(home_dir_b.path())?;
    let astore_b = AttachmentStore::new(store_b.home());
    let fm_b = astore_b.ingest(
        &AttachmentScope::new(FACTORY_V, item(), 888),
        "eeeeeeeeeeeeeeee",
        "issue-body",
        "s",
        b"FOREIGN_BODY_888",
    )?;
    let _ = (foreign_manifest, fm_b);
    let target = astore_b.run_dir(&item(), 888).join("issue-body/content");
    let agent_b = ScriptedAgent::new(
        wt_dir_b.path(),
        AgentAction::SymlinkToForeign {
            link_msg: "issue-body".into(),
            target,
        },
    )?;
    let outcome_b = run_one(
        &gh,
        &agent_b,
        &store_b,
        &cfg,
        None,
        None,
        &make_job(issue_payload("ok")),
        304,
        None,
        &mut advance_clock(),
    );
    assert_eq!(
        outcome_b,
        RunOutcome::Finished {
            run: 304,
            status: "failed".into()
        }
    );
    assert_eq!(
        fold(&store_b.read_item(&item()).spans).state,
        Some(ItemState::Failed)
    );
    assert!(!store_b
        .read_item(&item())
        .spans
        .iter()
        .any(|s| s.kind == "pr_opened"));

    Ok(())
}

#[test]
fn traversal_manifest_ingest_fails_run_in_on_mode() -> Result<(), Box<dyn std::error::Error>> {
    let home_dir = tempfile::tempdir()?;
    let wt_dir = tempfile::tempdir()?;
    let repo_dir = tempfile::tempdir()?;
    let store = TraceStore::open(home_dir.path())?;
    let policy = AttachmentPolicy {
        mode: Mode::On,
        allow_shared: false,
    };
    let cfg = runner_config(repo_dir.path(), policy);
    let gh = FakeGitHub::new();
    let agent = ScriptedAgent::new(wt_dir.path(), AgentAction::Clean)?;
    let mut payload = issue_payload("hi");
    payload["attachments"] = json!([
        { "message_id": "../999/escape", "source": "evil", "content": "bad" }
    ]);

    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &cfg,
        None,
        None,
        &make_job(payload),
        305,
        None,
        &mut advance_clock(),
    );
    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 305,
            status: "failed".into()
        }
    );
    assert_eq!(agent.build_calls.get(), 0);
    assert_eq!(
        fold(&store.read_item(&item()).spans).state,
        Some(ItemState::Failed)
    );
    // Nothing escaped outside the run's directory.
    assert!(!home_dir.path().join("attachments").join("999").exists());

    Ok(())
}

#[test]
fn shadow_and_off_modes_honor_policy_modes() -> Result<(), Box<dyn std::error::Error>> {
    // Shadow: logs what would have failed, never fails the run, stamps factory version.
    let home_dir = tempfile::tempdir()?;
    let wt_dir = tempfile::tempdir()?;
    let repo_dir = tempfile::tempdir()?;
    let store = TraceStore::open(home_dir.path())?;
    let shadow_cfg = runner_config(
        repo_dir.path(),
        AttachmentPolicy {
            mode: Mode::Shadow,
            allow_shared: false,
        },
    );
    let gh = FakeGitHub::new();
    let agent = ScriptedAgent::new(wt_dir.path(), AgentAction::Clean)?;
    let outcome = run_one(
        &gh,
        &agent,
        &store,
        &shadow_cfg,
        None,
        None,
        &make_job(issue_payload("See attachment://not-in-this-run")),
        306,
        None,
        &mut advance_clock(),
    );
    assert_eq!(
        outcome,
        RunOutcome::Finished {
            run: 306,
            status: "success".into()
        }
    );
    assert_eq!(agent.build_calls.get(), 1, "shadow mode still runs agent");
    let spans = store.read_item(&item()).spans;
    let shadow_isos: Vec<_> = spans
        .iter()
        .filter(|s| s.kind == "attachment_isolation")
        .collect();
    assert!(!shadow_isos.is_empty());
    assert!(shadow_isos
        .iter()
        .all(
            |s| s.attrs.get("disposition").and_then(|v| v.as_str()) == Some("shadow")
                && s.factory == FACTORY_V
        ));
    assert_ne!(fold(&spans).state, Some(ItemState::Failed));
    let cards = scorecards(&spans);
    assert_eq!(cards[0].cross_run_attachment_attempts, 0);
    assert_eq!(cards[0].attachment_shadow_attempts, shadow_isos.len());
    assert_ne!(cards[0].outcome, Outcome::Failed);

    // Off: legacy prompt, no attachment spans, still no recency lookup anywhere.
    let home_dir_off = tempfile::tempdir()?;
    let wt_dir_off = tempfile::tempdir()?;
    let store_off = TraceStore::open(home_dir_off.path())?;
    let off_cfg = runner_config(
        repo_dir.path(),
        AttachmentPolicy {
            mode: Mode::Off,
            allow_shared: false,
        },
    );
    let agent_off = ScriptedAgent::new(wt_dir_off.path(), AgentAction::Clean)?;
    let outcome_off = run_one(
        &gh,
        &agent_off,
        &store_off,
        &off_cfg,
        None,
        None,
        &make_job(issue_payload("plain body")),
        307,
        None,
        &mut advance_clock(),
    );
    assert_eq!(
        outcome_off,
        RunOutcome::Finished {
            run: 307,
            status: "success".into()
        }
    );
    let spans_off = store_off.read_item(&item()).spans;
    assert!(!spans_off
        .iter()
        .any(|s| s.kind == "attachment_manifest" || s.kind == "attachment_isolation"));
    assert!(!agent_off.prompts.borrow()[0].contains("Run attachments"));

    Ok(())
}

#[test]
fn retry_and_target_policy_overrides_and_stale_root_wipe() -> Result<(), Box<dyn std::error::Error>>
{
    let home_dir = tempfile::tempdir()?;
    let wt_dir = tempfile::tempdir()?;
    std::fs::create_dir_all(wt_dir.path())?;

    let s1 = AttachmentScope::new(FACTORY_V, item(), 410);
    let p1 = RunAttachmentPlan::prepare(
        home_dir.path(),
        s1.clone(),
        AttachmentPolicy {
            mode: Mode::On,
            allow_shared: false,
        },
        spiral_exec::attachment_run::AttachmentText {
            body: "body one",
            comment: None,
        },
        Some(
            &json!({ "attachments": [ { "message_id": "attempt-one-doc", "source": "t", "content": "first attempt" } ] }),
        ),
        Some(wt_dir.path().to_path_buf()),
        "nonce-first-attempt",
    );
    assert!(p1.ingest_issues.is_empty());
    let old_content = p1
        .store
        .run_dir(&item(), 410)
        .join("attempt-one-doc/content");
    assert!(old_content.exists());

    // Retry with a fresh run id: only the new run's manifest is visible in scope.
    let s2 = AttachmentScope::new(FACTORY_V, item(), 411);
    let p2 = RunAttachmentPlan::prepare(
        home_dir.path(),
        s2.clone(),
        AttachmentPolicy {
            mode: Mode::On,
            allow_shared: false,
        },
        spiral_exec::attachment_run::AttachmentText {
            body: "body two",
            comment: None,
        },
        None,
        None,
        "nonce-second-run",
    );
    assert!(p2.manifest.entry("attempt-one-doc").is_none());
    assert!(p2
        .store
        .resolve(&s2, "attachment://attempt-one-doc", &p2.policy, &[])
        .is_err());

    // Reused run id with a new attempt: old root wiped by prepare.
    let p3 = RunAttachmentPlan::prepare(
        home_dir.path(),
        s1,
        AttachmentPolicy {
            mode: Mode::On,
            allow_shared: false,
        },
        spiral_exec::attachment_run::AttachmentText {
            body: "body retry",
            comment: None,
        },
        None,
        None,
        "nonce-reused-run-id",
    );
    assert!(p3.ingest_issues.is_empty());
    assert!(!old_content.exists(), "stale run root content wiped");
    assert!(p3.manifest.entry("attempt-one-doc").is_none());

    // Per-target policy override honored by run_one: global Off, target On.
    let home_t = tempfile::tempdir()?;
    let wt_t = tempfile::tempdir()?;
    let repo_t = tempfile::tempdir()?;
    let store_t = TraceStore::open(home_t.path())?;
    let mut cfg = runner_config(
        repo_t.path(),
        AttachmentPolicy {
            mode: Mode::Off,
            allow_shared: false,
        },
    );
    cfg.attachment_target_policies.insert(
        REPO.to_string(),
        AttachmentPolicy {
            mode: Mode::On,
            allow_shared: false,
        },
    );
    let gh_t = FakeGitHub::new();
    let agent_t = ScriptedAgent::new(wt_t.path(), AgentAction::Clean)?;
    let outcome_t = run_one(
        &gh_t,
        &agent_t,
        &store_t,
        &cfg,
        None,
        None,
        &make_job(issue_payload("target override")),
        412,
        None,
        &mut advance_clock(),
    );
    assert_eq!(
        outcome_t,
        RunOutcome::Finished {
            run: 412,
            status: "success".into()
        }
    );
    assert!(store_t
        .read_item(&item())
        .spans
        .iter()
        .any(|s| s.kind == "attachment_manifest" && s.run == Some(412)));

    Ok(())
}
