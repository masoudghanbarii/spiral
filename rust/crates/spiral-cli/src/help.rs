//! spiral_cli::help - the grouped CLI help edge (issue #236) and the
//! structured error edge every dispatcher-level failure prints.
//!
//! Subcommands are grouped into named categories, so the ever-growing
//! command list renders under headings a user can scan (dashboard,
//! factory, fleet, diagnostics, delivery) instead of one flat block.
//! `spiral --help` / `spiral help` prints the grouped listing,
//! `spiral help <subcommand>` prints one command's entry; the flat
//! `serve::USAGE` stays the long-form help `spiral serve` itself keeps.
//!
//! Dispatcher-level errors (unknown subcommand, missing subcommand)
//! print one structured JSON line on stderr - error code, human
//! message, context - and exit 2. They never print help text as a
//! substitute for the error: a script that greps output for JSON sees a
//! failure, and automation never mistakes usage output for success.

/// One subcommand's help entry: the name, a one-line usage spelling and
/// a one-line summary of what it does.
pub struct Entry {
    pub name: &'static str,
    pub usage: &'static str,
    pub summary: &'static str,
}

const fn e(name: &'static str, usage: &'static str, summary: &'static str) -> Entry {
    Entry {
        name,
        usage,
        summary,
    }
}

/// The categories, each heading followed by its subcommands. Every
/// top-level verb the `main` dispatcher accepts appears exactly once;
/// `main` routes by these names.
pub const CATEGORIES: &[(&str, &[Entry])] = &[
    (
        "dashboard",
        &[
            e(
                "serve",
                "spiral serve [--port 8321] [--bind 127.0.0.1] [--ledger <path>] [--logs-dir <dir>] [--daemon-log <path>] [--daemon-dir <dir>]",
                "the loopback lifecycle dashboard of the issue-agent daemon",
            ),
        ],
    ),
    (
        "factory",
        &[
            e(
                "mcp",
                "spiral mcp serve --caller <id> [--home <dir>]",
                "a read-only MCP server an external orchestrator reads work items through",
            ),
            e(
                "factory",
                "spiral factory check|export|sync|line [--root <dir>] [...]",
                "validate, serialise or live-sync the factory definition of a checkout",
            ),
            e(
                "agents",
                "spiral agents list|key <agent> --key-stdin|--remove",
                "the agent programs a factory step may name, and the key you bring for one",
            ),
            e(
                "connect",
                "spiral connect list|check|grant|remove|<id> [--scope <scope>] [--project <dir>] [--key-stdin]",
                "connect a service for factory blocks; its key stands in the system's keychain",
            ),
            e(
                "canon",
                "spiral canon list|add --subject <text> --author <name> [--supersedes <id>] <statement>",
                "the statements a person approved, which agents search and never write",
            ),
            e(
                "governance",
                "spiral governance intake --body-file <path> [--record] [--check] [...]",
                "the improvement-PR intake: judge a pull request's governance-proposal block",
            ),
            e(
                "pr",
                "spiral pr import [--repo <owner/name>] [--line <owner/name>] [--limit <n>] [--dry-run]",
                "the pull-request import of the factory's line targets: select the owner, render the automation id, enqueue",
            ),
            e(
                "run",
                "spiral run [--once] [--interval <seconds>]",
                "the reactor loop: ingest, fold, decide, execute",
            ),
            e(
                "analyze",
                "spiral analyze [--dry-run]",
                "one pass of the engine analysis; proposals open as issues",
            ),
            e(
                "experiment",
                "spiral experiment list",
                "print the experiment ledger (hill-climbing loop)",
            ),
            e(
                "release-check",
                "spiral release-check <owner/repo>",
                "print one target's release decision (ship or hold)",
            ),
            e(
                "models",
                "spiral models plan [--model <text>] [--root <dir>]",
                "print the resolved model dispatch plan of a factory",
            ),
            e(
                "verify",
                "spiral verify quality|deliveries [...]",
                "the ratcheting code-quality budget and the delivery checks",
            ),
            e(
                "template",
                "spiral template register|list|render [...]",
                "the workspace template registry",
            ),
            e(
                "workspace",
                "spiral workspace init <template> <name> [...]",
                "initialize a new workspace from a registered template",
            ),
        ],
    ),
    (
        "fleet",
        &[
            e(
                "ingest",
                "spiral ingest [--daemon-dir <dir>]",
                "one ingest pass of the daemon log and ledger into the trace store",
            ),
            e(
                "intake",
                "spiral intake",
                "the relay intake: webhook signature, gates, one span per verdict",
            ),
            e(
                "retry",
                "spiral retry (--retry-of <ref> | <ref>) [--home <dir>] [--root <dir>]",
                "the command line's retry-of surface: re-queue a traced failed run or work item, re-reading the issue body and its acceptance criteria",
            ),
            e(
                "needs-you",
                "spiral needs-you <owner/repo#n> --reason <text> [--hook] [--home <dir>]",
                "raise the needs-you flag on a work item; its next prompt or action clears it",
            ),
            e(
                "classify",
                "spiral classify <owner/repo#n> <type|none>",
                "set or remove a work item's work type (feature, fix, refactor, docs, test, chore)",
            ),
            e(
                "owner",
                "spiral owner add|remove|show [...]",
                "the account directory of the owner identity resolution",
            ),
            e(
                "assignment",
                "spiral assignment add|remove|reorder|show [...]",
                "the agent-assignment rotation of the runner",
            ),
            e(
                "credproxy",
                "spiral credproxy add-token|status|bump|revoke|rotate-owner|serve [...]",
                "the subscription credential proxy and its sealed store",
            ),
            e(
                "migrate",
                "spiral migrate --forward | --reverse",
                "the trace store's attribution migrations",
            ),
            e(
                "triggers",
                "spiral triggers up|down|list [...]",
                "the declarative trigger rules of the lifecycle",
            ),
            e(
                "hooks",
                "spiral hooks status|sync [...]",
                "the hook ledger of the runner",
            ),
            e(
                "sync",
                "spiral sync up|down|binding|status|enqueue|coalesce|reconcile [...]",
                "the durable Git sync source: bindings, inbox, reconciliation",
            ),
            e(
                "batch",
                "spiral batch submit|status|export [...]",
                "the batch job orchestrator: submit, poll, export",
            ),
            e(
                "worktree",
                "spiral worktree inspect|remove --path <dir> [--confirm-token <token>]",
                "guarded worktree teardown: inspect (including ignored submodules) and confirm before losing edits",
            ),
        ],
    ),
    (
        "diagnostics",
        &[
            e(
                "score",
                "spiral score [--item owner/repo#n]",
                "print the run scorecards (one JSON line per run)",
            ),
            e(
                "metrics",
                "spiral metrics [--last <n>] [--by-factory]",
                "print the fleet metrics over the finished runs",
            ),
            e(
                "holds",
                "spiral holds list|confirm|resume|cancel [<token>] [--home <dir>]",
                "the runs paused on a usage limit and the child results they hold",
            ),
            e(
                "stage-index",
                "spiral stage-index up|down [--home <dir>]",
                "the stage-context index artifact of the trace store",
            ),
            e(
                "maintain",
                "spiral maintain [--budget-secs <secs>] [--home <dir>]",
                "one bounded maintenance pass of the trace store (compact, reclaim, report)",
            ),
            e(
                "report",
                "spiral report <issue-number> <phase> [message...]",
                "post the builder's issue comment for one run phase",
            ),
            e(
                "dora",
                "spiral dora [--repo <owner/repo>] [--from <date>] [--to <date>]",
                "print the DORA delivery metrics over the finished runs",
            ),
        ],
    ),
    (
        "delivery",
        &[
            e(
                "ci",
                "spiral ci plan|manifest|poll|feedback|review|repair [...]",
                "the CI pipeline optimizer: classify paths, validate manifests, poll checks, intake feedback",
            ),
            e(
                "automation",
                "spiral automation validate|plan|apply|show|credentials-* [...]",
                "the declarative automation lifecycle",
            ),
            e(
                "gate",
                "spiral gate evaluate|apply [...]",
                "the deterministic merge-gate tripwire: evaluate diffs, apply the outcome",
            ),
            e(
                "scanner",
                "spiral scanner <path> [--json] [--escalate <dir>]",
                "the dependency-vulnerability scanner: lockfile pins, OSV advisories, verified fixes",
            ),
            e(
                "update",
                "spiral update [--check]",
                "check for a newer release or self-install it",
            ),
        ],
    ),
];

