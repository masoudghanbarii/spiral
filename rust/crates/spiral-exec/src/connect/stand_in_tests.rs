//! Every service that takes a key, against a stand-in on 127.0.0.1 (matrix
//! SI213 to SI215 and SI222 to SI265): the real `curl`, made-up keys and a
//! vault in memory. Nothing leaves this computer.

use super::http::{Curl, Http, Request, Response};
use super::vault::{Memory, Vault};
use super::*;
use spiral_core::connectors::manifests;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

const EMAIL: &str = "ada@example.com";

/// The stand-in: it keeps what reached it, and refuses every key once told.
#[derive(Default)]
struct Heard {
    requests: Mutex<Vec<String>>,
    refuse: AtomicBool,
}

impl Heard {
    fn last(&self) -> String {
        let all = self.requests.lock().unwrap_or_else(PoisonError::into_inner);
        all.last().cloned().unwrap_or_default()
    }

    fn count(&self) -> usize {
        let all = self.requests.lock().unwrap_or_else(PoisonError::into_inner);
        all.len()
    }
}

/// What each service says to the request that tries a key.
fn answer(line: &str) -> &'static str {
    match () {
        _ if line.contains("/auth.test ") => r#"{"ok":true,"user":"ada"}"#,
        _ if line.contains("/graphql ") => r#"{"data":{"viewer":{"email":"ada@example.com"}}}"#,
        _ if line.contains("/myself ") => r#"{"emailAddress":"ada@example.com"}"#,
        _ => r#"{"login":"ada","username":"ada"}"#,
    }
}

fn serve() -> std::io::Result<(u16, Arc<Heard>)> {
    let server = TcpListener::bind(("127.0.0.1", 0))?;
    let port = server.local_addr()?.port();
    let heard = Arc::new(Heard::default());
    let kept = heard.clone();
    std::thread::spawn(move || {
        for mut stream in server.incoming().flatten() {
            let mut got = Vec::new();
            let mut part = [0; 4096];
            loop {
                let text = String::from_utf8_lossy(&got);
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|line| line.strip_prefix("Content-Length: "))
                        .and_then(|length| length.parse::<usize>().ok());
                    if body.len() >= length.unwrap_or(0) {
                        break;
                    }
                }
                match stream.read(&mut part) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => got.extend_from_slice(&part[..count]),
                }
            }
            let got = String::from_utf8_lossy(&got).into_owned();
            let (status, body) = match kept.refuse.load(Ordering::Relaxed) {
                true => ("401 Unauthorized", "{}"),
                false => ("200 OK", answer(got.lines().next().unwrap_or(""))),
            };
            kept.requests
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(got);
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    Ok((port, heard))
}

/// `curl`, with every address turned to the stand-in. The host the request
/// was for becomes the first part of its path.
struct Near(u16);

impl Http for Near {
    fn send(&self, request: &Request) -> Result<Response, String> {
        let rest = request.url.strip_prefix("https://");
        let rest = rest.ok_or("an address that is not https")?;
        let mut near = request.clone();
        near.url = format!("http://127.0.0.1:{}/{rest}", self.0);
        Curl.send(&near)
    }
}

