//! Connecting a service (issue #3997): sign in through the browser or with a
//! key the person made, keep the key in the keychain, and ask the service
//! things with it. What was granted stands in `connections.json`; the key
//! never leaves this module but in the request it is for, or in the
//! environment of the one agent a step gives it to.

pub mod http;
pub mod vault;

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http::{encoded, form, Http, Request, Response};
use serde_json::Value;
use spiral_core::connectors::{manifest, Auth, Connection, Flow, Header, Manifest, Reach};
use spiral_core::intake::sign;
use spiral_store::connections;
use spiral_store::credentials::sha256;
use vault::{Key, Vault};

/// Where the browser comes back to. The address is part of what is
/// registered with a service, so it never changes.
pub const PORT: u16 = 47_147;
const BACK: &str = "/connected";
/// A key this near its end is changed for the next one first.
const NEAR: u64 = 300;

/// What a person chose on the Connect sheet.
#[derive(Debug, Clone, Default)]
pub struct Wish {
    pub id: String,
    pub scopes: Vec<String>,
    pub reach: Reach,
    /// A host of the company's own.
    pub host: Option<String>,
    /// For a service that wants the account's name with a key.
    pub account: String,
}

/// A sign-in under way, and what the person must do for it.
pub enum Trip {
    /// Open the page and type the code there.
    Device {
        page: String,
        code: String,
        device: String,
        every: u64,
        until: Instant,
    },
    /// Nothing to open: it is on this computer.
    Here,
    /// Open the page; it comes back by itself.
    Browser {
        page: String,
        state: String,
        verifier: String,
        listener: TcpListener,
        until: Instant,
    },
}

impl Trip {
    pub fn page(&self) -> &str {
        match self {
            Trip::Device { page, .. } | Trip::Browser { page, .. } => page,
            Trip::Here => "",
        }
    }

    pub fn code(&self) -> Option<&str> {
        match self {
            Trip::Device { code, .. } => Some(code),
            Trip::Browser { .. } | Trip::Here => None,
        }
    }
}

/// The connector whose account is the folder a person chose.
pub const FOLDERS: &str = "folders";
/// Where a signed message shows its signature.
pub(crate) const SIGNATURE: &str = "X-Spiral-Signature";

/// Everything a connection needs, behind doors a test can put its own in.
#[derive(Clone)]
pub struct Connector {
    home: PathBuf,
    vault: Arc<dyn Vault>,
    http: Arc<dyn Http>,
}

pub fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs())
}

fn known(id: &str) -> Result<(&'static Manifest, &'static Auth), String> {
    let one = manifest(id).ok_or_else(|| format!("There is no connector `{id}`."))?;
    let auth = one
        .auth()
        .ok_or_else(|| format!("{} cannot be connected yet.", one.name))?;
    Ok((one, auth))
}

/// A host as a person writes it, and nothing that would change an address.
fn host_of(auth: &Auth, host: Option<&str>) -> Result<Option<String>, String> {
    let host = host.map(str::trim).filter(|host| !host.is_empty());
    let host = host.map(|host| {
        let host = host.to_ascii_lowercase();
        let host = host.trim_start_matches("https://");
        host.trim_end_matches('/').to_string()
    });
    match (&auth.host, &host) {
        (None, Some(_)) => Err("This service has one host only.".into()),
        (Some(own), None) if own.is_empty() => {
            Err("Say your company's host, such as acme.atlassian.net.".into())
        }
        (_, Some(host)) => {
            let fits = |c: char| c.is_ascii_alphanumeric() || ".-:".contains(c);
            match host.chars().all(fits) && !host.starts_with(['.', '-', ':']) {
                true => Ok(Some(host.clone())),
                false => Err(format!("`{host}` is not a host.")),
            }
        }
        (_, None) => Ok(None),
    }
}

