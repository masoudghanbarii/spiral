//! `spiral factory line run` and what goes with it (issue #3998): start a run
//! of the project's line and see it through, look at the runs, and give a run
//! a person's word.

use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use spiral_core::factory_line::engine::{Event, How, Run, State, What};
use spiral_core::factory_line::triggers::Trigger;
use spiral_core::factory_line::FILE_NAME;
use spiral_core::redact::redact;
use spiral_exec::connect::{now, project_of, Connector};
use spiral_exec::line::watch::{self, Watcher};
use spiral_exec::line::{hands::Real, read, Runner, Start};
use spiral_store::trace::spiral_home;
use spiral_store::watches;

pub const USAGE: &str = "       spiral factory line run [--file spiral.factory.yaml] [--project <dir>] [--item <item>] [--delivery <id>] [--prompt <words>]
       spiral factory line go <run>
       spiral factory line runs
       spiral factory line show <run>
       spiral factory line answer <run> <step> yes|no [--as <name>]
       spiral factory line waive <run> <criterion> --why <words> [--as <name>]
       spiral factory line hear <run> <event>
       spiral factory line watch [list | on [<dir>] | off [<dir>] | hook [<dir>]]

`run` starts the project's line and stays until it ends; without --prompt it
reads the prompt from stdin. The same --delivery twice is one run. A run that
was cut off goes on with `go`. `watch on` lets a project's line start by
itself; `watch` stays, looks for issues, keeps the schedules, hears webhooks
and sees the runs through; `hook` shows a project's webhook address on this
computer, and the secret that signs its messages. Exits 0 when the run is done, 1 when it failed
or something is wrong, 2 on usage";

fn runner() -> Runner {
    let home = spiral_home();
    let hands = Real::new(Connector::system(home.clone()));
    Runner::new(home, Arc::new(hands))
}

/// The words without a flag, and the value of each flag.
struct Asked<'a> {
    words: Vec<&'a str>,
    flags: Vec<(&'a str, &'a str)>,
}

fn asked<'a>(args: &'a [String], known: &[&str]) -> Result<Asked<'a>, String> {
    let (mut words, mut flags) = (Vec::new(), Vec::new());
    let mut rest = args.iter().map(String::as_str);
    while let Some(word) = rest.next() {
        match word.strip_prefix("--") {
            Some(flag) if known.contains(&flag) => {
                let value = rest.next().ok_or(format!("{word} wants a value"))?;
                flags.push((flag, value));
            }
            Some(_) => return Err(format!("{word} is unknown")),
            None => words.push(word),
        }
    }
    Ok(Asked { words, flags })
}

impl<'a> Asked<'a> {
    fn flag(&self, name: &str) -> Option<&'a str> {
        let mut flags = self.flags.iter();
        flags
            .find(|(flag, _)| *flag == name)
            .map(|(_, value)| *value)
    }

    /// The person who speaks: as they say, else as git knows them.
    fn who(&self) -> Result<String, String> {
        if let Some(name) = self.flag("as") {
            return Ok(name.to_string());
        }
        let out = std::process::Command::new("git")
            .args(["config", "user.name"])
            .output();
        let name = out.map_err(|error| format!("git: {error}"))?;
        let name = String::from_utf8_lossy(&name.stdout).trim().to_string();
        match name.is_empty() {
            true => Err("say who you are with --as".into()),
            false => Ok(name),
        }
    }
}

/// `None` when `verb` is not one of these.
pub fn run(verb: &str, args: &[String]) -> Option<i32> {
    let known: &[&str] = match verb {
        "run" => &["file", "project", "item", "delivery", "prompt"],
        "answer" => &["as"],
        "waive" => &["as", "why"],
        "go" | "runs" | "show" | "hear" | "watch" => &[],
        _ => return None,
    };
    let usage = |why: &str| {
        eprintln!("spiral factory line {verb}: {why}\n{USAGE}");
        Some(2)
    };
    let asked = match asked(args, known) {
        Ok(asked) => asked,
        Err(why) => return usage(&why),
    };
    let runner = runner();
    let done = match (verb, asked.words.as_slice()) {
        ("run", []) => begin(&runner, &asked),
        ("go", [id]) => drive(&runner, id),
        ("runs", []) => {
            list(&runner);
            Ok(0)
        }
        ("show", [id]) => show(&runner, id),
        ("answer", [id, step, word @ ("yes" | "no")]) => asked.who().and_then(|who| {
            runner.say(id, |run| {
                let round = turn(run, step).map_or(0, |turn| turn.0);
                run.answered(step, round, &who, *word == "yes")
            })?;
            Ok(0)
        }),
        ("waive", [id, criterion]) => asked.who().and_then(|who| {
            let why = asked.flag("why").unwrap_or("");
            runner.say(id, |run| {
                run.may_waive(criterion, &who, why)?;
                Ok(What::Waived {
                    criterion: criterion.to_string(),
                    who,
                    why: why.into(),
                })
            })?;
            Ok(0)
        }),
        ("watch", words) => match watch(runner, words) {
            Some(done) => done,
            None => return usage("that is not how it goes"),
        },
        ("hear", [id, event]) => {
            let event = event.to_string();
            runner.say(id, |_| Ok(What::Heard { event })).map(|()| 0)
        }
        _ => return usage("that is not how it goes"),
    };
    Some(done.unwrap_or_else(|why| {
        eprintln!("spiral factory line {verb}: {}", redact(&why));
        1
    }))
}