#[test]
fn every_key_service_connects_narrows_reconnects_and_lets_go() -> Result<(), String> {
    let (port, heard) = serve().map_err(|error| error.to_string())?;
    let mut tried = Vec::new();
    for one in manifests() {
        let Some(auth) = one.auth().filter(|auth| auth.flow != Flow::Local) else {
            continue;
        };
        let id = one.id.as_str();
        tried.push(id);
        let home = tempfile::tempdir().map_err(|error| error.to_string())?;
        let vault = Arc::new(Memory::default());
        let connector = Connector::new(home.path().into(), vault.clone(), Arc::new(Near(port)));
        let file = || std::fs::read_to_string(connections::path(home.path())).unwrap_or_default();
        let stored = |name: &str| vault.get(name).map(|key| key.map(|key| key.key));

        // Only the scope that was asked for is granted.
        let first = one.scopes[0].id.clone();
        let mut wish = Wish {
            id: id.into(),
            scopes: vec![first.clone(), "not-a-scope".into()],
            host: (auth.host.as_deref() == Some("")).then(|| "api.example.com".into()),
            account: match auth.header {
                Header::Basic => EMAIL.into(),
                _ => String::new(),
            },
            ..Wish::default()
        };
        let before = heard.count();
        let made = connector.with_key(&wish, "made-up-key")?;
        assert_eq!(made.scopes, std::slice::from_ref(&first), "{id}");
        assert_eq!(stored(id)?, Some("made-up-key".into()), "{id}");
        let text = file();
        assert!(text.contains(id) && !text.contains("made-up-key"), "{text}");

        // A service with a check is asked once, with the key in its header.
        match auth.check.is_empty() {
            true => {
                assert_eq!(heard.count(), before, "{id} has nothing to ask");
                assert_eq!(made.account, "api.example.com", "{id}");
            }
            false => {
                assert_eq!(heard.count(), before + 1, "{id}");
                let got = heard.last();
                let shown = match auth.header {
                    Header::Basic => format!("Basic {}", basic(&format!("{EMAIL}:made-up-key"))),
                    Header::Plain => "made-up-key".into(),
                    _ => "Bearer made-up-key".into(),
                };
                assert!(
                    got.contains(&format!("\r\nAuthorization: {shown}\r\n")),
                    "{got}"
                );
                assert!(made.account.starts_with("ada"), "{id}: {}", made.account);
            }
        }

        // A request goes to the connected host; a signed one proves itself
        // and never shows the key.
        let body = r#"{"text":"hi"}"#;
        connector.ask(
            id,
            Request {
                method: "POST",
                url: "/spiral".into(),
                headers: Vec::new(),
                body: Some(body.into()),
            },
        )?;
        let got = heard.last();
        assert!(got.starts_with("POST /") && got.ends_with(body), "{got}");
        if auth.header == Header::Signed {
            let signed = format!("{SIGNATURE}: {}", sign("made-up-key", body.as_bytes()));
            assert!(got.contains(&signed), "{got}");
            assert!(!got.contains("made-up-key"), "{got}");
        }

        // Narrowed to one project, then connected again for it.
        let reach = Reach::Projects(vec!["/made/up".into()]);
        connector.grant(id, reach.clone())?;
        wish.reach = reach.clone();
        let again = connector.with_key(&wish, "next-made-up-key")?;
        assert_eq!(again.reach, reach, "{id}");
        assert_eq!(stored(id)?, Some("next-made-up-key".into()), "{id}");
        assert!(!file().contains("made-up-key"), "{}", file());

        // A key the service refuses marks the connection.
        heard.refuse.store(true, Ordering::Relaxed);
        let refused = connector.ask(
            id,
            Request {
                method: "GET",
                url: "/spiral".into(),
                ..Request::default()
            },
        );
        assert!(refused.is_err_and(|why| why.contains("Reconnect")), "{id}");
        assert!(file().contains("\"expired\": true") || file().contains("\"expired\":true"));
        // And a new key that is refused takes nothing's place.
        if !auth.check.is_empty() {
            assert!(
                connector.with_key(&wish, "bad-made-up-key").is_err(),
                "{id}"
            );
            assert_eq!(stored(id)?, Some("next-made-up-key".into()), "{id}");
        }
        heard.refuse.store(false, Ordering::Relaxed);

        connector.disconnect(id)?;
        assert_eq!(stored(id)?, None, "{id}");
        assert!(!file().contains(id), "{}", file());
    }
    tried.sort_unstable();
    assert_eq!(
        tried,
        [
            "github",
            "github-actions",
            "github-issues",
            "gitlab",
            "gitlab-ci",
            "gitlab-issues",
            "jira",
            "linear",
            "rest",
            "slack",
            "webhook-out"
        ]
    );
    Ok(())
}

#[test]
fn a_host_pasted_as_an_address_in_any_case_is_its_host() -> Result<(), String> {
    let home = tempfile::tempdir().map_err(|error| error.to_string())?;
    let vault = Arc::new(Memory::default());
    let connector = Connector::new(home.path().into(), vault, Arc::new(Near(1)));
    let wish = Wish {
        id: "rest".into(),
        scopes: vec!["rest-call".into()],
        host: Some(" HTTPS://API.Example.com/ ".into()),
        ..Wish::default()
    };
    let made = connector.with_key(&wish, "made-up-key")?;
    assert_eq!(made.host.as_deref(), Some("api.example.com"));
    Ok(())
}
