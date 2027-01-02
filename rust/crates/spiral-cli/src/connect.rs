//! `spiral connect` (issue #3997): connect a service, say which projects may
//! use it, and take it away again. The key goes from the browser's sign-in or
//! from stdin into the system's keychain; it is never printed, and never an
//! argument, where a process list would show it.

use std::io::{BufReader, IsTerminal, Read};
use std::path::Path;
use std::process::Stdio;

use spiral_core::connectors::{manifest, manifests, Connection, Manifest, Reach, Use};
use spiral_exec::connect::vault::Key;
use spiral_exec::connect::{open, project_of, Connector, Wish};
use spiral_exec::mcp;
use spiral_store::connections;
use spiral_store::trace::spiral_home;

const USAGE: &str = "usage: spiral connect list
       spiral connect <id> [--scope <scope>]... [--project <dir>]... [--host <host>] [--account <email>] [--key-stdin]
       spiral connect grant <id> --shared | --project <dir>...
       spiral connect check [<id>]
       spiral connect remove <id>
       spiral connect mcp-key <server> --key-stdin | --remove

connect a service, to use it in factory blocks. `list` shows every connector,
its scopes and what is granted. `connect <id>` signs in with the browser;
with --key-stdin it reads a key you made from stdin instead, as in
`gh auth token | spiral connect github --key-stdin`. Without --scope it asks
for every scope of the connector; without --project every project may use it.
For `folders`, --account is the folder a run may put files into. `mcp-key`
keeps the key of a server named in mcp.toml in the Spiral home.
Keys stand in the system's keychain, never in a file, a log or a trace.
Exits 0 on success, 1 when the service or the keychain refuses, 2 on usage
";

#[derive(Debug, Default, PartialEq, Eq)]
struct Asked {
    ids: Vec<String>,
    scopes: Vec<String>,
    projects: Vec<String>,
    host: Option<String>,
    account: String,
    shared: bool,
    key: bool,
    remove: bool,
}

fn read(argv: &[String]) -> Result<Asked, String> {
    let mut asked = Asked::default();
    let mut words = argv.iter();
    while let Some(word) = words.next() {
        let mut value = || {
            let next = words.next().filter(|next| !next.starts_with("--"));
            next.cloned().ok_or(format!("{word} wants a value"))
        };
        match word.as_str() {
            "--scope" => asked.scopes.push(value()?),
            "--project" => asked.projects.push(value()?),
            "--host" => asked.host = Some(value()?),
            "--account" => asked.account = value()?,
            "--shared" => asked.shared = true,
            "--key-stdin" => asked.key = true,
            "--remove" => asked.remove = true,
            other if other.starts_with('-') => return Err(format!("{other} is unknown")),
            id => asked.ids.push(id.to_string()),
        }
    }
    Ok(asked)
}

/// Run one `connect` verb; returns the process exit code.
pub fn run(argv: &[String]) -> i32 {
    run_with(&Connector::system(spiral_home()), argv)
}

fn run_with(connector: &Connector, argv: &[String]) -> i32 {
    let usage = |why: String| {
        eprintln!("spiral connect: {why}");
        eprint!("{USAGE}");
        2
    };
    let asked = match read(argv) {
        Ok(asked) => asked,
        Err(why) => return usage(why),
    };
    let ids: Vec<&str> = asked.ids.iter().map(String::as_str).collect();
    let done = match ids.as_slice() {
        ["list"] => list(connector),
        ["check"] => check(connector, None),
        ["check", id] => check(connector, Some(id)),
        ["remove", id] => connector
            .disconnect(id)
            .map(|()| println!("{id} is disconnected.")),
        ["grant", id] if asked.shared != asked.projects.is_empty() => {
            return usage("say --shared, or --project <dir>".into())
        }
        ["grant", id] => reach(&asked).and_then(|reach| {
            connector.grant(id, reach)?;
            println!("{id} is granted.");
            Ok(())
        }),
        ["mcp-key", server] if asked.key != asked.remove => {
            mcp_key(connector, server, asked.remove)
        }
        [id] => match manifest(id) {
            Some(one) => match asked.scopes.iter().find(|scope| one.scope(scope).is_none()) {
                Some(scope) => return usage(format!("{id} has no scope `{scope}`")),
                None => connect(connector, one, &asked),
            },
            None => return usage(format!("there is no connector `{id}`")),
        },
        _ => return usage("say what to connect".into()),
    };
    match done {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("spiral connect: {why}");
            1
        }
    }
}

