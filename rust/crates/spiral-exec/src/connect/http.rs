//! One request to a service, through `curl`. Everything that may hold a key
//! goes in on stdin: a process list shows no header and no body.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

/// How long an answer may take.
const LIMIT: Duration = Duration::from_secs(30);

/// Why nothing answered, where a caller tells the causes apart.
pub(crate) const UNREACHABLE: &str = "The service cannot be reached.";
pub(crate) const SLOW: &str = "The service took too long.";
pub(crate) const UNSAFE: &str = "The connection is not safe.";
pub(crate) const UNREADABLE: &str = "The answer cannot be read.";

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Request {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

/// Without the headers and the body: a key may stand in both.
impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.method, self.url)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    /// Names in small letters.
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Response {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        let found = self.headers.iter().find(|(key, _)| key == name);
        found.map(|(_, value)| value.as_str())
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or_default()
    }
}

/// What answers a request. An error says why nothing did, without the
/// request's words.
pub trait Http: Send + Sync {
    fn send(&self, request: &Request) -> Result<Response, String>;

    /// The same for an answer that takes its time.
    fn wait(
        &self,
        request: &Request,
        _limit: Duration,
        _stop: &dyn Fn() -> bool,
    ) -> Result<Response, String> {
        self.send(request)
    }
}

/// `curl`, one call per request. It follows no redirect: a key stays with
/// the host it is for.
#[derive(Debug, Clone, Copy, Default)]
pub struct Curl;

impl Http for Curl {
    fn send(&self, request: &Request) -> Result<Response, String> {
        self.wait(request, LIMIT, &|| false)
    }

    fn wait(
        &self,
        request: &Request,
        limit: Duration,
        stop: &dyn Fn() -> bool,
    ) -> Result<Response, String> {
        let config = config(request, limit)?;
        let mut child = Command::new("curl")
            .args(["-q", "--config", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("curl did not start: {error}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(config.as_bytes())
                .map_err(|error| format!("curl did not listen: {error}"))?;
        }
        let no = |error: std::io::Error| format!("curl did not answer: {error}");
        let stdout = child.stdout.take();
        let answer = std::thread::spawn(move || {
            let mut answer = Vec::new();
            if let Some(mut stdout) = stdout {
                let _ = stdout.read_to_end(&mut answer);
            }
            answer
        });
        let mut nap = Duration::from_millis(1);
        let status = loop {
            if let Some(status) = child.try_wait().map_err(no)? {
                break status;
            }
            if stop() {
                let _ = child.kill();
                let _ = child.wait();
                return Err("It was stopped.".into());
            }
            std::thread::sleep(nap);
            nap = (nap * 2).min(Duration::from_millis(50));
        };
        if !status.success() {
            return Err(match status.code() {
                Some(6 | 7) => UNREACHABLE.into(),
                Some(28) => SLOW.into(),
                Some(35 | 51 | 60) => UNSAFE.into(),
                code => format!("curl ended with {}.", code.unwrap_or(-1)),
            });
        }
        let answer = answer.join().unwrap_or_default();
        read(&String::from_utf8_lossy(&answer)).ok_or(UNREADABLE.into())
    }
}

/// The request as curl's own file. A line break in a header would be a
/// second header.
fn config(request: &Request, limit: Duration) -> Result<String, String> {
    let quoted = |text: &str| {
        let text = text.replace('\\', "\\\\").replace('"', "\\\"");
        format!(
            "\"{}\"",
            text.replace('\n', "\\n")
                .replace('\r', "\\r")
                .replace('\t', "\\t")
        )
    };
    let broken = |text: &str| text.contains(['\n', '\r', '\0']);
    let headers = || request.headers.iter();
    if broken(&request.url) || headers().any(|(name, value)| broken(name) || broken(value)) {
        return Err("A header or address has a line break.".into());
    }
    let mut out = format!("silent\ninclude\ngloboff\nmax-time = {}\n", limit.as_secs());
    out.push_str(&format!("url = {}\n", quoted(&request.url)));
    out.push_str(&format!("request = {}\n", quoted(request.method)));
    out.push_str("header = \"User-Agent: spiral\"\nheader = \"Expect:\"\n");
    for (name, value) in headers() {
        out.push_str(&format!(
            "header = {}\n",
            quoted(&format!("{name}: {value}"))
        ));
    }
    if let Some(body) = &request.body {
        out.push_str(&format!("data-raw = {}\n", quoted(body)));
    }
    Ok(out)
}

/// The last answer in `text`: a proxy or a "continue" may put one before it.
fn read(text: &str) -> Option<Response> {
    let mut rest = text;
    loop {
        let (head, body) = rest.split_once("\r\n\r\n")?;
        let mut lines = head.lines();
        let status: u16 = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
        if body.starts_with("HTTP/") && (status < 200 || head.contains("onnection established")) {
            rest = body;
            continue;
        }
        let headers = lines.filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.to_ascii_lowercase(), value.trim().to_string()))
        });
        return Some(Response {
            status,
            headers: headers.collect(),
            body: body.to_string(),
        });
    }
}