/// `bytes` letters nobody can guess.
pub(crate) fn random(bytes: usize) -> Result<String, String> {
    let mut found = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut found))
        .map_err(|error| format!("This machine gives no random numbers: {error}"))?;
    Ok(base64(&found))
}

/// Base64 for addresses, without the filler at the end.
fn base64(bytes: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    letters(bytes, LETTERS)
}

fn letters(bytes: &[u8], alphabet: &[u8; 64]) -> String {
    let mut out = String::new();
    for part in bytes.chunks(3) {
        let at = |index: usize| u32::from(part.get(index).copied().unwrap_or(0));
        let all = at(0) << 16 | at(1) << 8 | at(2);
        for letter in 0..=part.len() {
            let place = (all >> (18 - 6 * letter)) & 63;
            out.push(alphabet[place as usize] as char);
        }
    }
    out
}

/// Base64 as a "Basic" header has it.
pub(crate) fn basic(text: &str) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = letters(text.as_bytes(), LETTERS);
    while !out.len().is_multiple_of(4) {
        out.push('=');
    }
    out
}

impl Connector {
    pub fn new(home: PathBuf, vault: Arc<dyn Vault>, http: Arc<dyn Http>) -> Connector {
        Connector { home, vault, http }
    }

    /// The person's own keychain and the network.
    pub fn system(home: PathBuf) -> Connector {
        Connector::new(home, Arc::new(vault::Keychain), Arc::new(http::Curl))
    }

    pub(crate) fn http(&self) -> &dyn Http {
        &*self.http
    }

    pub fn vault(&self) -> &dyn Vault {
        &*self.vault
    }

    pub fn home(&self) -> &std::path::Path {
        &self.home
    }

    /// Spiral's registration with a service, from `apps.toml` in the store
    /// home. The id is no secret; Spiral uses no app secret.
    pub fn app(&self, id: &str, host: Option<&str>) -> Option<String> {
        let one = manifest(id)?;
        let root = one.via.as_deref().unwrap_or(id);
        let name = match host {
            Some(host) => format!("{root}@{host}"),
            None => root.to_string(),
        };
        let text = std::fs::read_to_string(self.home.join("apps.toml")).ok()?;
        let apps: toml::Table = toml::from_str(&text).ok()?;
        let id = apps.get(&name)?.as_str()?.trim();
        (!id.is_empty()).then(|| id.to_string())
    }

    /// Whether a sign-in in the browser can begin.
    pub fn signs_in(&self, id: &str, host: Option<&str>) -> bool {
        let flow = known(id).map(|(_, auth)| auth.flow);
        match flow {
            Ok(Flow::Local) => true,
            Ok(Flow::Device | Flow::Pkce) => self.app(id, host).is_some(),
            Ok(Flow::None) | Err(_) => false,
        }
    }