fn reach(asked: &Asked) -> Result<Reach, String> {
    if asked.projects.is_empty() {
        return Ok(Reach::Shared);
    }
    let projects = asked.projects.iter();
    let projects: Result<Vec<_>, _> = projects.map(|dir| project_of(Path::new(dir))).collect();
    projects.map(Reach::Projects)
}

fn mcp_key(connector: &Connector, server: &str, remove: bool) -> Result<(), String> {
    let name = mcp::key_name(server);
    if remove {
        return connector.vault().remove(&name);
    }
    if !mcp::servers(connector.home())?.contains_key(server) {
        return Err(format!("There is no MCP server `{server}` in mcp.toml."));
    }
    let key = key()?;
    let key = Key {
        key: key.trim().to_string(),
        refresh: None,
    };
    match key.key.is_empty() {
        true => Err("This is not a key.".into()),
        false => connector.vault().set(&name, &key),
    }
}

fn list(connector: &Connector) -> Result<(), String> {
    let all = connections::read(connector.home()).map_err(|error| error.to_string())?;
    for one in manifests() {
        println!("{}  {}", one.id, state(all.get(&one.id)));
        if let Some(why) = renewal_trouble(connector, &one.id, all.get(&one.id)) {
            println!("  the last key renewal failed: {why}");
        }
        for scope in &one.scopes {
            let granted = all.get(&one.id);
            let granted = granted.is_some_and(|got| got.scopes.contains(&scope.id));
            let sign = if granted { "✓" } else { "·" };
            let used = match scope.used {
                Use::Intake => " (starts work)",
                Use::Work => "",
            };
            println!(
                "  {sign} {}  {}: {}{used}",
                scope.id, scope.name, scope.about
            );
        }
    }
    Ok(())
}

/// Why the newest renewal failed, unless the connection was made or found
/// working since.
fn renewal_trouble(connector: &Connector, id: &str, one: Option<&Connection>) -> Option<String> {
    let last = connections::last_refresh(connector.home(), id)?;
    let checked = one?.checked;
    last.failed.filter(|_| last.at >= checked)
}

fn state(connection: Option<&Connection>) -> String {
    let Some(one) = connection else {
        return "not connected".into();
    };
    let reach = match &one.reach {
        Reach::Shared => "every project".to_string(),
        Reach::Projects(projects) => projects.join(", "),
    };
    let works = if one.expired {
        "needs attention"
    } else {
        "connected"
    };
    format!("{works} as {}, for {reach}", one.account)
}

fn check(connector: &Connector, id: Option<&str>) -> Result<(), String> {
    let ids: Vec<String> = match id {
        Some(id) => vec![id.to_string()],
        None => connections::read(connector.home())
            .map_err(|error| error.to_string())?
            .into_keys()
            .collect(),
    };
    let mut wrong = Vec::new();
    for id in ids {
        match connector.check(&id) {
            Ok(true) => println!("{id} works."),
            Ok(false) => wrong.push(format!("{id} does not work.")),
            Err(why) => wrong.push(format!("{id}: {why}")),
        }
    }
    match wrong.is_empty() {
        true => Ok(()),
        false => Err(wrong.join(" ")),
    }
}

