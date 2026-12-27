//! `spiral factory line run` and what goes with it (issue #3998): start a run
//! of the project's line and see it through, look at the runs, and give a run
//! a person's word.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use spiral_core::factory_line::engine::{Act, Event, How, Run, State, What};
use spiral_core::factory_line::proof::Proof;
use spiral_core::factory_line::triggers::Trigger;
use spiral_core::factory_line::{Line, FILE_NAME};
use spiral_core::redact::redact;
use spiral_exec::connect::{now, project_of, Connector};
use spiral_exec::line::shown::{proof, shown};
use spiral_exec::line::watch::{self, Watcher};
use spiral_exec::line::{hands::Real, read, Runner, Start};
use spiral_store::line_runs::Blocked;
use spiral_store::line_runs::LineRuns;
use spiral_store::trace::spiral_home;
use spiral_store::watches;

pub const USAGE: &str = "       spiral factory line run [--file spiral.factory.yaml] [--project <dir>] [--item <item>] [--delivery <id>] [--prompt <words>]
       spiral factory line go <run>
       spiral factory line runs
       spiral factory line show <run>
       spiral factory line answer <run> <step> yes|no [--as <name>]
       spiral factory line waive <run> <criterion> --why <words> [--as <name>]
       spiral factory line hear <run> <event>
       spiral factory line scopes [--file spiral.factory.yaml] [--project <dir>]
       spiral factory line proof <run> [--out <file>]
       spiral factory line proof --check <file>
       spiral factory line watch [list | on [<dir>] | off [<dir>] | hook [<dir>]]

`run` starts the project's line and stays until it ends; without --prompt it
reads the prompt from stdin. The same --delivery twice is one run. A run that
was cut off goes on with `go`. `watch on` lets a project's line start by
itself; `watch` stays, looks for issues, keeps the schedules, hears webhooks
and sees the runs through; `hook` shows a project's webhook address on this
computer, and the secret that signs its messages. `scopes` shows what each
step may touch. `proof` writes what a run can show for itself, as JSON or, to
a file that ends in .md, to read; `--check` says whether one was changed. Exits 0 when the run is done, 1 when it failed
or something is wrong, 2 on usage";

/// Which program holds the one that does the work. An agent of the run hands
/// it on to what it starts, so only the holder's own child goes by it.
const HELD: &str = "SPIRAL_LINE_HELD";

/// Run `spiral factory line <args>` as a program of its own that lives as long
/// as this one: Ctrl-C, a closed window or a kill ends this one, its stdin
/// closes, and it stops the agents and leaves the run whole.
fn held(args: &[&str]) -> Result<i32, String> {
    let words = |error: std::io::Error| error.to_string();
    let mut command = Command::new(std::env::current_exe().map_err(words)?);
    command
        .args(["factory", "line"])
        .args(args)
        .env(HELD, std::process::id().to_string())
        .stdin(Stdio::piped());
    // Ctrl-C is for this one alone.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command.spawn().map_err(words)?;
    // Waiting would close it.
    let _line = child.stdin.take();
    let status = child.wait().map_err(words)?;
    Ok(status.code().unwrap_or(1))
}

fn is_held() -> bool {
    #[cfg(unix)]
    let parent = std::os::unix::process::parent_id().to_string();
    #[cfg(not(unix))]
    let parent = std::env::var(HELD).unwrap_or_default();
    std::env::var(HELD).is_ok_and(|by| by == parent)
}

/// Says when whoever holds this program is gone.
fn let_go() -> Arc<AtomicBool> {
    let gone = Arc::new(AtomicBool::new(false));
    let tell = gone.clone();
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        tell.store(true, Ordering::Relaxed);
    });
    gone
}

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
        "scopes" => &["file", "project"],
        "proof" => &["out", "check"],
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
        ("go", [id]) if is_held() => drive(&runner, id),
        ("go", [id]) => held(&["go", id]),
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
        ("scopes", []) => scopes(&asked),
        ("proof", [id]) => prove(id, asked.flag("out")),
        ("proof", []) if asked.flag("check").is_some() => {
            check(asked.flag("check").unwrap_or_default())
        }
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
        [] if !is_held() => held(&["watch"]),
        [] => {
            let gone = let_go();
            Watcher::new(runner, Connector::system(home))
                .run(&|| gone.load(Ordering::Relaxed), &|line| println!("{line}"))
                .map(|()| 0)
        }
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

/// What each step may touch in the project.
fn scopes(asked: &Asked) -> Result<i32, String> {
    let project = Path::new(asked.flag("project").unwrap_or("."));
    let file = match asked.flag("file") {
        Some(file) => file.into(),
        None => project.join(FILE_NAME),
    };
    let yaml =
        std::fs::read_to_string(&file).map_err(|error| format!("{}: {error}", file.display()))?;
    let shown = shown(&spiral_home(), project, &read(&yaml)?);
    if shown.scopes.is_empty() {
        println!("No step of this line touches a service.");
    }
    let mut free = true;
    for row in &shown.scopes {
        println!("{} · {}", row.step, row.title);
        for need in &row.needs {
            match row.blocked.iter().find(|lack| lack.need == *need) {
                Some(lack) => println!("  ■ {lack}"),
                None => println!("  ✓ {need}"),
            }
        }
        free &= row.blocked.is_empty();
    }
    Ok(if free { 0 } else { 1 })
}