/// `None` when the words are not known.
fn watch(runner: Runner, words: &[&str]) -> Option<Result<i32, String>> {
    let home = spiral_home();
    let turn = |on: bool, dir: &str| -> Result<i32, String> {
        let project = project_of(Path::new(dir))?;
        if on {
            let file = Path::new(&project).join(FILE_NAME);
            let yaml = std::fs::read_to_string(&file)
                .map_err(|error| format!("{}: {error}", file.display()))?;
            if Trigger::all(&read(&yaml)?).is_empty() {
                return Err(
                    "This line starts only with a prompt. Add an issue, schedule or webhook trigger."
                        .into(),
                );
            }
        }
        watches::change(&home, |all| {
            all.entry(project.clone()).or_default().on = on;
        })
        .map_err(|error| error.to_string())?;
        println!("{project}: {}", if on { "watched" } else { "not watched" });
        Ok(0)
    };
    Some(match words {
        [] => Watcher::new(runner, Connector::system(home))
            .run(&|| false, &|line| println!("{line}"))
            .map(|()| 0),
        ["list"] => watched(&home),
        ["on"] => turn(true, "."),
        ["on", dir] => turn(true, dir),
        ["off"] => turn(false, "."),
        ["off", dir] => turn(false, dir),
        ["hook"] => webhook(&home, "."),
        ["hook", dir] => webhook(&home, dir),
        _ => return None,
    })
}

fn watched(home: &Path) -> Result<i32, String> {
    for (project, one) in watches::read(home).map_err(|error| error.to_string())? {
        println!("{project}  {}", if one.on { "on" } else { "off" });
        for (key, health) in one.triggers.iter().filter(|_| one.on) {
            let why = health.why.as_deref().unwrap_or("works");
            println!("  {key}  {} · {why}", health.mode);
        }
        for why in one.why.iter().filter(|_| one.on) {
            println!("  {why}");
        }
    }
    Ok(0)
}

fn webhook(home: &Path, dir: &str) -> Result<i32, String> {
    let project = project_of(Path::new(dir))?;
    let connector = Connector::system(home.into());
    let secret = watch::secret(connector.vault(), &project)?;
    println!(
        "address  http://127.0.0.1:{}/hooks/{}",
        watch::PORT,
        watch::hook(&project)
    );
    println!("secret   {secret}");
    println!("Only this computer reaches the address; a service needs a tunnel or a relay to it.");
    Ok(0)
}

/// The newest round of a step and how it stands.
fn turn(run: &Run, step: &str) -> Option<(u32, State)> {
    let mut turns = run.turns.iter().rev();
    let found = turns.find(|turn| run.id(turn.step) == step)?;
    Some((found.round, found.state))
}

fn begin(runner: &Runner, asked: &Asked) -> Result<i32, String> {
    let project = Path::new(asked.flag("project").unwrap_or("."));
    let file = match asked.flag("file") {
        Some(file) => file.into(),
        None => project.join(FILE_NAME),
    };
    let yaml =
        std::fs::read_to_string(&file).map_err(|error| format!("{}: {error}", file.display()))?;
    let prompt = match asked.flag("prompt") {
        Some(prompt) => prompt.to_string(),
        None => {
            let mut text = String::new();
            let read = std::io::stdin().read_to_string(&mut text);
            read.map_err(|error| error.to_string())?;
            text
        }
    };
    if prompt.trim().is_empty() {
        return Err("the prompt is empty".into());
    }
    // Without a name of its own, each start is a new one.
    let own = || format!("prompt-{}-{}", now(), std::process::id());
    let start = Start {
        prompt,
        item: asked.flag("item").map(str::to_string),
        trigger: "prompt".into(),
        delivery: asked.flag("delivery").map_or_else(own, str::to_string),
    };
    let (id, fresh) = runner.begin(project, &yaml, start)?;
    if !fresh {
        println!("This delivery has its run already.");
    }
    drive(runner, &id)
}