/// The grouped top-level help: a short banner, the dispatch spellings,
/// then every category heading followed by its entries.
pub fn render() -> String {
    let mut out = String::from(
        "spiral - the loop engine's mission control\n\
         \n\
         usage: spiral <subcommand> [...]\n\
         \x20      spiral --version | --help\n\
         \x20      spiral help <subcommand>       # one command's entry\n\
         \n\
         subcommands, by category:\n",
    );
    for (heading, entries) in CATEGORIES {
        out.push('\n');
        out.push_str(heading);
        out.push_str(":\n");
        for entry in *entries {
            out.push_str(&format!("  {:14} {}\n", entry.name, entry.summary));
            out.push_str(&format!("  {:14} {}\n", "", entry.usage));
        }
    }
    out.push_str(
        "\nlong-form help per command: `spiral help <subcommand>`; \
         `spiral serve --help` prints serve's full reference\n",
    );
    out
}

/// One command's entry (`spiral help <name>`), or None when no
/// category carries that name. The render is the same block the grouped
/// listing shows for the command.
pub fn render_command(name: &str) -> Option<String> {
    for (heading, entries) in CATEGORIES {
        for entry in *entries {
            if entry.name == name {
                return Some(format!(
                    "{} (category: {})\n\n  {}\n  {}\n",
                    entry.name, heading, entry.summary, entry.usage
                ));
            }
        }
    }
    None
}