fn prove(id: &str, out: Option<&str>) -> Result<i32, String> {
    let proof = proof(&spiral_home(), id)?;
    match out {
        None => print!("{}", proof.json()),
        Some(path) => {
            let text = match path.ends_with(".md") {
                true => proof.markdown(),
                false => proof.json(),
            };
            std::fs::write(path, text).map_err(|error| format!("{path}: {error}"))?;
            println!("{path}");
        }
    }
    Ok(0)
}

/// Whether a proof is as it was made, and is that of the run here, if the run
/// is here.
fn check(path: &str) -> Result<i32, String> {
    let text = std::fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?;
    let given = Proof::read(&text)?;
    if !given.whole(&text) {
        println!("✕ It was changed after it was made.");
        return Ok(1);
    }
    println!(
        "✓ It matches its own digest. Anyone can make a new one, so this does not say who made it."
    );
    let home = spiral_home();
    // What is no run's name is no run here, either.
    let here = match LineRuns::open(&home).folder(&given.run) {
        Ok(folder) => folder
            .try_exists()
            .map_err(|error| format!("{}: {error}", folder.display()))?,
        Err(_) => false,
    };
    if !here {
        println!("· The run is not on this computer, so only the file was checked.");
        return Ok(0);
    }
    // The run is here, so one that cannot be read settles nothing.
    let own = proof(&home, &given.run)?;
    if !own.agrees(&given) {
        println!("✕ The run on this computer says otherwise, or went on since.");
        return Ok(1);
    }
    println!("✓ The run on this computer says the same.");
    if own.unread != given.unread {
        println!(
            "! Trace lines that could not be read: {} here, {} in the file.",
            own.unread, given.unread
        );
    }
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
    held(&["go", &id])
}

/// See a run through, saying what happens as it does.
fn drive(runner: &Runner, id: &str) -> Result<i32, String> {
    println!("run {id}");
    let gone = let_go();
    let ended = std::thread::scope(|scope| {
        let driving = scope.spawn(|| runner.drive(id, &|| gone.load(Ordering::Relaxed)));
        let mut told = Told::new();
        loop {
            let over = driving.is_finished();
            for (id, name) in family(runner, id) {
                tell(runner, &id, &name, told.entry(id.clone()).or_default());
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

/// How far each run was told: its events, what blocks it, and what it
/// waits for.
type Told = BTreeMap<String, (usize, Blocked, Vec<String>)>;

/// The run and the runs that are parts of it, each with what goes before its
/// lines.
fn family(runner: &Runner, id: &str) -> Vec<(String, String)> {
    let runs = runner.runs();
    let line = runs.yaml(id).ok().and_then(|yaml| read(&yaml).ok());
    let mut all = vec![(id.to_string(), String::new())];
    // Only these run other lines; to look at every run costs something.
    let calls = |line: Line| line.steps.iter().any(|step| step.text("line").is_some());
    if !line.is_some_and(calls) {
        return all;
    }
    let known = runs.all();
    let mut at = 0;
    while let Some((parent, before)) = all.get(at).cloned() {
        // Oldest first, as they began.
        let parts = known.iter().rev();
        let parts = parts.filter(|one| one.parent.as_ref() == Some(&parent));
        all.extend(parts.map(|one| (one.id.clone(), format!("{before}{}: ", one.line))));
        at += 1;
    }
    all
}

/// Say what is new in one run.
fn tell(runner: &Runner, id: &str, name: &str, told: &mut (usize, Blocked, Vec<String>)) {
    let events = runner.runs().events(id).unwrap_or_default();
    let line = runner
        .runs()
        .yaml(id)
        .ok()
        .and_then(|yaml| read(&yaml).ok());
    for event in events.iter().skip(told.0) {
        if let Some(text) = line_of(event) {
            println!("{name}{}", redact(&text));
        }
        let What::Started { step, .. } = &event.what else {
            continue;
        };
        let asks = line.as_ref().and_then(|line| line.step(step));
        if let Some(asks) = asks.filter(|one| one.block == "flow.approval") {
            let who = asks.text("who").unwrap_or("owner");
            let what = asks.text("ask").unwrap_or("Go on?");
            println!("  {who}: {}", redact(what));
            println!("  spiral factory line answer {id} {step} yes|no");
        }
    }
    told.0 = events.len();
    let mut waits = Vec::new();
    if let Some(line) = &line {
        let run = Run::of(line, &events);
        for act in run.next(now()) {
            if let Act::Prove(fact) = act {
                waits.push(format!("waits until `{fact}` holds"));
            }
        }
        for one in run.wants_word(now()) {
            waits.push(format!(
                "`{one}` does not hold. The run ends in a day, unless a person waives it: spiral factory line waive {id} {one} --why <words>"
            ));
        }
    }
    for one in waits.iter().filter(|one| !told.2.contains(one)) {
        println!("◌ {name}{one}");
    }
    told.2 = waits;
    let now = runner.runs().blocked(id);
    if now != told.1 {
        for (step, why) in &now {
            println!("■ {name}{step} is blocked: {}", why.join(". "));
        }
        told.1 = now;
    }
}

/// Whether a person must say yes or no before the run goes on.
fn asks(runner: &Runner, id: &str, events: &[Event]) -> bool {
    let line = runner
        .runs()
        .yaml(id)
        .ok()
        .and_then(|yaml| read(&yaml).ok());
    line.is_some_and(|line| {
        let run = Run::of(&line, events);
        let mut turns = run.turns.iter();
        turns.any(|turn| {
            turn.state == State::Running && line.steps[turn.step].block == "flow.approval"
        })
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
            _ if asks(runner, &about.id, &events) => "asks",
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
