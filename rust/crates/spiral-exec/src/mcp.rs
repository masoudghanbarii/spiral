//! A small client for MCP servers (issue #3997): start one, or ask one at its
//! address, and call one tool.
//!
//! `mcp.toml` in the Spiral home names the servers. A repository never can:
//! its factory file says `server: docs`, and what that starts is this
//! machine's to say.
//!
//! ```toml
//! [servers.docs]
//! command = ["npx", "-y", "some-docs-server"]
//! key-env = "DOCS_KEY"            # the key itself stands in the keychain
//!
//! [servers.tracker]
//! url = "https://mcp.example.com/mcp"
//! ```
//!
//! A factory step calls one tool itself. A writing Claude Code is given the
//! servers its entry in `agents.toml` names, as `mcp = ["docs"]`.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};
use spiral_core::harness::{Agent, Program};

use crate::connect::http::Request;
use crate::connect::vault::Vault;
use crate::connect::Connector;
use crate::harness::{find, Group};

const VERSION: &str = "2025-06-18";
const LIMIT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct Server {
    pub command: Vec<String>,
    pub url: Option<String>,
    pub key_env: Option<String>,
}

pub type Servers = BTreeMap<String, Server>;

pub fn servers(home: &Path) -> Result<Servers, String> {
    #[derive(Default, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct File {
        servers: Servers,
    }
    let text = match std::fs::read_to_string(home.join("mcp.toml")) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Servers::new()),
        Err(error) => return Err(format!("mcp.toml: {error}")),
    };
    let file: File =
        toml::from_str(&text).map_err(|error| format!("mcp.toml: {}", error.message()))?;
    for (name, one) in &file.servers {
        if one.command.is_empty() == one.url.is_none() {
            return Err(format!(
                "mcp.toml: `{name}` needs a `command` or a `url`, not both."
            ));
        }
        if one
            .url
            .as_ref()
            .is_some_and(|url| !url.starts_with("https://"))
        {
            return Err(format!(
                "mcp.toml: the `url` of `{name}` must start with https://."
            ));
        }
        let texts = one.command.iter().chain(&one.url);
        if texts
            .into_iter()
            .any(|text| spiral_core::redact::redact(text) != *text)
        {
            return Err(format!(
                "mcp.toml: `{name}` has what looks like a key. Use `key-env`."
            ));
        }
    }
    Ok(file.servers)
}

/// What a writing Claude Code is started with to have some of the servers
/// (issue #4992). Its arguments hold no key: each stands in the environment,
/// and the configuration names the variable.
#[derive(Default)]
pub struct Delivery {
    pub names: Vec<String>,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl Delivery {
    /// Exactly the servers in `names`; all of them, or an error.
    pub fn new(names: &[String], all: &Servers, vault: &dyn Vault) -> Result<Delivery, String> {
        let mut out = Delivery::default();
        let mut config = serde_json::Map::new();
        for (nth, name) in names.iter().enumerate() {
            let server = all
                .get(name)
                .ok_or_else(|| format!("There is no MCP server `{name}` in mcp.toml."))?;
            // Claude Code would fill in `${...}` itself, with any variable.
            if server
                .command
                .iter()
                .chain(&server.url)
                .any(|word| word.contains("${"))
            {
                return Err(format!(
                    "mcp.toml: `{name}` may not hold `${{` for an agent."
                ));
            }
            let key = vault.get(&key_name(name))?.map(|key| key.key);
            let variable = format!("SPIRAL_MCP_KEY_{nth}");
            let held = format!("${{{variable}}}");
            let (one, used) = match &server.url {
                Some(url) => {
                    let mut one = json!({ "type": "http", "url": url });
                    if key.is_some() {
                        one["headers"] = json!({ "Authorization": format!("Bearer {held}") });
                    }
                    (one, true)
                }
                None => {
                    let (program, args) = server
                        .command
                        .split_first()
                        .ok_or_else(|| format!("The server `{name}` has no command."))?;
                    // A relative path would name a file of the repository.
                    let relative = || {
                        format!("mcp.toml: `{name}` needs an absolute path or a program on `PATH`, not `{program}`.")
                    };
                    if program.contains('/') && !Path::new(program).is_absolute() {
                        return Err(relative());
                    }
                    let found =
                        find(program).ok_or_else(|| format!("`{program}` is not installed."))?;
                    if !found.is_absolute() {
                        return Err(relative());
                    }
                    let mut one = json!({ "type": "stdio", "command": found, "args": args });
                    if let (Some(wanted), Some(_)) = (&server.key_env, &key) {
                        one["env"] = json!({ wanted: held });
                    }
                    (one, server.key_env.is_some())
                }
            };
            if let Some(key) = key.filter(|_| used) {
                out.env.push((variable, key));
            }
            config.insert(name.clone(), one);
            out.names.push(name.clone());
        }
        if !out.names.is_empty() {
            let config = json!({ "mcpServers": config }).to_string();
            out.args = ["--mcp-config", &config].map(String::from).into();
            for name in &out.names {
                out.args
                    .extend(["--allowedTools".into(), format!("mcp__{name}")]);
            }
        }
        Ok(out)
    }
}

/// The keychain's name for a server's key.
pub fn key_name(server: &str) -> String {
    format!("mcp-{server}")
}

/// One call of one tool.
pub struct Call<'a> {
    pub server: (&'a str, &'a Server),
    /// Where a server that is started works.
    pub dir: &'a Path,
    pub tool: &'a str,
    pub input: &'a Value,
    pub stop: &'a dyn Fn() -> bool,
}