fn connect(connector: &Connector, one: &Manifest, asked: &Asked) -> Result<(), String> {
    let scopes = match asked.scopes.is_empty() {
        true => one.scopes.iter().map(|scope| scope.id.clone()).collect(),
        false => asked.scopes.clone(),
    };
    let wish = Wish {
        id: one.id.clone(),
        scopes,
        reach: reach(asked)?,
        host: asked.host.clone(),
        account: asked.account.clone(),
    };
    println!("{} will be allowed to:", one.name);
    for scope in one
        .scopes
        .iter()
        .filter(|scope| wish.scopes.contains(&scope.id))
    {
        println!("  {}: {}", scope.name, scope.about);
    }
    let made = if asked.key {
        connector.with_key(&wish, &key()?)?
    } else {
        let trip = connector.begin(&wish)?;
        if let Some(code) = trip.code() {
            println!("Type this code on the page: {code}");
        }
        if !trip.page().is_empty() {
            println!("Opening {}", trip.page());
            if let Err(why) = open(trip.page()) {
                println!("{why} Open the address yourself.");
            }
        }
        connector.finish(&wish, trip, &|| false)?
    };
    println!("{} is connected as {}.", one.name, made.account);
    Ok(())
}

/// The key from stdin. Typed in a terminal it does not show.
pub(crate) fn key() -> Result<String, String> {
    let failed = |error: std::io::Error| format!("stdin does not read: {error}");
    let stdin = std::io::stdin();
    let mut key = String::new();
    if !stdin.is_terminal() {
        stdin
            .take(16 * 1024)
            .read_to_string(&mut key)
            .map_err(failed)?;
        return Ok(key);
    }
    let stty = |words: &[&str]| {
        let mut stty = std::process::Command::new("stty");
        let out = stty.args(words).stdin(Stdio::inherit()).output().ok()?;
        let said = String::from_utf8_lossy(&out.stdout).trim().to_string();
        out.status.success().then_some(said)
    };
    println!("Paste the key and press Return. It does not show.");
    // Ctrl-C ends the line instead of the program, which would leave the
    // terminal without echo.
    let before = stty(&["-g"]);
    let hidden = stty(&["-echo", "-isig", "eol", "^C"]);
    let (Some(before), Some(_)) = (before, hidden) else {
        return Err("This terminal would show the key. Pipe it in instead.".into());
    };
    let read = typed(stdin.lock());
    stty(&[&before]);
    read
}

/// What was typed up to Return. Ctrl-C comes as a byte of its own.
fn typed(from: impl Read) -> Result<String, String> {
    let mut key = Vec::new();
    for byte in BufReader::new(from.take(16 * 1024)).bytes() {
        match byte.map_err(|error| format!("stdin does not read: {error}"))? {
            b'\n' => break,
            3 => return Err("Cancelled. Nothing was connected.".into()),
            byte => key.push(byte),
        }
    }
    String::from_utf8(key).map_err(|_| "This is not a key.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_exec::connect::http::{Http, Request, Response};
    use spiral_exec::connect::vault::Memory;
    use std::sync::Arc;

    struct Silent;

    impl Http for Silent {
        fn send(&self, _: &Request) -> Result<Response, String> {
            Err("nobody there".into())
        }
    }

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn ctrl_c_at_the_key_cancels() {
        assert_eq!(typed(&b"sesame\nmore"[..]).as_deref(), Ok("sesame"));
        assert!(typed(&b"ses\x03"[..]).is_err());
    }

    #[test]
    fn a_wrong_line_is_refused_before_anything_is_asked() -> std::io::Result<()> {
        let home = tempfile::tempdir()?;
        let vault = Arc::new(Memory::default());
        let connector = Connector::new(home.path().into(), vault, Arc::new(Silent));
        let run = |line: &str| run_with(&connector, &words(line));
        for line in [
            "",
            "nothing",
            "github --key secret",
            "github --scope",
            "github --scope slack-post",
            "grant github",
            "grant github --shared --project .",
            "check a b",
        ] {
            assert_eq!(run(line), 2, "{line}");
        }
        assert_eq!(run("list"), 0);
        assert_eq!(run("check"), 0);
        assert_eq!(run("remove github"), 0);
        for line in ["check github", "grant github --shared", "github"] {
            assert_eq!(run(line), 1, "{line}");
        }
        Ok(())
    }
}
