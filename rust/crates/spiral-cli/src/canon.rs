//! `spiral canon` (issue #5220): the one way a statement enters the canon.
//! Writing takes a person at a terminal; a run's shell has none.

use std::io::IsTerminal as _;

use spiral_core::memory_tiers::{current, history};
use spiral_store::canon_store;
use spiral_store::trace::spiral_home;

pub const USAGE: &str = "usage: spiral canon list
       spiral canon add --subject <text> --author <name> [--supersedes <id>] <statement>";

/// Why this process may not write the canon.
fn refusal(terminal: bool, inside_a_run: bool) -> Option<&'static str> {
    if inside_a_run {
        Some("canon is written by people: this process is part of an agent run")
    } else if !terminal {
        Some("canon is written by people: run this from a terminal")
    } else {
        None
    }
}

pub fn run(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("list") if args.len() == 1 => list(),
        Some("add") => add(&args[1..]),
        _ => {
            eprintln!("{USAGE}");
            2
        }
    }
}

fn list() -> i32 {
    match canon_store::read(&spiral_home()) {
        Ok(log) => {
            for entry in current(&log) {
                println!(
                    "{} [{}] {} ({}, {})",
                    entry.id, entry.subject, entry.statement, entry.author, entry.ts
                );
                for old in history(&log, entry) {
                    println!("  replaced {}: {} ({})", old.id, old.statement, old.author);
                }
            }
            0
        }
        Err(e) => {
            eprintln!("spiral canon: {e}");
            1
        }
    }
}

fn add(args: &[String]) -> i32 {
    let (mut subject, mut author, mut supersedes) = (None, None, None);
    let mut statement = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--subject" => subject = args.next(),
            "--author" => author = args.next(),
            "--supersedes" => match args.next().and_then(|id| id.parse().ok()) {
                Some(id) => supersedes = Some(id),
                None => {
                    eprintln!("{USAGE}");
                    return 2;
                }
            },
            _ => statement.push(arg.as_str()),
        }
    }
    let (Some(subject), Some(author)) = (subject, author) else {
        eprintln!("{USAGE}");
        return 2;
    };
    let inside_a_run = std::env::var_os("SPIRAL_AGENT_CONTEXT_FILE").is_some()
        || std::env::var_os("SPIRAL_RUN_ID").is_some();
    if let Some(why) = refusal(std::io::stdin().is_terminal(), inside_a_run) {
        eprintln!("spiral canon: {why}");
        return 1;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |since| since.as_secs_f64());
    let ts = spiral_core::lifecycle::iso(Some(now)).unwrap_or_default();
    match canon_store::append(
        &spiral_home(),
        subject,
        &statement.join(" "),
        author,
        &ts,
        supersedes,
    ) {
        Ok(entry) => {
            println!("canon entry {} added", entry.id);
            0
        }
        Err(e) => {
            eprintln!("spiral canon: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::refusal;

    #[test]
    fn only_a_person_at_a_terminal_writes() {
        assert!(refusal(true, false).is_none());
        assert!(refusal(false, false).is_some());
        assert!(refusal(true, true).is_some());
    }
}