/// See a run through, saying what happens as it does.
fn drive(runner: &Runner, id: &str) -> Result<i32, String> {
    println!("run {id}");
    let yaml = runner.runs().yaml(id).map_err(|error| error.to_string())?;
    let line = read(&yaml)?;
    let ended = std::thread::scope(|scope| {
        let driving = scope.spawn(|| runner.drive(id, &|| false));
        let (mut told, mut blocked) = (0, Default::default());
        loop {
            let over = driving.is_finished();
            let events = runner.runs().events(id).unwrap_or_default();
            for event in events.iter().skip(told) {
                if let Some(text) = line_of(event) {
                    println!("{}", redact(&text));
                }
                if let What::Started { step, .. } = &event.what {
                    let asks = line.step(step).filter(|one| one.block == "flow.approval");
                    if let Some(asks) = asks {
                        let who = asks.text("who").unwrap_or("owner");
                        let what = asks.text("ask").unwrap_or("Go on?");
                        println!("  {who}: {}", redact(what));
                        println!("  spiral factory line answer {id} {step} yes|no");
                    }
                }
            }
            told = events.len();
            let now = runner.runs().blocked(id);
            if now != blocked {
                for (step, why) in &now {
                    println!("■ {step} is blocked: {}", why.join(". "));
                }
                blocked = now;
            }
            if over {
                break driving
                    .join()
                    .unwrap_or_else(|_| Err("Spiral itself failed.".into()));
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    })?;
    Ok(match ended {
        Some((How::Done, _)) => 0,
        _ => 1,
    })
}

fn line_of(event: &Event) -> Option<String> {
    let nth = |round: &u32| match round {
        1 => String::new(),
        round => format!(" (round {round})"),
    };
    Some(match &event.what {
        What::Began { .. } => return None,
        What::Started {
            step,
            round,
            undoes,
        } => match undoes {
            Some(other) => format!("↶ {step} undoes {other}"),
            None => format!("▸ {step}{}", nth(round)),
        },
        What::Done {
            step, round, out, ..
        } => {
            let value = |key: &str| out.values.get(key).map(String::as_str);
            let most = ["verdict", "version", "url"].map(value);
            let most: Vec<&str> = most.into_iter().flatten().collect();
            format!("✓ {step}{} {}", nth(round), most.join(" "))
                .trim_end()
                .to_string()
        }
        What::Failed {
            step, round, why, ..
        } => format!("✕ {step}{}: {why}", nth(round)),
        What::Part {
            step, part, why, ..
        } if why.is_empty() => {
            format!("✓ {step}, part {}", part + 1)
        }
        What::Part {
            step, part, why, ..
        } => format!("✕ {step}, part {}: {why}", part + 1),
        What::Proven { fact, holds, by } => {
            let sign = if *holds { "✓" } else { "✕" };
            format!("{sign} {fact}, says {by}")
        }
        What::Heard { event } => format!("heard {event}"),
        What::Waived {
            criterion,
            who,
            why,
        } => format!("{who} waived {criterion}: {why}"),
        What::Returned { to, missing } => {
            format!("↺ back to {to}: missing {}", missing.join(", "))
        }
        What::Ended { how, why } => format!("{}: {why}", word(*how)),
    })
}

fn word(how: How) -> &'static str {
    match how {
        How::Done => "done",
        How::Failed => "failed",
        How::Stopped => "stopped",
    }
}

fn list(runner: &Runner) {
    for about in runner.runs().all() {
        let events = runner.runs().events(&about.id).unwrap_or_default();
        let state = match events.last().map(|event| &event.what) {
            Some(What::Ended { how, .. }) => word(*how),
            _ if !runner.runs().blocked(&about.id).is_empty() => "blocked",
            _ => "open",
        };
        let prompt = about.prompt.lines().next().unwrap_or("");
        let line = format!("{}  {state}  {}  {prompt}", about.id, about.line);
        println!("{}", redact(&line));
    }
}

fn show(runner: &Runner, id: &str) -> Result<i32, String> {
    let words = |error: std::io::Error| error.to_string();
    let events = runner.runs().events(id).map_err(words)?;
    for line in events.iter().filter_map(line_of) {
        println!("{}", redact(&line));
    }
    for (step, why) in runner.runs().blocked(id) {
        println!("■ {step} is blocked: {}", why.join(". "));
    }
    let line = read(&runner.runs().yaml(id).map_err(words)?)?;
    for (name, standing) in Run::of(&line, &events).criteria() {
        let sign = if standing.holds() { "✓" } else { "·" };
        println!("{sign} {name}");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbs_take_their_own_flags_only() {
        let words = |text: &str| -> Vec<String> { text.split(' ').map(String::from).collect() };
        let args = words("one ask yes --as Ada");
        let asked_for = asked(&args, &["as"]);
        assert!(asked_for.is_ok_and(|asked| {
            asked.words == ["one", "ask", "yes"] && asked.who() == Ok("Ada".into())
        }));
        assert!(asked(&words("--why"), &["why"]).is_err());
        assert!(asked(&words("--as x"), &[]).is_err());
        assert_eq!(run("check", &[]), None);
        assert_eq!(run("run", &words("--bad x")), Some(2));
        assert_eq!(run("answer", &words("one ask maybe")), Some(2));
    }
}