    /// Begin a sign-in in the browser.
    pub fn begin(&self, wish: &Wish) -> Result<Trip, String> {
        let (one, auth) = known(&wish.id)?;
        let host = host_of(auth, wish.host.as_deref())?;
        if auth.flow == Flow::None {
            return Err(format!("{} takes a key you make yourself.", one.name));
        }
        if auth.flow == Flow::Local {
            return Ok(Trip::Here);
        }
        let app = self
            .app(&wish.id, host.as_deref())
            .ok_or_else(|| format!("Spiral is not registered with {} yet.", one.name))?;
        let mut asks: Vec<&str> = one
            .scopes
            .iter()
            .filter(|scope| wish.scopes.contains(&scope.id))
            .flat_map(|scope| scope.asks.iter().map(String::as_str))
            .collect();
        asks.sort_unstable();
        asks.dedup();
        let asks = asks.join(" ");
        let start = auth.at(&auth.start, host.as_deref());
        if auth.flow == Flow::Device {
            let answer = self.post(&start, &[("client_id", &app), ("scope", &asks)])?;
            let text = |key: &str| answer[key].as_str().map(str::to_string);
            let (Some(device), Some(code), Some(page)) = (
                text("device_code"),
                text("user_code"),
                text("verification_uri"),
            ) else {
                return Err(said(&answer, &one.name));
            };
            if !page.starts_with("https://") {
                return Err(format!("{} sent an unsafe address.", one.name));
            }
            let lives = answer["expires_in"].as_u64().unwrap_or(900).min(1800);
            return Ok(Trip::Device {
                page,
                code,
                device,
                every: answer["interval"].as_u64().unwrap_or(5).clamp(1, 60),
                until: Instant::now() + Duration::from_secs(lives),
            });
        }
        let listener = listen()?;
        listener
            .set_nonblocking(true)
            .map_err(|error| error.to_string())?;
        let (state, verifier) = (random(32)?, random(48)?);
        let back = back();
        let query = form(&[
            ("client_id", &app),
            ("response_type", "code"),
            ("redirect_uri", &back),
            ("state", &state),
            (auth.scopes.as_deref().unwrap_or("scope"), &asks),
            ("code_challenge", &base64(&sha256(verifier.as_bytes()))),
            ("code_challenge_method", "S256"),
        ]);
        Ok(Trip::Browser {
            page: format!("{start}?{query}"),
            state,
            verifier,
            listener,
            until: Instant::now() + Duration::from_secs(600),
        })
    }

    /// Wait for the person to finish in the browser. `stop` ends the wait.
    pub fn finish(
        &self,
        wish: &Wish,
        trip: Trip,
        stop: &dyn Fn() -> bool,
    ) -> Result<Connection, String> {
        let (_, auth) = known(&wish.id)?;
        let host = host_of(auth, wish.host.as_deref())?;
        let app = self.app(&wish.id, host.as_deref()).unwrap_or_default();
        let token = auth.at(&auth.token, host.as_deref());
        let answer = match trip {
            Trip::Here => return self.allow(wish),
            Trip::Device {
                device,
                mut every,
                until,
                ..
            } => loop {
                pause(Duration::from_secs(every), until, stop)?;
                let answer = self.post(
                    &token,
                    &[
                        ("client_id", &app),
                        ("device_code", &device),
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ],
                )?;
                match answer["error"].as_str() {
                    Some("authorization_pending") => {}
                    Some("slow_down") => every += 5,
                    _ => break answer,
                }
            },
            Trip::Browser {
                state,
                verifier,
                listener,
                until,
                ..
            } => {
                let code = come_back(&listener, &state, until, stop)?;
                // The next sign-in need not wait for this key.
                drop(listener);
                self.post(
                    &token,
                    &[
                        ("client_id", &app),
                        ("code", &code),
                        ("code_verifier", &verifier),
                        ("grant_type", "authorization_code"),
                        ("redirect_uri", &back()),
                    ],
                )?
            }
        };
        let (key, until) = self.key_in(auth, &answer, &wish.id)?;
        self.keep(wish, host, key, until, false, stop)
    }

    /// Allow something on this computer.
    fn allow(&self, wish: &Wish) -> Result<Connection, String> {
        let (one, _) = known(&wish.id)?;
        let mut account = "this computer".to_string();
        if wish.id == FOLDERS {
            let folder = Path::new(wish.account.trim());
            let whole = folder.canonicalize().ok().filter(|_| folder.is_absolute());
            let whole = whole.filter(|folder| folder.is_dir() && folder.parent().is_some());
            let Some(whole) = whole else {
                return Err("Say which folder, with its whole path.".into());
            };
            account = whole.display().to_string();
        }
        let connection = Connection {
            reach: wish.reach.clone(),
            scopes: asked(one, wish)?,
            account,
            checked: now(),
            ..Connection::default()
        };
        let _turn = self.turn(&wish.id)?;
        self.note(&wish.id, connection)
    }

