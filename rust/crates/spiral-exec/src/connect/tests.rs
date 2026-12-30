use super::http::{Http, Request, Response};
use super::vault::{Key, Memory, Vault};
use super::*;
use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

/// A service that answers from a list and remembers what it was asked.
#[derive(Default)]
struct Service {
    answers: Mutex<VecDeque<(u16, &'static str)>>,
    asked: Mutex<Vec<Request>>,
}

impl Http for Service {
    fn send(&self, request: &Request) -> Result<Response, String> {
        let mut asked = self.asked.lock().unwrap_or_else(PoisonError::into_inner);
        asked.push(request.clone());
        let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        let (status, body) = answers.pop_front().ok_or("nothing left to say")?;
        Ok(Response {
            status,
            headers: Vec::new(),
            body: body.into(),
        })
    }
}

struct Desk {
    home: tempfile::TempDir,
    vault: Arc<Memory>,
    service: Arc<Service>,
    connector: Connector,
}

/// The browser comes back to one port, so those tests take turns.
static PORT_TURN: Mutex<()> = Mutex::new(());

fn desk(answers: &[(u16, &'static str)]) -> Result<Desk, String> {
    let home = tempfile::tempdir().map_err(|error| error.to_string())?;
    let apps = "github = \"app1\"\nlinear = \"app2\"\nslack = \"app3\"\n";
    std::fs::write(home.path().join("apps.toml"), apps).map_err(|error| error.to_string())?;
    let (vault, service) = (Arc::new(Memory::default()), Arc::new(Service::default()));
    *service
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = answers.iter().copied().collect();
    let connector = Connector::new(home.path().into(), vault.clone(), service.clone());
    Ok(Desk {
        home,
        vault,
        service,
        connector,
    })
}

impl Desk {
    fn asked(&self) -> Vec<Request> {
        let asked = self.service.asked.lock();
        asked.unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn file(&self) -> String {
        std::fs::read_to_string(connections::path(self.home.path())).unwrap_or_default()
    }
}

fn wish(id: &str, scopes: &[&str]) -> Wish {
    Wish {
        id: id.into(),
        scopes: scopes.iter().map(|scope| scope.to_string()).collect(),
        ..Wish::default()
    }
}

const GO_ON: &dyn Fn() -> bool = &|| false;

#[test]
fn a_code_signs_in_and_the_key_stays_out_of_the_file() -> Result<(), String> {
    let desk = desk(&[
        (
            200,
            r#"{"device_code":"dev","user_code":"AB-12","verification_uri":"https://github.com/login/device","expires_in":900,"interval":1}"#,
        ),
        (200, r#"{"error":"authorization_pending"}"#),
        (
            200,
            r#"{"access_token":"sesame","refresh_token":"again","expires_in":28800}"#,
        ),
        (200, r#"{"login":"ada"}"#),
    ])?;
    let wish = wish("github", &["github-pr", "not-a-scope"]);
    let trip = desk.connector.begin(&wish)?;
    assert_eq!(trip.code(), Some("AB-12"));
    let made = desk.connector.finish(&wish, trip, GO_ON)?;
    assert_eq!((made.account.as_str(), made.by_hand), ("ada", false));
    assert_eq!(made.scopes, ["github-pr"]);
    assert_eq!(
        desk.vault.get("github")?.map(|key| key.key),
        Some("sesame".into())
    );
    assert!(desk.file().contains("ada"));
    assert!(!desk.file().contains("sesame") && !desk.file().contains("again"));
    let last = desk.asked().pop().unwrap_or_default();
    assert_eq!(last.url, "https://api.github.com/user");
    assert!(last
        .headers
        .contains(&("Authorization".into(), "Bearer sesame".into())));
    Ok(())
}

#[test]
fn the_browser_comes_back_with_its_own_state_only() -> Result<(), String> {
    let _port = PORT_TURN.lock().unwrap_or_else(PoisonError::into_inner);
    let desk = desk(&[
        (
            200,
            r#"{"ok":true,"authed_user":{"access_token":"sesame"}}"#,
        ),
        (200, r#"{"ok":true,"user":"ada"}"#),
    ])?;
    let wish = wish("slack", &["slack-post"]);
    let trip = desk.connector.begin(&wish)?;
    let page = trip.page().to_string();
    assert!(
        page.contains("user_scope=chat%3Awrite") && page.contains("code_challenge_method=S256")
    );
    let state = page
        .split("state=")
        .nth(1)
        .and_then(|rest| rest.split('&').next());
    let state = state.unwrap_or_default().to_string();
    let visit = move |path: String| -> String {
        let Ok(mut stream) = TcpStream::connect(("127.0.0.1", PORT)) else {
            return String::new();
        };
        let _ = write!(stream, "GET {path} HTTP/1.1\r\n\r\n");
        let mut out = String::new();
        let _ = stream.read_to_string(&mut out);
        out
    };
    let browser = std::thread::spawn(move || {
        let stranger = visit("/connected?code=evil&state=guess".into());
        let twice = visit(format!("/connected?code=a&state={state}&state={state}"));
        let own = visit(format!("/connected?code=good%2F1&state={state}"));
        [stranger, twice, own]
    });
    let made = desk.connector.finish(&wish, trip, GO_ON)?;
    let seen = browser.join().unwrap_or_default();
    assert!(seen[0].starts_with("HTTP/1.1 400") && seen[1].starts_with("HTTP/1.1 400"));
    assert!(seen[2].starts_with("HTTP/1.1 200"));
    assert_eq!(made.account, "ada");
    let token = desk.asked().remove(0);
    assert!(token
        .body
        .is_some_and(|body| body.contains("code=good%2F1&code_verifier=")));

    // Nobody comes, and the person gives up.
    let trip = desk.connector.begin(&wish)?;
    let stopped = desk.connector.finish(&wish, trip, &|| true);
    assert_eq!(stopped.err().as_deref(), Some(STOPPED));
    Ok(())
}

#[test]
fn a_key_made_by_hand_is_tried_before_it_is_kept() -> Result<(), String> {
    let desk = desk(&[
        (401, "{}"),
        (200, r#"{"emailAddress":"ada@acme.test"}"#),
        (200, r#"{"username":"ada"}"#),
    ])?;
    let mut jira = wish("jira", &["jira-issues"]);
    jira.account = "ada@acme.test".into();
    assert!(desk.connector.with_key(&jira, "k").is_err(), "no host yet");
    jira.host = Some("https://Acme.atlassian.net/".into());
    assert!(desk.connector.with_key(&jira, "k").is_err(), "refused");
    assert_eq!(desk.vault.get("jira")?, None);
    assert_eq!(desk.file(), "");
    desk.connector.with_key(&jira, " k\n")?;
    let last = desk.asked().pop().unwrap_or_default();
    assert_eq!(last.url, "https://acme.atlassian.net/rest/api/3/myself");
    let basic = "Basic YWRhQGFjbWUudGVzdDpr".to_string();
    assert!(last.headers.contains(&("Authorization".into(), basic)));

    let mut gitlab = wish("gitlab", &["gitlab-mr"]);
    for host in ["evil.test/x?", "a b", "user@host"] {
        gitlab.host = Some(host.into());
        assert!(desk.connector.with_key(&gitlab, "k").is_err(), "{host}");
    }
    gitlab.host = Some("git.acme.test:8443".into());
    desk.connector.with_key(&gitlab, "k")?;
    let last = desk.asked().pop().unwrap_or_default();
    assert_eq!(last.url, "https://git.acme.test:8443/api/v4/user");
    Ok(())
}

#[test]
fn a_key_near_its_end_is_changed_and_one_refused_is_marked() -> Result<(), String> {
    let desk = desk(&[
        (
            200,
            r#"{"access_token":"new","refresh_token":"r2","expires_in":28800}"#,
        ),
        (200, r#"{"login":"ada"}"#),
        (401, "{}"),
    ])?;
    let old = Key {
        key: "old".into(),
        refresh: Some("r1".into()),
    };
    desk.vault.set("github", &old)?;
    let one = Connection {
        scopes: vec!["github-pr".into()],
        until: Some(now() + 10),
        ..Connection::default()
    };
    connections::change(desk.home.path(), |all| all.insert("github".into(), one))
        .map_err(|error| error.to_string())?;
    assert!(desk.connector.check("github")?);
    assert_eq!(
        desk.vault.get("github")?.and_then(|key| key.refresh),
        Some("r2".into())
    );
    let get = || Request {
        method: "GET",
        url: "/user".into(),
        ..Request::default()
    };
    assert!(desk.connector.ask("github", get()).is_err());
    let expired = || desk.connector.connection("github").map(|one| one.expired);
    assert!(expired()?);
    let away = Request {
        url: "https://evil.test/".into(),
        ..get()
    };
    assert!(desk.connector.ask("github", away).is_err());
    assert_eq!(desk.asked().len(), 3, "nothing goes to another host");

    desk.connector
        .grant("github", Reach::Projects(vec!["/p".into()]))?;
    desk.connector.disconnect("github")?;
    assert_eq!(desk.vault.get("github")?, None);
    assert!(desk.connector.grant("github", Reach::Shared).is_err());
    Ok(())
}

#[test]
fn without_a_registration_the_sign_in_says_so() -> Result<(), String> {
    let desk = desk(&[])?;
    let said = desk.connector.begin(&wish("gitlab", &["gitlab-mr"]));
    assert_eq!(
        said.err().as_deref(),
        Some("Spiral is not registered with GitLab yet.")
    );
    let said = desk.connector.begin(&wish("jira", &["jira-issues"]));
    assert!(said.is_err());
    Ok(())
}

fn about_to_end(desk: &Desk, left: u64) -> Result<(), String> {
    let old = Key {
        key: "old".into(),
        refresh: Some("r1".into()),
    };
    desk.vault.set("github", &old)?;
    let one = Connection {
        until: Some(now() + left),
        ..Connection::default()
    };
    connections::change(desk.home.path(), |all| all.insert("github".into(), one))
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[test]
fn two_programs_change_a_key_once() -> Result<(), String> {
    // The service has one answer; a second question would fail.
    let new = r#"{"access_token":"new","refresh_token":"r2","expires_in":28800}"#;
    let desk = desk(&[(200, new)])?;
    about_to_end(&desk, 0)?;
    let (vault, service) = (desk.vault.clone(), desk.service.clone());
    let other = Connector::new(desk.home.path().into(), vault, service);
    let both = std::thread::scope(|scope| {
        let threads = [&desk.connector, &other].map(|one| scope.spawn(|| one.key("github")));
        threads.map(|one| one.join().unwrap_or(Err("fell over".into())))
    });
    for key in both {
        assert_eq!(key?.key, "new");
    }
    assert!(!desk.connector.connection("github")?.expired);
    Ok(())
}

#[test]
fn trouble_at_the_service_does_not_end_a_connection() -> Result<(), String> {
    let desk = desk(&[
        (429, "{}"),
        (503, "{}"),
        (403, "{}"),
        (200, r#"{"error":"bad_refresh_token"}"#),
    ])?;
    about_to_end(&desk, 200)?;
    assert_eq!(desk.connector.key("github")?.key, "old", "it still works");
    about_to_end(&desk, 5000)?;
    for _ in 0..2 {
        assert!(desk.connector.check("github").is_err());
        assert!(!desk.connector.connection("github")?.expired);
    }
    about_to_end(&desk, 0)?;
    assert!(desk.connector.key("github").is_err());
    assert!(desk.connector.connection("github")?.expired, "refused");
    Ok(())
}

#[test]
fn a_cancelled_sign_in_keeps_nothing() -> Result<(), String> {
    let desk = desk(&[
        (
            200,
            r#"{"device_code":"d","user_code":"A","verification_uri":"https://github.com/login/device","interval":1}"#,
        ),
        (200, r#"{"access_token":"sesame"}"#),
        (200, r#"{"login":"ada"}"#),
    ])?;
    let wish = wish("github", &["github-pr"]);
    let trip = desk.connector.begin(&wish)?;
    // Cancelled while the service hands out the key.
    let stop = || desk.asked().len() > 1;
    let made = desk.connector.finish(&wish, trip, &stop);
    assert_eq!(made.err().as_deref(), Some(STOPPED));
    assert_eq!(
        (desk.vault.get("github")?, desk.file()),
        (None, String::new())
    );
    let shown = Request {
        headers: vec![("Authorization".into(), "sesame".into())],
        ..Request::default()
    };
    assert!(!format!("{shown:?}").contains("sesame"));
    Ok(())
}

#[test]
fn a_sign_in_just_cancelled_leaves_the_port_to_the_next() -> Result<(), String> {
    let _port = PORT_TURN.lock().unwrap_or_else(PoisonError::into_inner);
    let desk = desk(&[])?;
    let slack = wish("slack", &["slack-post"]);
    let old = desk.connector.begin(&slack)?;
    std::thread::scope(|scope| {
        scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(old);
        });
        desk.connector.begin(&slack).map(|_| ())
    })
}

#[test]
fn every_renewal_is_logged_with_a_safe_reason() -> Result<(), String> {
    let desk = desk(&[
        (503, "sesame"),
        (200, "<html>sesame"),
        (
            200,
            r#"{"error":"bad_refresh_token","error_description":"sesame"}"#,
        ),
        (200, r#"{"access_token":"new","expires_in":28800}"#),
    ])?;
    let last = || connections::last_refresh(desk.home.path(), "github");
    let failed = || last().and_then(|one| one.failed);
    for why in ["service unavailable", "malformed response"] {
        about_to_end(&desk, 200)?;
        assert_eq!(desk.connector.key("github")?.key, "old");
        assert_eq!(failed().as_deref(), Some(why));
    }
    about_to_end(&desk, 0)?;
    assert!(desk.connector.key("github").is_err());
    assert_eq!(failed().as_deref(), Some("rejected credential"));
    about_to_end(&desk, 0)?;
    assert_eq!(desk.connector.key("github")?.key, "new");
    assert!(last().is_some_and(|one| one.failed.is_none()));
    // Nothing left to say: the service gives no answer at all.
    about_to_end(&desk, 0)?;
    let said = desk.connector.key("github").err().unwrap_or_default();
    assert_eq!(said, "The key of `github` was not renewed: unknown.");

    let log = std::fs::read_to_string(connections::refresh_log_path(desk.home.path()))
        .map_err(|error| error.to_string())?;
    assert_eq!(log.lines().count(), 5);
    for secret in ["sesame", "old", "r1", "new", "http"] {
        assert!(!log.contains(&format!("\"{secret}")), "{log}");
    }
    assert!(!log.contains("sesame") && !log.contains("://"), "{log}");
    Ok(())
}

#[test]
fn a_lost_network_and_a_refused_key_are_told_apart() {
    let lost = |why: &str| renewed(Err(why.into())).err();
    assert_eq!(lost(http::UNREACHABLE), Some(Failed::Network));
    assert_eq!(lost(http::SLOW), Some(Failed::Timeout));
    let refused = Response {
        status: 400,
        body: r#"{"error":"invalid_grant"}"#.into(),
        ..Response::default()
    };
    assert_eq!(renewed(Ok(refused)).err(), Some(Failed::Rejected));
}
