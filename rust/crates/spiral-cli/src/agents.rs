//! `spiral agents` (issue #3999): the agent programs on this machine, and the
//! key a person brings for one. Without a key a program signs in by itself,
//! with the person's own subscription.

use std::path::Path;

use spiral_core::harness::{Agent, Program, Roster};
use spiral_exec::connect::project_of;
use spiral_exec::connect::vault::{Keychain, Vault};
use spiral_exec::harness::{find, installed, keep_key, key_of, roster};
use spiral_store::trace::spiral_home;

const USAGE: &str = "usage: spiral agents list
       spiral agents key <agent> --key-stdin | --remove

the agents a factory step may name with `agent:`: Claude Code, Codex and
OpenCode by their own names, and those of `agents.toml` in the Spiral home.
`key` keeps a key of your own for an agent in the system's keychain; without
one the program uses the sign-in it already has. Exits 0 on success, 1 when
the keychain refuses, 2 on usage
";

/// Run one `agents` verb; returns the process exit code.
pub fn run(argv: &[String]) -> i32 {
    let words: Vec<&str> = argv.iter().map(String::as_str).collect();
    let project = project_of(Path::new(".")).unwrap_or_default();
    let done = match (words.as_slice(), roster(&spiral_home())) {
        (_, Err(why)) => Err(why),
        (["list"], Ok(roster)) => {
            for line in list(&roster, &project, &installed(), &Keychain) {
                println!("{line}");
            }
            Ok(())
        }
        (["key", name, how @ ("--key-stdin" | "--remove")], Ok(roster)) => {
            key(&roster, &project, name, *how == "--remove", &Keychain)
        }
        _ => {
            eprint!("{USAGE}");
            return 2;
        }
    };
    match done {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("spiral agents: {why}");
            1
        }
    }
}

fn list(roster: &Roster, project: &str, here: &[Program], vault: &dyn Vault) -> Vec<String> {
    let own = roster.projects.get(project);
    let mut names: Vec<&str> = Program::KNOWN.iter().map(|one| one.word()).collect();
    let more = own.into_iter().flat_map(|own| own.agents.keys());
    names.extend(roster.agents.keys().chain(more).map(String::as_str));
    names.sort_unstable();
    names.dedup();
    let default = roster.agent(None, project, here).map(|found| found.0);
    let lines = names.into_iter().filter_map(|name| {
        let (_, agent) = roster.agent(Some(name), project, here).ok()?;
        let there = match agent.command.first() {
            Some(command) => find(command).is_some(),
            None => here.contains(&agent.program),
        };
        let key = match key_of(vault, name) {
            Ok(Some(_)) => "your key",
            Ok(None) => "its own sign-in",
            Err(_) => "key not readable",
        };
        let mut words = vec![agent.program.title().to_string()];
        words.extend(agent.model.clone());
        words.push(if there { key } else { "not installed" }.to_string());
        if default.as_deref() == Ok(name) {
            words.push("default".into());
        }
        Some(format!("{name}  {}", words.join(" · ")))
    });
    lines.collect()
}

fn key(
    roster: &Roster,
    project: &str,
    name: &str,
    remove: bool,
    vault: &dyn Vault,
) -> Result<(), String> {
    let (found, agent): (String, Agent) = roster.agent(Some(name), project, &installed())?;
    if found != name {
        return Err(format!("There is no agent `{name}`."));
    }
    if remove {
        return keep_key(vault, name, None);
    }
    if agent.key_env().is_none() {
        return Err(format!(
            "{} has no place for a key. Say `key-env` in agents.toml.",
            agent.program.title()
        ));
    }
    let key = crate::connect::key()?;
    match key.trim() {
        "" => Err("This is not a key.".into()),
        key => keep_key(vault, name, Some(key)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_exec::connect::vault::Memory;

    #[test]
    fn the_list_says_what_each_agent_runs_with() -> Result<(), String> {
        let vault = Memory::default();
        keep_key(&vault, "claude", Some("sesame"))?;
        let roster = Roster::parse(
            "default = \"reviewer\"\n[agents.reviewer]\nprogram = \"claude\"\nmodel = \"opus\"\n",
        )?;
        let lines = list(&roster, "/p", &[Program::Claude], &vault);
        assert_eq!(
            lines,
            [
                "claude  Claude Code · your key",
                "codex  Codex · not installed",
                "opencode  OpenCode · not installed",
                "reviewer  Claude Code · opus · its own sign-in · default",
            ]
        );
        assert!(key(&roster, "/p", "nobody", true, &vault).is_err());
        assert!(key(&roster, "/p", "opencode", false, &vault).is_err());
        key(&roster, "/p", "claude", true, &vault)?;
        assert_eq!(key_of(&vault, "claude")?, None);
        Ok(())
    }
}