/// The error says whether the call may have been made all the same.
type Answer<T> = Result<T, (bool, String)>;

impl Call<'_> {
    /// Authorize this call against the session tree that owns this
    /// server's credential (`mcp-<server>` in the vault) before any key
    /// is opened or any connection made (issue #4659).
    pub fn authorize_in_session(
        &self,
        registry: &spiral_core::mcp_sessions::SessionRegistry,
        session_id: Option<&str>,
        budget: &spiral_core::mcp_sessions::WalkBudget,
        now_ms: &mut dyn FnMut() -> u64,
    ) -> Result<(), spiral_core::mcp_sessions::ToolRefusal> {
        let credential_id = key_name(self.server.0);
        registry
            .authorize_credential(session_id, &credential_id, Some(self.tool), budget, now_ms)
            .map(|_| ())
    }

    /// Session-tree bound variant of [`Call::run`] (issue #4659):
    /// refuses before touching the vault when the caller is outside the
    /// owning session tree (or has no session id). A refusal returns
    /// `(false, ...)` — the call was never made.
    pub fn run_in_session(
        &self,
        connector: &Connector,
        registry: &spiral_core::mcp_sessions::SessionRegistry,
        session_id: Option<&str>,
        budget: &spiral_core::mcp_sessions::WalkBudget,
        now_ms: &mut dyn FnMut() -> u64,
    ) -> Answer<String> {
        self.authorize_in_session(registry, session_id, budget, now_ms)
            .map_err(|refusal| {
                (
                    false,
                    format!(
                        "mcp_tool_refused reason={} tool={} detail={}",
                        refusal.kind.as_str(),
                        self.tool,
                        refusal.detail
                    ),
                )
            })?;
        self.run(connector)
    }

    pub fn run(&self, connector: &Connector) -> Answer<String> {
        let key = connector.vault().get(&key_name(self.server.0));
        let key = key.map_err(|why| (false, why))?.map(|key| key.key);
        let mut wire: Box<dyn Wire> = match &self.server.1.url {
            Some(url) => Box::new(Far {
                connector,
                url,
                key,
                session: None,
            }),
            None => Box::new(self.start(key.as_deref()).map_err(|why| (false, why))?),
        };
        let hello = json!({
            "protocolVersion": VERSION,
            "capabilities": {},
            "clientInfo": { "name": "spiral", "version": env!("CARGO_PKG_VERSION") },
        });
        let early = |why: String| (false, why);
        wire.ask(1, "initialize", hello, self.stop).map_err(early)?;
        let ready = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        wire.tell(&ready).map_err(early)?;
        let call = json!({ "name": self.tool, "arguments": self.input });
        let answer = wire
            .ask(2, "tools/call", call, self.stop)
            .map_err(|why| (true, why))?;
        let texts = answer["content"].as_array().into_iter().flatten();
        let texts: Vec<&str> = texts.filter_map(|one| one["text"].as_str()).collect();
        let text = texts.join("\n");
        match answer["isError"].as_bool() {
            Some(true) => Err((false, format!("`{}` failed: {text}", self.tool))),
            _ => Ok(text),
        }
    }

    fn start(&self, key: Option<&str>) -> Result<Near, String> {
        let (name, server) = self.server;
        let (program, args) = server
            .command
            .split_first()
            .ok_or("The server has no command.")?;
        let program = find(program).ok_or_else(|| format!("`{program}` is not installed."))?;
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(self.dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let own = Agent {
            key_env: server.key_env.clone(),
            ..Agent::of(Program::Custom)
        };
        for (name, value) in std::env::vars_os() {
            if name
                .to_str()
                .is_some_and(|name| own.foreign(name, &value.to_string_lossy()))
            {
                command.env_remove(name);
            }
        }
        if let (Some(variable), Some(key)) = (&server.key_env, key) {
            command.env(variable, key);
        }
        let mut child = Group::start(&mut command)
            .map_err(|error| format!("The MCP server `{name}` did not start: {error}"))?;
        let (stdin, stdout) = child.pipes();
        let (tell, heard) = channel();
        if let Some(stdout) = stdout {
            std::thread::spawn(move || {
                let lines = BufReader::new(stdout).split(b'\n').map_while(Result::ok);
                for line in lines {
                    // Anything else on stdout is not for us.
                    if serde_json::from_slice(&line)
                        .is_ok_and(|line: Value| tell.send(line).is_err())
                    {
                        break;
                    }
                }
            });
        }
        // Beside the asking: a server that stops reading fills the pipe.
        let (tell_it, lines) = channel::<String>();
        std::thread::spawn(move || {
            let Some(mut words) = stdin else { return };
            while let Ok(line) = lines.recv() {
                if writeln!(words, "{line}").is_err() {
                    break;
                }
            }
        });
        Ok(Near {
            stdin: tell_it,
            heard,
            _child: child,
        })
    }
}

