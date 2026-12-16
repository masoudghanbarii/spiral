//! `spiral hooks` — the webhook lifecycle commands (issue #108).
//!
//! Spiral observed webhook deliveries for a long time; it never managed
//! the hooks that produce them. This edge provisions and cleans them:
//!
//!   - `spiral hooks status` — the readiness projection of the whole
//!     ledger, one JSON document (`{"hooks": {"schema": …, "repos":
//!     […]}}` — the same shape `GET /api/hooks` answers).
//!   - `spiral hooks sync <owner/repo> [--force] [--workspace <id>]` —
//!     the workspace's hook on the repository: create it when it is
//!     missing, share the existing one when it is already provisioned,
//!     adopt a same-url hook when one exists outside the ledger, and
//!     force the way in past a blockage with `--force` (the manual sync
//!     fallback).
//!
//! The flow's discipline is the claim discipline of
//! [`spiral_core::hooks`]: every ledger write is one
//! [`HookStore::with_ledger`] transaction; the repository calls (list,
//! create, delete) happen **between** transactions, never inside one —
//! no ledger lock is ever held across network I/O. Secrets: the fresh
//! signing secret exists only inside the create call's arguments and is
//! stored encrypted at rest; the CLI's own error lines carry kind names
//! only (`create_failed`, `list_failed`, …) — never a `gh` stderr, never
//! a secret, never the at-rest ciphertext.

use spiral_core::hooks::{
    acquire_claim, apply_hook_shared, force_provision, hooks_config, new_signing_secret,
    provision_plan, readiness, ProvisionPlan,
};
use spiral_exec::github::{GhCli, GitHub};
use spiral_store::hooks::HookStore;
use spiral_store::trace::spiral_home;
use std::path::Path;

/// The holder that sync runs claim as: a class, so operator reports
/// name a shape (`manual-sync`), never a machine's identity.
const SYNC_HOLDER: &str = "sync";

/// The workspace id a sync without `--workspace` provisions for.
const DEFAULT_WORKSPACE: &str = "local";

/// Run one `spiral hooks` command; returns the process exit code.
pub fn run(flags: &[String]) -> i32 {
    match flags.first().map(String::as_str) {
        Some("status") => status_cmd(&spiral_home()),
        Some("sync") => sync(&spiral_home(), &flags[1..]),
        Some("--help") | Some("-h") | Some("help") | None => {
            print_usage();
            0
        }
        Some(other) => {
            eprintln!("spiral hooks: unrecognized subcommand: {other}");
            print_usage();
            2
        }
    }
}

fn print_usage() {
    println!(
        "usage: spiral hooks status\n       \
         spiral hooks sync <owner/repo> [--force] [--workspace <id>]"
    );
}

/// `spiral hooks status`: one JSON document, the readiness projection of
/// the hook ledger (issue #108 step 8). Read-only: no ledger write, no
/// repository call, no sweep. A missing ledger is an empty projection.
fn status_cmd(home: &Path) -> i32 {
    let store = match HookStore::open(home) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("spiral hooks: could not open the hook ledger: {e:?}");
            return 1;
        }
    };
    let ledger = store.read();
    let now = crate::serve::system_now_f64();
    let projection = readiness(&ledger, now, spiral_core::hooks::DEFAULT_DELIVERY_FRESH_S);
    let document = serde_json::json!({ "hooks": projection });
    println!("{document}");
    0
}

/// `spiral hooks sync <owner/repo> [--force] [--workspace <id>]` (issue
/// #108 steps 1, 2, 7 and 9): ensure the workspace's hook on the
/// repository, with the manual-sync fallback on `--force`.
pub fn sync(home: &Path, flags: &[String]) -> i32 {
    let mut repo: Option<String> = None;
    let mut workspace = DEFAULT_WORKSPACE.to_string();
    let mut force = false;
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--force" => force = true,
            "--workspace" => {
                i += 1;
                match flags.get(i) {
                    Some(id) => workspace = id.clone(),
                    None => {
                        eprintln!("spiral hooks: --workspace requires a value");
                        return 2;
                    }
                }
            }
            "--help" | "-h" => {
                print_usage();
                return 0;
            }
            value if repo.is_none() && !value.starts_with('-') => repo = Some(value.to_string()),
            unexpected => {
                eprintln!("spiral hooks: unexpected argument {unexpected:?}");
                return 2;
            }
        }
        i += 1;
    }
    let repository = match repo {
        Some(value) if spiral_core::repo_slug::is_valid(&value) => value,
        Some(value) => {
            eprintln!(
                "spiral hooks: {value:?} is not an owner/repo pair; \
                 pass the repository as <owner>/<name>"
            );
            return 2;
        }
        None => {
            eprintln!("spiral hooks: sync requires a repository (<owner>/<name>)");
            return 2;
        }
    };

    // The configuration: `[hooks] webhook_url` and `secret_key` in the
    // home's `local.toml`. Nothing syncs without them.
    let config = match std::fs::read_to_string(home.join("local.toml"))
        .ok()
        .and_then(|text| hooks_config(&text))
    {
        Some(config) => config,
        None => {
            eprintln!(
                "spiral hooks: the hooks configuration is missing; \
                 set [hooks] webhook_url and secret_key in local.toml under the spiral home"
            );
            return 2;
        }
    };

    let store = match HookStore::open(home) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("spiral hooks: could not open the hook ledger: {e:?}");
            return 1;
        }
    };
    let gh = GhCli::new();
    let now = crate::serve::system_now_f64();
    match sync_flow(&store, &gh, &config, &repository, &workspace, force, now) {
        Outcome::Provisioned { hook_id, action } => {
            println!("{action} hook {hook_id} on {repository} for workspace {workspace}");
            0
        }
        Outcome::Failed { kind } => {
            // The kind name only: the stderr under it, and any secret
            // material inside it, never surface here (issue #108).
            eprintln!("spiral hooks: sync failed ({kind})");
            1
        }
    }
}