    /// Write a connection down.
    fn note(&self, id: &str, connection: Connection) -> Result<Connection, String> {
        connections::change(&self.home, |all| {
            all.insert(id.to_string(), connection.clone())
        })
        .map_err(|error| format!("The connection was not saved: {error}"))?;
        Ok(connection)
    }

    /// Connect with a key the person made.
    pub fn with_key(&self, wish: &Wish, key: &str) -> Result<Connection, String> {
        self.with_key_unless(wish, key, &|| false)
    }

    /// [`Self::with_key`], keeping nothing once `stopped` says so.
    pub fn with_key_unless(
        &self,
        wish: &Wish,
        key: &str,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Connection, String> {
        let (one, auth) = known(&wish.id)?;
        if auth.flow == Flow::Local {
            return Err(format!("{} needs no key.", one.name));
        }
        let host = host_of(auth, wish.host.as_deref())?;
        let key = key.trim();
        if key.is_empty() || key.contains(char::is_whitespace) {
            return Err("This is not a key.".into());
        }
        if auth.header == Header::Basic && wish.account.trim().is_empty() {
            return Err("This service wants your account's email with the key.".into());
        }
        let key = Key {
            key: key.into(),
            refresh: None,
        };
        self.keep(wish, host, key, None, true, stopped)
    }

    fn key_in(&self, auth: &Auth, answer: &Value, id: &str) -> Result<(Key, Option<u64>), String> {
        let at = answer.pointer(&auth.within).unwrap_or(answer);
        let Some(key) = at["access_token"].as_str().filter(|key| !key.is_empty()) else {
            return Err(said(answer, id));
        };
        let refresh = at["refresh_token"].as_str().map(str::to_string);
        let until = at["expires_in"].as_u64().map(|lives| now() + lives);
        Ok((
            Key {
                key: key.into(),
                refresh,
            },
            until,
        ))
    }

    /// See that a key works, then keep it: in the keychain first, so a
    /// connection never stands there without its key.
    fn keep(
        &self,
        wish: &Wish,
        host: Option<String>,
        key: Key,
        until: Option<u64>,
        by_hand: bool,
        stop: &dyn Fn() -> bool,
    ) -> Result<Connection, String> {
        let (one, auth) = known(&wish.id)?;
        let mut connection = Connection {
            reach: wish.reach.clone(),
            scopes: asked(one, wish)?,
            account: wish.account.trim().to_string(),
            host,
            by_hand,
            until,
            checked: now(),
            ..Connection::default()
        };
        let account = match auth.check.is_empty() {
            true => connection.host.clone().unwrap_or_default(),
            false => {
                let answer = self.send(auth, &connection, &key, check(auth))?;
                account_in(auth, &answer)
                    .ok_or_else(|| format!("{} does not accept this key.", one.name))?
            }
        };
        connection.account = account;
        let _turn = self.turn(&wish.id)?;
        // Cancelled while the service answered: nothing is kept.
        if stop() {
            return Err(STOPPED.into());
        }
        self.vault.set(&wish.id, &key)?;
        self.note(&wish.id, connection)
    }

    /// One change of a connection's key at a time, also between programs: a
    /// service takes a refresh key once, and the second would lose it.
    fn turn(&self, id: &str) -> Result<std::fs::File, String> {
        known(id)?;
        let words = |error: std::io::Error| format!("The connection cannot be locked: {error}");
        std::fs::create_dir_all(&self.home).map_err(words)?;
        let path = self.home.join(format!("connection-{id}.lock"));
        let file = std::fs::File::create(path).map_err(words)?;
        file.lock().map_err(words)?;
        Ok(file)
    }

    /// Take the key away, then forget the connection.
    pub fn disconnect(&self, id: &str) -> Result<(), String> {
        let _turn = self.turn(id)?;
        if known(id)?.1.flow != Flow::Local {
            self.vault.remove(id)?;
        }
        connections::change(&self.home, |all| all.remove(id))
            .map(|_| ())
            .map_err(|error| format!("The connection was not removed: {error}"))
    }

    /// Say who may use a connection.
    pub fn grant(&self, id: &str, reach: Reach) -> Result<(), String> {
        let found = connections::change(&self.home, |all| {
            all.get_mut(id).map(|one| one.reach = reach).is_some()
        });
        match found {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!("`{id}` is not connected.")),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Ask whether a connection still works, and write down the answer.
    pub fn check(&self, id: &str) -> Result<bool, String> {
        let (one, auth) = known(id)?;
        if auth.check.is_empty() {
            self.connection(id)?;
            return Ok(true);
        }
        let answer = self.ask(id, check(auth))?;
        // Trouble at the service says nothing about the key.
        if !answer.ok() {
            return Err(format!("{} answered {}.", one.name, answer.status));
        }
        let works = account_in(auth, &answer).is_some();
        self.mark(id, works)?;
        Ok(works)
    }

    fn mark(&self, id: &str, works: bool) -> Result<(), String> {
        let at = now();
        connections::change(&self.home, |all| {
            if let Some(one) = all.get_mut(id) {
                one.expired = !works;
                if works {
                    one.checked = at;
                }
            }
        })
        .map_err(|error| error.to_string())
    }

    fn connection(&self, id: &str) -> Result<Connection, String> {
        let all = connections::read(&self.home).map_err(|error| error.to_string())?;
        all.get(id)
            .cloned()
            .ok_or_else(|| format!("`{id}` is not connected."))
    }

    /// The key as it works now, for a request or one agent's environment.
    pub fn key(&self, id: &str) -> Result<Key, String> {
        let soon = |one: &Connection| one.until.is_some_and(|until| until < now() + NEAR);
        let _turn = match soon(&self.connection(id)?) {
            true => Some(self.turn(id)?),
            false => None,
        };
        // Read once more: another program may have changed it meanwhile.
        let connection = self.connection(id)?;
        let gone = || format!("`{id}` has no key any more. Reconnect it.");
        let Some(key) = self.vault.get(id)? else {
            self.mark(id, false)?;
            return Err(gone());
        };
        let (true, Some(refresh)) = (soon(&connection), &key.refresh) else {
            return Ok(key);
        };
        let (_, auth) = known(id)?;
        let host = connection.host.as_deref();
        let app = self.app(id, host).unwrap_or_default();
        let answer = self.form_post(
            &auth.at(&auth.token, host),
            &[
                ("client_id", &app),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh),
                ("redirect_uri", &back()),
            ],
        );
        let found = renewed(answer).and_then(|answer| {
            let found = self.key_in(auth, &answer, id);
            found.map_err(|_| Failed::Malformed)
        });
        self.log_refresh(id, found.as_ref().err().copied());
        let (mut next, until) = match found {
            Ok(found) => found,
            Err(Failed::Rejected) => {
                self.mark(id, false)?;
                return Err(gone());
            }
            // Trouble at the service: the key still works for a while.
            Err(_) if connection.until.is_some_and(|until| until > now()) => return Ok(key),
            Err(why) => {
                let why = why.word();
                return Err(format!("The key of `{id}` was not renewed: {why}."));
            }
        };
        next.refresh = next.refresh.or(key.refresh);
        self.vault.set(id, &next)?;
        connections::change(&self.home, |all| {
            if let Some(one) = all.get_mut(id) {
                one.until = until;
            }
        })
        .map_err(|error| error.to_string())?;
        Ok(next)
    }

    /// Write down how a key renewal ended. A log that does not take it does
    /// not stop the renewal: its key is spent already.
    fn log_refresh(&self, id: &str, failed: Option<Failed>) {
        let one = connections::Refresh {
            at: now(),
            id: id.into(),
            failed: failed.map(|why| why.word().into()),
        };
        if let Err(error) = connections::log_refresh(&self.home, &one) {
            eprintln!("spiral: the key renewal of `{id}` was not logged: {error}");
        }
    }

    /// Ask a connected service something. The address is the part behind its
    /// API's.
    pub fn ask(&self, id: &str, request: Request) -> Result<Response, String> {
        let (one, auth) = known(id)?;
        let key = self.key(id)?;
        let connection = self.connection(id)?;
        let mut answer = self.send(auth, &connection, &key, request.clone())?;
        if answer.status == 401 {
            // Another program may have renewed the key in the meantime.
            let newer = self.vault.get(id)?.filter(|newer| newer.key != key.key);
            if let Some(newer) = newer {
                answer = self.send(auth, &self.connection(id)?, &newer, request)?;
            }
        }
        if answer.status == 401 {
            self.mark(id, false)?;
            return Err(format!(
                "{} no longer accepts the key. Reconnect it.",
                one.name
            ));
        }
        Ok(answer)
    }

    fn send(
        &self,
        auth: &Auth,
        connection: &Connection,
        key: &Key,
        mut request: Request,
    ) -> Result<Response, String> {
        if !request.url.starts_with('/') {
            return Err("A connector asks its own service only.".into());
        }
        let api = auth.at(&auth.api, connection.host.as_deref());
        request.url = format!("{api}{}", request.url);
        let shown = match (auth.header, connection.by_hand) {
            (Header::Signed, _) => {
                let body = request.body.as_deref().unwrap_or("");
                let signed = sign(&key.key, body.as_bytes());
                request.headers.push((SIGNATURE.into(), signed));
                String::new()
            }
            (Header::Basic, _) => {
                format!(
                    "Basic {}",
                    basic(&format!("{}:{}", connection.account, key.key))
                )
            }
            (Header::Plain, true) => key.key.clone(),
            _ => format!("Bearer {}", key.key),
        };
        if !shown.is_empty() {
            request.headers.push(("Authorization".into(), shown));
        }
        if !request.headers.iter().any(|(name, _)| name == "Accept") {
            request
                .headers
                .push(("Accept".into(), "application/json".into()));
        }
        if request.body.is_some() {
            let json = "application/json; charset=utf-8";
            request.headers.push(("Content-Type".into(), json.into()));
        }
        self.http.send(&request)
    }

    fn form_post(&self, url: &str, fields: &[(&str, &str)]) -> Result<Response, String> {
        let form_type = "application/x-www-form-urlencoded";
        self.http.send(&Request {
            method: "POST",
            url: url.into(),
            headers: vec![
                ("Accept".into(), "application/json".into()),
                ("Content-Type".into(), form_type.into()),
            ],
            body: Some(form(fields)),
        })
    }

    fn post(&self, url: &str, fields: &[(&str, &str)]) -> Result<Value, String> {
        let answer = self.form_post(url, fields)?;
        match answer.status >= 500 || answer.status == 429 {
            true => Err("The service has a problem. Try again later.".into()),
            false => Ok(answer.json()),
        }
    }
}

fn back() -> String {
    format!("http://localhost:{PORT}{BACK}")
}

/// The scopes a person asked for, as far as the connector has them.
fn asked(one: &Manifest, wish: &Wish) -> Result<Vec<String>, String> {
    let all = one.scopes.iter().map(|scope| scope.id.clone());
    let asked: Vec<String> = all.filter(|scope| wish.scopes.contains(scope)).collect();
    match asked.is_empty() {
        true => Err("Choose at least one thing Spiral may do.".into()),
        false => Ok(asked),
    }
}

/// The request that shows whether a key works.
fn check(auth: &Auth) -> Request {
    let body = auth.query.as_ref();
    Request {
        method: if body.is_some() { "POST" } else { "GET" },
        url: auth.check.clone(),
        headers: Vec::new(),
        body: body.map(|query| serde_json::json!({ "query": query }).to_string()),
    }
}

fn account_in(auth: &Auth, answer: &Response) -> Option<String> {
    let account = answer.json();
    let account = account.pointer(&auth.account)?.as_str()?;
    (answer.ok() && !account.is_empty()).then(|| account.to_string())
}

/// Whether a service said no to a refresh key itself.
fn refused(answer: &Value) -> bool {
    let busy = [
        "ratelimited",
        "temporarily_unavailable",
        "server_error",
        "slow_down",
    ];
    answer["error"]
        .as_str()
        .is_some_and(|why| !busy.contains(&why))
}

/// Why a key renewal failed. A closed set: nothing a service or `curl` wrote
/// is kept with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failed {
    Network,
    Timeout,
    Rejected,
    Unavailable,
    Malformed,
    Unknown,
}