/// How words get to a server and back.
trait Wire {
    fn tell(&mut self, message: &Value) -> Result<(), String>;
    fn ask(
        &mut self,
        id: u64,
        method: &str,
        params: Value,
        stop: &dyn Fn() -> bool,
    ) -> Result<Value, String>;
}

fn question(id: u64, method: &str, params: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

/// The answer to question `id`, if `message` is it.
fn answered(message: &Value, id: u64) -> Option<Result<Value, String>> {
    if message["id"].as_u64() != Some(id) || message["method"].is_string() {
        return None;
    }
    Some(match message["error"]["message"].as_str() {
        Some(why) => Err(format!("The MCP server said: {why}")),
        None => Ok(message["result"].clone()),
    })
}

/// A server that runs here. It ends with the call.
struct Near {
    stdin: Sender<String>,
    heard: Receiver<Value>,
    _child: Group,
}

impl Wire for Near {
    fn tell(&mut self, message: &Value) -> Result<(), String> {
        let gone = || "The MCP server ended.".to_string();
        self.stdin.send(message.to_string()).map_err(|_| gone())
    }

    fn ask(
        &mut self,
        id: u64,
        method: &str,
        params: Value,
        stop: &dyn Fn() -> bool,
    ) -> Result<Value, String> {
        self.tell(&question(id, method, &params))?;
        let end = Instant::now() + LIMIT;
        while Instant::now() < end {
            if stop() {
                return Err("It was stopped.".into());
            }
            let message = match self.heard.recv_timeout(Duration::from_millis(200)) {
                Ok(message) => message,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Err("The MCP server ended.".into()),
            };
            if let Some(answer) = answered(&message, id) {
                return answer;
            }
            // A server may ask too. Spiral offers nothing, and says so.
            if message["method"].is_string() && !message["id"].is_null() {
                let no = json!({ "code": -32601, "message": "not offered" });
                self.tell(&json!({ "jsonrpc": "2.0", "id": message["id"], "error": no }))?;
            }
        }
        Err("The MCP server took too long.".into())
    }
}

/// A server at an address.
struct Far<'a> {
    connector: &'a Connector,
    url: &'a str,
    key: Option<String>,
    session: Option<String>,
}

impl Far<'_> {
    fn send(&mut self, message: &Value, stop: &dyn Fn() -> bool) -> Result<String, String> {
        let mut headers = vec![
            (
                "Accept".to_string(),
                "application/json, text/event-stream".to_string(),
            ),
            ("Content-Type".into(), "application/json".into()),
            ("MCP-Protocol-Version".into(), VERSION.into()),
        ];
        headers.extend(
            self.key
                .iter()
                .map(|key| ("Authorization".into(), format!("Bearer {key}"))),
        );
        headers.extend(
            self.session
                .iter()
                .map(|id| ("Mcp-Session-Id".into(), id.clone())),
        );
        let request = Request {
            method: "POST",
            url: self.url.to_string(),
            headers,
            body: Some(message.to_string()),
        };
        let answer = self.connector.http().wait(&request, LIMIT, stop)?;
        if !answer.ok() {
            return Err(format!("The MCP server answered {}.", answer.status));
        }
        if let Some(session) = answer.header("mcp-session-id") {
            self.session = Some(session.to_string());
        }
        Ok(answer.body)
    }
}

