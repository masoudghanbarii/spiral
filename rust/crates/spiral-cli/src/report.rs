//! spiral-cli::report — the builder's reporter command (issue #41):
//! `spiral report <num> <phase> [message...]`, the two `{{reporter_command}}`
//! occurrences of `factory/prompts/builder.md` resolve to. The shape of the
//! comment is the core's [`spiral_core::runner::report_comment`] — the
//! daemon's `agent-report.sh` body, byte for byte: the icon, the
//! `**Issue agent · run N · phase** · \`model\`` title, the message, the
//! anti-loop marker last.
//!
//! The context comes from the environment the runner sets for the
//! builder's child: `SPIRAL_RUN_ID`, `SPIRAL_MODEL`, `SPIRAL_REPO` and
//! `SPIRAL_MARKER`. The daemon's `ISSUE_AGENT_*` spellings are read as
//! fallbacks for the cutover window (ADR-0001 Phase 5). The marker also
//! falls back to the spiral home's `local.toml` and then to the default.
//!
//! Exit codes: 0 posted, 2 otherwise — a missing environment, an unknown
//! phase, or gh failing (offline, rate limit). Nothing is ever printed
//! for a successful report.

use spiral_core::runner::{report_comment, runner_home_config, Phase, DEFAULT_MARKER};
use spiral_exec::github::{GhCli, GitHub};
use spiral_store::trace::spiral_home;

/// The usage text (also a block of the top-level `spiral --help`).
pub const USAGE: &str = "usage: spiral report <issue-number> <phase> [message...]\n\nthe builder's issue comment (issue #41): posts one comment of the\n**Issue agent · run N · phase** shape with the anti-loop marker; the\nrun id, model, repository and marker come from the environment the\nrunner hands the builder (SPIRAL_RUN_ID / SPIRAL_MODEL / SPIRAL_REPO /\nSPIRAL_MARKER, with the daemon's ISSUE_AGENT_* spellings as fallbacks);\nphase is one of queued, start, progress, warn, summary, done, fail;\nexits 0 on a posted comment, otherwise 2\n";

/// The reporter's environment of one call (issue #41): what the runner's
/// child carries and what the CLI needs to name a comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReporterEnv {
    /// The run id (`SPIRAL_RUN_ID`; the daemon's 0 default).
    pub run: u64,
    /// The model of the report (`SPIRAL_MODEL`; empty renders `auto`).
    pub model: String,
    /// The repository full name (`SPIRAL_REPO`) — required.
    pub repo: String,
    /// The reporter marker (`SPIRAL_MARKER`, else the spiral home's
    /// `local.toml`, else the default).
    pub marker: String,
}

impl ReporterEnv {
    /// Read the environment through `lookup` — the tests inject a map,
    /// the command reads the process environment. `None` when the
    /// repository is unnamed: without it no comment can be addressed.
    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Option<ReporterEnv> {
        let first = |keys: &[&str]| {
            keys.iter()
                .find_map(|key| lookup(key).filter(|value| !value.trim().is_empty()))
        };
        let run = first(&["SPIRAL_RUN_ID", "ISSUE_AGENT_RUN_ID"])
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let model = first(&["SPIRAL_MODEL", "ISSUE_AGENT_MODEL"]).unwrap_or_default();
        let repo = first(&["SPIRAL_REPO", "ISSUE_AGENT_REPO"])?;
        let marker = first(&["SPIRAL_MARKER", "ISSUE_AGENT_MARKER"])
            .unwrap_or_else(|| home_marker().unwrap_or_else(|| DEFAULT_MARKER.to_string()));
        Some(ReporterEnv {
            run,
            model,
            repo,
            marker,
        })
    }

    /// The process environment's shape ([`run`]).
    pub fn from_env() -> Option<ReporterEnv> {
        Self::from_lookup(&|key| std::env::var(key).ok())
    }
}

/// The marker of the spiral home's `local.toml`, when it names one.
fn home_marker() -> Option<String> {
    let text = std::fs::read_to_string(spiral_home().join("local.toml")).ok()?;
    runner_home_config(&text).map(|home| home.marker)
}

/// The command: [`run`] with the process environment (issue #41).
pub fn run(flags: &[String]) -> i32 {
    run_lookup(flags, &|key| std::env::var(key).ok())
}