impl Failed {
    fn word(self) -> &'static str {
        match self {
            Failed::Network => "network unreachable",
            Failed::Timeout => "timeout",
            Failed::Rejected => "rejected credential",
            Failed::Unavailable => "service unavailable",
            Failed::Malformed => "malformed response",
            Failed::Unknown => "unknown",
        }
    }
}

/// The body of an answer that may hold the next key, or why it holds none.
fn renewed(answer: Result<Response, String>) -> Result<Value, Failed> {
    let answer = answer.map_err(|why| match why.as_str() {
        http::UNREACHABLE | http::UNSAFE => Failed::Network,
        http::SLOW => Failed::Timeout,
        http::UNREADABLE => Failed::Malformed,
        _ => Failed::Unknown,
    })?;
    if answer.status >= 500 || answer.status == 429 {
        return Err(Failed::Unavailable);
    }
    let body = answer.json();
    match body["error"].is_string() {
        true if refused(&body) => Err(Failed::Rejected),
        true => Err(Failed::Unavailable),
        false => Ok(body),
    }
}

/// Why a sign-in did not work, in a person's words. The service's own words
/// may hold anything, so only its known codes are read.
fn said(answer: &Value, name: &str) -> String {
    match answer["error"].as_str() {
        Some("access_denied") => "The sign-in was refused.".into(),
        Some("expired_token" | "invalid_grant") => "The sign-in took too long. Try again.".into(),
        Some("device_flow_disabled") => format!("{name} does not allow this sign-in yet."),
        _ => format!("{name} gave no key."),
    }
}