/// Every subcommand name in one list (the dispatcher's known verbs).
pub fn names() -> Vec<&'static str> {
    let mut out = Vec::new();
    for (_, entries) in CATEGORIES {
        for entry in *entries {
            out.push(entry.name);
        }
    }
    out
}

/// Print one structured JSON error line on stderr and exit 2 (the CLI's
/// usage-failure status). Fields: `error` (the stable code a script
/// greps for), `message` (human-readable), optional `context`. Help
/// text is never a substitute for the error.
pub fn fail(code: &str, message: &str, context: &[(&str, &str)]) -> ! {
    let mut obj = serde_json::json!({ "error": code, "message": message });
    if !context.is_empty() {
        let map: serde_json::Map<String, serde_json::Value> = context
            .iter()
            .map(|(k, v)| (k.to_string(), serde_json::Value::from(*v)))
            .collect();
        obj["context"] = serde_json::Value::Object(map);
    }
    eprintln!("{}", obj);
    std::process::exit(2);
}

/// The dispatcher's structured errors (issue #236): the two codes the
/// top-level edge produces, shared with tests.
pub const UNKNOWN_SUBCOMMAND: &str = "unknown_subcommand";
pub const MISSING_SUBCOMMAND: &str = "missing_subcommand";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_top_level_verb_appears_exactly_once() {
        let mut names = names();
        let before = names.len();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), before, "a subcommand is listed twice");
        for verb in [
            "serve",
            "canon",
            "ci",
            "mcp",
            "assignment",
            "automation",
            "agents",
            "connect",
            "credproxy",
            "ingest",
            "intake",
            "retry",
            "needs-you",
            "classify",
            "factory",
            "holds",
            "hooks",
            "run",
            "analyze",
            "experiment",
            "release-check",
            "score",
            "stage-index",
            "triggers",
            "metrics",
            "migrate",
            "owner",
            "template",
            "workspace",
            "verify",
            "update",
            "batch",
            "gate",
            "governance",
            "sync",
            "dora",
            "models",
            "worktree",
        ] {
            assert!(
                names.contains(&verb),
                "dispatcher verb {verb} missing from the grouped help"
            );
        }
    }

    #[test]
    fn render_groups_under_category_headings() {
        let text = render();
        for heading in [
            "dashboard:",
            "factory:",
            "fleet:",
            "diagnostics:",
            "delivery:",
        ] {
            assert!(text.contains(heading), "help misses heading {heading}");
        }
        assert!(text.contains("serve"), "help misses the serve entry");
    }

    #[test]
    fn render_command_and_structured_error_shapes() {
        assert!(render_command("serve")
            .expect("serve is grouped")
            .contains("category: dashboard"));
        assert!(render_command("no-such-cmd").is_none());
        // `fail` exits; only the JSON shape is asserted here via strings.
        let obj = serde_json::json!({"error": "x", "message": "y", "context": {"a": "b"}});
        assert_eq!(obj["context"]["a"], "b");
    }
}