/// `text` as it may stand in an address or a form.
pub fn encoded(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub fn form(fields: &[(&str, &str)]) -> String {
    let pairs = fields.iter();
    let pairs = pairs.map(|(key, value)| format!("{}={}", encoded(key), encoded(value)));
    pairs.collect::<Vec<_>>().join("&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_reads_behind_a_continue() {
        let text = "HTTP/1.1 100 Continue\r\n\r\nHTTP/2 304\r\nETag: \"a\"\r\nX: y: z\r\n\r\nbody\r\n\r\nmore";
        let read = read(text).unwrap_or_default();
        assert_eq!((read.status, read.header("etag")), (304, Some("\"a\"")));
        assert_eq!(read.header("x"), Some("y: z"));
        assert_eq!(read.body, "body\r\n\r\nmore");
    }

    #[test]
    fn a_header_cannot_bring_another() {
        let mut request = Request {
            method: "GET",
            url: "https://x".into(),
            headers: vec![("A".into(), "b\r\nC: d".into())],
            body: None,
        };
        assert!(config(&request, LIMIT).is_err());
        request.headers = vec![("A".into(), "say \"hi\" \\".into())];
        request.body = Some("{\"a\":\n\"b\"}".into());
        let config = config(&request, LIMIT).unwrap_or_default();
        assert!(config.contains("header = \"A: say \\\"hi\\\" \\\\\"\n"));
        assert!(config.contains("data-raw = \"{\\\"a\\\":\\n\\\"b\\\"}\"\n"));
    }

    #[test]
    fn curl_sends_it_whole_and_follows_nothing() -> std::io::Result<()> {
        use std::io::Read;
        let server = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let url = format!("http://{}/a?b=[1]", server.local_addr()?);
        let heard = std::thread::spawn(move || -> std::io::Result<String> {
            let (mut stream, _) = server.accept()?;
            let mut heard = Vec::new();
            let mut part = [0; 4096];
            while !heard.ends_with(b"end") {
                match stream.read(&mut part)? {
                    0 => break,
                    count => heard.extend(&part[..count]),
                }
            }
            let answer = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\nContent-Length: 2\r\n\r\nhi";
            stream.write_all(answer.as_bytes())?;
            Ok(String::from_utf8_lossy(&heard).into_owned())
        });
        let answer = Curl.send(&Request {
            method: "PATCH",
            url,
            headers: vec![("Authorization".into(), "Bearer \"q\" \\ é".into())],
            body: Some("@one\n\t\"two\" é end".into()),
        });
        let heard = heard.join().unwrap_or(Ok(String::new()))?;
        assert!(heard.starts_with("PATCH /a?b=[1] HTTP/1.1\r\n"), "{heard}");
        assert!(
            heard.contains("Authorization: Bearer \"q\" \\ é\r\n"),
            "{heard}"
        );
        assert!(heard.ends_with("\r\n\r\n@one\n\t\"two\" é end"), "{heard}");
        let answer = answer.unwrap_or_default();
        assert_eq!((answer.status, answer.body.as_str()), (302, "hi"));
        Ok(())
    }

    #[test]
    fn a_form_keeps_every_letter() {
        assert_eq!(form(&[("a b", "c&d=é")]), "a%20b=c%26d%3D%C3%A9");
    }
}