const STOPPED: &str = "The sign-in was cancelled.";

fn pause(time: Duration, until: Instant, stop: &dyn Fn() -> bool) -> Result<(), String> {
    let end = Instant::now() + time;
    while Instant::now() < end {
        if stop() {
            return Err(STOPPED.into());
        }
        if Instant::now() >= until {
            return Err("The sign-in took too long. Try again.".into());
        }
        std::thread::sleep(Duration::from_millis(50).min(time));
    }
    Ok(())
}

/// The port the browser comes back to. A sign-in just cancelled takes a
/// moment to leave it.
fn listen() -> Result<TcpListener, String> {
    let end = Instant::now() + Duration::from_secs(1);
    loop {
        match TcpListener::bind(("127.0.0.1", PORT)) {
            Ok(listener) => return Ok(listener),
            Err(_) if Instant::now() < end => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => return Err("Another sign-in is open. Finish or cancel it first.".into()),
        }
    }
}

/// Wait until the browser comes back with this trip's own `state`. Any other
/// visitor is sent away and the wait goes on.
fn come_back(
    listener: &TcpListener,
    state: &str,
    until: Instant,
    stop: &dyn Fn() -> bool,
) -> Result<String, String> {
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                if let Some(answer) = visitor(stream, state, stop) {
                    return answer;
                }
            }
            Err(_) => pause(Duration::from_millis(100), until, stop)?,
        }
        if Instant::now() >= until {
            return Err("The sign-in took too long. Try again.".into());
        }
    }
}