/// The command with the environment lookup spelled out (the tests'
/// entry). One flag set: `<issue-number> <phase> [message words...]`;
/// the words join with spaces — the reporter's one message.
pub fn run_lookup(flags: &[String], lookup: &dyn Fn(&str) -> Option<String>) -> i32 {
    let number = match flags.first().map(|flag| flag.parse::<u64>()) {
        Some(Ok(number)) => number,
        _ => {
            eprint!("{USAGE}");
            return 2;
        }
    };
    let Some(phase) = flags.get(1).and_then(|word| Phase::from_name(word)) else {
        eprintln!(
            "spiral report: unknown phase {:?}; one of queued, start, \
             progress, warn, summary, done, fail",
            flags.get(1).map(String::as_str).unwrap_or("")
        );
        return 2;
    };
    let message = flags[2..].join(" ");
    let Some(env) = ReporterEnv::from_lookup(lookup) else {
        eprintln!(
            "spiral report: the repository is unnamed; set SPIRAL_REPO \
             (or ISSUE_AGENT_REPO) in the environment"
        );
        return 2;
    };

    let body = report_comment(phase, env.run, &env.model, &message, &env.marker);
    match GhCli::new().comment(&env.repo, number, &body) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("spiral report: the comment did not land: {e}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ReporterEnv;
    use super::{report_comment, run_lookup, Phase, DEFAULT_MARKER};
    use std::collections::BTreeMap;

    /// A lookup over a fixed map.
    fn lookup_of<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key| map.get(key).cloned()
    }

    fn flags(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn env_reads_spiral_names_with_daemon_fallbacks() {
        // The SPIRAL_* names win over the ISSUE_AGENT_* ones.
        let env = ReporterEnv::from_lookup(&lookup_of(&[
            ("SPIRAL_RUN_ID", "12"),
            ("ISSUE_AGENT_RUN_ID", "9"),
            ("SPIRAL_MODEL", "alpha/beta"),
            ("SPIRAL_REPO", "masoudghanbarii/spiral"),
            ("SPIRAL_MARKER", "<!-- mine -->"),
        ]))
        .expect("the repo names itself");
        assert_eq!(env.run, 12);
        assert_eq!(env.model, "alpha/beta");
        assert_eq!(env.repo, "masoudghanbarii/spiral");
        assert_eq!(env.marker, "<!-- mine -->");
    }

    #[test]
    fn env_falls_back_to_daemon_spellings_and_defaults() {
        let env = ReporterEnv::from_lookup(&lookup_of(&[
            ("ISSUE_AGENT_RUN_ID", "7"),
            ("ISSUE_AGENT_MODEL", "gamma"),
            ("ISSUE_AGENT_REPO", "masoudghanbarii/spiral"),
        ]))
        .expect("the daemon env names a repo too");
        assert_eq!(env.run, 7);
        assert_eq!(env.model, "gamma");
        assert_eq!(env.marker, DEFAULT_MARKER);
    }

    #[test]
    fn env_without_a_repo_is_none() {
        assert!(ReporterEnv::from_lookup(&lookup_of(&[("SPIRAL_RUN_ID", "7")])).is_none());
    }

    #[test]
    fn a_non_numeric_run_id_is_the_default_zero() {
        let env = ReporterEnv::from_lookup(&lookup_of(&[
            ("SPIRAL_RUN_ID", "not-a-number"),
            ("SPIRAL_REPO", "owner/repo"),
        ]))
        .expect("the repo names itself");
        assert_eq!(env.run, 0);
    }

    #[test]
    fn usage_error_without_a_number() {
        let code = run_lookup(&flags(&["report"]), &lookup_of(&[("SPIRAL_REPO", "o/r")]));
        assert_eq!(code, 2);
    }

    #[test]
    fn unknown_phase_is_an_error() {
        let code = run_lookup(
            &flags(&["7", "midway", "message"]),
            &lookup_of(&[("SPIRAL_REPO", "o/r")]),
        );
        assert_eq!(code, 2);
    }

    #[test]
    fn an_unaddressable_report_is_an_error() {
        // No repo env: the report cannot go anywhere.
        let code = run_lookup(&flags(&["7", "summary", "done"]), &lookup_of(&[]));
        assert_eq!(code, 2);
    }

    /// The body of a posted comment, captured instead of sent: the
    /// gh-bound path is exercised above only for its exit codes — the
    /// byte shape lives in the core's report_comment tests.
    #[test]
    fn the_body_carries_the_reporter_shape() {
        let body = report_comment(
            Phase::Summary,
            41,
            "",
            "shipped via PR 42, tag v0.2.0",
            DEFAULT_MARKER,
        );
        assert_eq!(
            body,
            format!(
                "✅ **Issue agent · run 41 · summary** · `auto`\n\nshipped via \
                 PR 42, tag v0.2.0\n{DEFAULT_MARKER}"
            )
        );
    }

    #[test]
    fn empty_message_still_carries_the_marker() {
        let body = report_comment(Phase::Progress, 3, "alpha", "", DEFAULT_MARKER);
        assert_eq!(
            body,
            format!("▶️ **Issue agent · run 3 · progress** · `alpha`\n\n{DEFAULT_MARKER}")
        );
    }
}