impl Wire for Far<'_> {
    fn tell(&mut self, message: &Value) -> Result<(), String> {
        self.send(message, &|| false).map(|_| ())
    }

    fn ask(
        &mut self,
        id: u64,
        method: &str,
        params: Value,
        stop: &dyn Fn() -> bool,
    ) -> Result<Value, String> {
        let body = self.send(&question(id, method, &params), stop)?;
        // One message, or a stream of them.
        let whole = serde_json::from_str::<Value>(&body).into_iter();
        let events = body.replace("\r\n", "\n");
        let events = events.split("\n\n").filter_map(|event| {
            let data = event.lines().filter_map(|line| line.strip_prefix("data:"));
            let data: Vec<&str> = data.map(str::trim_start).collect();
            serde_json::from_str(&data.join("\n")).ok()
        });
        let found = whole
            .chain(events)
            .find_map(|message| answered(&message, id));
        found.unwrap_or_else(|| Err("The MCP server gave no answer.".into()))
    }
}

#[cfg(all(test, unix))]
mod delivery_tests {
    use super::*;
    use crate::connect::vault::{Key, Memory};
    use crate::harness::{run, Job};
    use spiral_core::harness::May;

    fn servers_of(text: &str) -> Result<Servers, String> {
        let home = tempfile::tempdir().map_err(|error| error.to_string())?;
        std::fs::write(home.path().join("mcp.toml"), text).map_err(|error| error.to_string())?;
        servers(home.path())
    }

    #[test]
    fn a_key_goes_by_the_environment_and_the_words_stay_whole() -> Result<(), String> {
        let all = servers_of(concat!(
            "[servers.docs]\ncommand = ['/bin/sh', 'a \"b\" c\\d']\nkey-env = 'DOCS_KEY'\n",
            "[servers.far]\nurl = 'https://mcp.example.com/mcp'\n",
            "[servers.other]\ncommand = ['/bin/sh']\n",
        ))?;
        let vault = Memory::default();
        for name in ["docs", "far", "other"] {
            let key = format!("sesame-{name}");
            vault.set(&key_name(name), &Key { key, refresh: None })?;
        }
        let given = Delivery::new(&["docs".into(), "far".into()], &all, &vault)?;
        assert!(given.args.iter().all(|word| !word.contains("sesame")));
        assert_eq!(given.args.first().map(String::as_str), Some("--mcp-config"));
        let config = given.args.get(1).map(String::as_str).unwrap_or_default();
        let config: Value = serde_json::from_str(config).map_err(|error| error.to_string())?;
        let docs = &config["mcpServers"]["docs"];
        assert_eq!(docs["args"][0], "a \"b\" c\\d");
        assert_eq!(docs["env"]["DOCS_KEY"], "${SPIRAL_MCP_KEY_0}");
        let far = &config["mcpServers"]["far"];
        assert_eq!(
            far["headers"]["Authorization"],
            "Bearer ${SPIRAL_MCP_KEY_1}"
        );
        // Only what was asked for: not the third server, nor its key.
        assert!(config["mcpServers"]["other"].is_null());
        assert_eq!(given.env.len(), 2);
        assert_eq!(given.args.last().map(String::as_str), Some("mcp__far"));

        // The agent gets the keys, and its log and words do not.
        let agent = Agent {
            command: ["/bin/sh", "-c", "echo $SPIRAL_MCP_KEY_0"]
                .map(String::from)
                .into(),
            ..Agent::of(Program::Custom)
        };
        let mut log = Vec::new();
        let said = run(Job {
            agent: &agent,
            may: May::Write,
            dir: &std::env::temp_dir(),
            prompt: "",
            session: None,
            key: None,
            mcp: Some(&given),
            run_id: None,
            limit: Duration::from_secs(20),
            log: &mut log,
            stop: &|| false,
        })?;
        assert_eq!(said.text, "[key]\n");
        assert_eq!(said.mcp, ["docs", "far"]);
        let log = String::from_utf8_lossy(&log);
        assert!(log.contains("MCP servers given: docs, far") && !log.contains("sesame"));
        Ok(())
    }

    #[test]
    fn a_relative_command_is_refused() -> Result<(), String> {
        let all = servers_of("[servers.docs]\ncommand = ['./bin/server']\n")?;
        let said = Delivery::new(&["docs".into()], &all, &Memory::default()).err();
        assert!(said.is_some_and(|why| why.contains("absolute path")));
        Ok(())
    }

    #[test]
    fn a_server_that_cannot_be_given_refuses_the_lot() -> Result<(), String> {
        let all = servers_of("[servers.docs]\ncommand = ['/bin/sh', '${HOME}']\n")?;
        for name in ["gone", "docs"] {
            assert!(Delivery::new(&[name.into()], &all, &Memory::default()).is_err());
        }
        Ok(())
    }
}