/// What a sync ended with. The report names the hook id and the action;
/// failures name a kind only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The hook is on the repository again (created, shared or adopted).
    Provisioned {
        /// The hook's id on the repository.
        hook_id: u64,
        /// `created`, `shared` or `adopted` — the action the flow took.
        action: &'static str,
    },
    /// The sync failed; `kind` is the class (`config_missing`,
    /// `list_failed`, `create_failed`), never the bytes underneath.
    Failed { kind: &'static str },
}

/// One driven sync (the tests' in-process edge): the same plan/apply
/// discipline `run` walks, with the [GitHub] and the store spelled out.
pub fn sync_flow(
    store: &HookStore,
    gh: &dyn GitHub,
    config: &spiral_core::hooks::HooksConfig,
    repo: &str,
    workspace: &str,
    force: bool,
    now: f64,
) -> Outcome {
    // The plan, under a short claim: add the workspace reference, take
    // the slot (or block), and share-or-create.
    let mut holder = SYNC_HOLDER;
    let mut plan = store.with_ledger(|ledger| {
        provision_plan(ledger, repo, &config.webhook_url, workspace, holder, now)
    });
    if let Ok(ProvisionPlan::Blocked { .. }) = plan {
        if !force {
            return Outcome::Failed { kind: "blocked" };
        }
        // The manual sync fallback (issue #108 step 9): force clears the
        // blockage and marks the hook for provisioning; the flow re-plans
        // as `manual-sync`, the class the operator's report names.
        holder = "manual-sync";
        store
            .with_ledger(|ledger| force_provision(ledger, repo, now))
            .ok();
        plan = store.with_ledger(|ledger| {
            provision_plan(ledger, repo, &config.webhook_url, workspace, holder, now)
        });
    }
    let Ok(planned) = plan else {
        return Outcome::Failed { kind: "ledger" };
    };
    match planned {
        ProvisionPlan::Shared { hook_id, .. } => {
            // The hook already exists, provisioned: share it in.
            let applied = store
                .with_ledger(|ledger| apply_hook_shared(ledger, repo, holder, now))
                .is_ok();
            if applied {
                Outcome::Provisioned {
                    hook_id,
                    action: "shared",
                }
            } else {
                Outcome::Failed { kind: "ledger" }
            }
        }
        ProvisionPlan::Create { .. } => {
            // The failure face of the create path (issue #202): the
            // failed attempt lands in the ledger by its class name
            // only — the claim is still ours at every failure point
            // here, and it releases with the record, so the next sync
            // retries without a staleness wait.
            let record_failure = |store: &HookStore, kind: &'static str| {
                store
                    .with_ledger(|ledger| {
                        spiral_core::hooks::apply_hook_failed(ledger, repo, holder, kind, now)
                    })
                    .ok();
                Outcome::Failed { kind }
            };
            // Reconcile with the repository first (the manual sync side's
            // second duty): a hook at this url that already exists there
            // is adopted — its id kept, its secret updated to a fresh
            // signing one — not duplicated. The repository calls are
            // *outside* the ledger transaction.
            let existing = match gh.list_repo_hooks(repo) {
                Ok(hooks) => hooks
                    .iter()
                    .find(|hook| hook.active && hook.url == config.webhook_url)
                    .cloned(),
                // The list's kind only — gh's stderr never surfaces.
                Err(_) => return record_failure(store, "list_failed"),
            };
            // The plaintext signing secret for a fresh configure exists
            // only inside the create-or-update call; the at-rest cipher
            // is what the ledger keeps.
            let plaintext = new_signing_secret(&format!("{}:{repo}", config.secret_key), now);
            let (hook, action) = match existing {
                Some(adopted) => {
                    if gh
                        .update_repo_hook_secret(repo, adopted.id, &plaintext)
                        .is_err()
                    {
                        return record_failure(store, "update_failed");
                    }
                    (
                        spiral_exec::github::RepoHook {
                            id: adopted.id,
                            active: true,
                            url: config.webhook_url.clone(),
                        },
                        "updated",
                    )
                }
                None => {
                    let hook = match gh.create_repo_hook(repo, &config.webhook_url, &plaintext) {
                        Ok(hook) => hook,
                        // The create's kind only.
                        Err(_) => return record_failure(store, "create_failed"),
                    };
                    (hook, "created")
                }
            };
            let nonce = now.max(0.0) as u64;
            let cipher =
                match spiral_core::hooks::encrypt_secret(&config.secret_key, &plaintext, nonce) {
                    Ok(cipher) => cipher,
                    Err(_) => return record_failure(store, "secret_failed"),
                };
            // The apply, back under a short transaction: the claim must
            // still be ours (a takeover in between aborts — the sync's
            // next run answers with a fresh plan then).
            let applied = store
                .with_ledger(|ledger| {
                    // The claim may have aged past the take-over guard
                    // while the repository call ran: re-take it quietly,
                    // the flow's own slot.
                    let _ = acquire_claim(ledger, repo, holder, now);
                    spiral_core::hooks::apply_hook_created(
                        ledger, repo, holder, hook.id, cipher, now,
                    )
                })
                .is_ok();
            if applied {
                Outcome::Provisioned {
                    hook_id: hook.id,
                    action,
                }
            } else {
                Outcome::Failed { kind: "ledger" }
            }
        }
        ProvisionPlan::Blocked { .. } => Outcome::Failed { kind: "blocked" },
    }
}