fn visitor(
    mut stream: TcpStream,
    state: &str,
    stop: &dyn Fn() -> bool,
) -> Option<Result<String, String>> {
    stream.set_nonblocking(false).ok()?;
    let wait = Some(Duration::from_millis(100));
    stream.set_read_timeout(wait).ok()?;
    stream.set_write_timeout(wait).ok()?;
    // Two seconds for the whole line: one that comes byte by byte must not
    // hold up the browser or the person who cancels.
    let end = Instant::now() + Duration::from_secs(2);
    let mut line = Vec::new();
    let mut part = [0; 1024];
    while !line.contains(&b'\n') && line.len() < 8192 {
        if stop() || Instant::now() >= end {
            return None;
        }
        match stream.read(&mut part) {
            Ok(0) => break,
            Ok(count) => line.extend_from_slice(&part[..count]),
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => return None,
        }
    }
    let line = String::from_utf8_lossy(&line);
    let line = line.lines().next().unwrap_or("");
    let answer = returned(line, state);
    let (status, words) = match &answer {
        Some(Ok(_)) => (
            "200 OK",
            "Connected. You can close this page and go back to Spiral.",
        ),
        Some(Err(_)) => (
            "200 OK",
            "Not connected. You can close this page and go back to Spiral.",
        ),
        None => ("400 Bad Request", "This is not Spiral's sign-in."),
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nReferrer-Policy: no-referrer\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{words}",
        words.len()
    );
    answer
}

/// What the browser brought: the code, or the refusal. `None` when it is not
/// this trip's answer.
fn returned(line: &str, state: &str) -> Option<Result<String, String>> {
    let address = line.strip_prefix("GET ")?.split(' ').next()?;
    let (path, query) = address.split_once('?')?;
    if path != BACK {
        return None;
    }
    let value = |key: &str| {
        let mut found = query.split('&').filter_map(|pair| {
            let (name, value) = pair.split_once('=')?;
            (name == key).then(|| decoded(value))
        });
        // Twice the same name is nobody's honest answer.
        found.next().filter(|_| found.next().is_none())
    };
    let theirs = value("state")?;
    let same = theirs.len() == state.len()
        && theirs
            .bytes()
            .zip(state.bytes())
            .fold(0, |all, (a, b)| all | (a ^ b))
            == 0;
    if !same {
        return None;
    }
    match value("code").filter(|code| !code.is_empty()) {
        Some(code) => Some(Ok(code)),
        None => Some(Err("The sign-in was refused.".into())),
    }
}

fn decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let hex = text.get(at + 1..at + 3).filter(|_| bytes[at] == b'%');
        match hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
            Some(byte) => {
                out.push(byte);
                at += 3;
            }
            None => {
                out.push(if bytes[at] == b'+' { b' ' } else { bytes[at] });
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Open a page in the person's browser. Only a safe address goes there.
pub fn open(page: &str) -> Result<(), String> {
    if !page.starts_with("https://") {
        return Err("This address is not safe to open.".into());
    }
    let program = match cfg!(target_os = "macos") {
        true => "open",
        false => "xdg-open",
    };
    std::process::Command::new(program)
        .arg(page)
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("The browser did not open: {error}"))
}

/// The name grants know a project by: the folder of its repository, the same
/// from each of its worktrees. A folder outside git is its own project.
pub fn project_of(dir: &std::path::Path) -> Result<String, String> {
    let dir = dir
        .canonicalize()
        .map_err(|error| format!("{}: {error}", dir.display()))?;
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(&dir)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output();
    let common = out.ok().filter(|out| out.status.success());
    let common = common.map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string());
    let root = common
        .map(PathBuf::from)
        .and_then(|common| match common.file_name() {
            Some(name) if name == ".git" => common.parent().map(PathBuf::from),
            _ => Some(common),
        });
    Ok(root.unwrap_or(dir).display().to_string())
}

/// An address part for a name that came from outside.
pub fn part(text: &str) -> String {
    encoded(text)
}

#[cfg(test)]
mod stand_in_tests;
#[cfg(test)]
mod tests;
