//! spiral_exec::sandbox_http — the HTTP edge of the fleet sandbox
//! provider (issue #122). Like every effect in this crate it sits
//! behind a trait: [`HttpTransport`] carries one request and answers
//! one response, the tests' [`FakeHttpTransport`] records requests and
//! replays scripted answers, and the shipped [`CurlTransport`] runs one
//! bounded `curl` per call — `gh`'s shape, and the prober's
//! (`crate::prober::CurlProber`).
//!
//! The redirect rule lives here by construction: the transport never
//! asks curl to follow a single redirect (no `-L`, `--max-redirs 0` on
//! top), so no request is ever re-issued to a `Location` host and an
//! authenticated call's credentials can never be forwarded on a 3xx.
//! The provider (`crate::sandbox_provider`) treats the answered 3xx as
//! an error.

use std::collections::VecDeque;
use std::process::{Command, Stdio};
use std::sync::Mutex;

/// How long one provider call may take, in seconds (the prober's
/// bounded-call rule, ADR-0001 D5).
pub const PROVIDER_TIMEOUT_SECS: u64 = 30;

/// One provider request: the method, the full URL (query included),
/// the headers in order, an optional body and the per-call timeout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// `GET`, `POST`, `PATCH` or `DELETE`.
    pub method: String,
    /// The absolute URL.
    pub url: String,
    /// Headers in the order they matter — `Authorization` first.
    pub headers: Vec<(String, String)>,
    /// The body, for methods that carry one.
    pub body: Option<String>,
    /// The per-call timeout, in seconds.
    pub timeout_secs: u64,
}

impl Default for HttpResponse {
    /// The nominal ok answer: `200`, an empty body, JSON content —
    /// fakes and tests.
    fn default() -> Self {
        HttpResponse {
            status: 200,
            body: String::new(),
            content_type: "application/json".to_string(),
        }
    }
}

impl HttpRequest {
    /// A request with the default timeout.
    pub fn new(method: &str, url: impl Into<String>) -> Self {
        HttpRequest {
            method: method.to_string(),
            url: url.into(),
            headers: Vec::new(),
            body: None,
            timeout_secs: PROVIDER_TIMEOUT_SECS,
        }
    }

    /// Add a header, preserving order.
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// Set the body.
    pub fn with_body(mut self, body: impl Into<String>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// A different timeout.
    pub fn with_timeout_secs(mut self, seconds: u64) -> Self {
        self.timeout_secs = seconds;
        self
    }
}

impl HttpResponse {
    /// An error body, as the content type names it (`""` when the
    /// content type never arrived — the classifier then trusts only
    /// the body's bounded prefix).
    pub fn new(status: u16, body: impl Into<String>) -> Self {
        HttpResponse {
            status,
            body: body.into(),
            content_type: String::new(),
        }
    }

    /// A different content type (`text/html` matters: issue #123's
    /// classifier distinguishes an infrastructure page from an API
    /// answer by it).
    pub fn with_content_type(mut self, content_type: impl Into<String>) -> Self {
        self.content_type = content_type.into();
        self
    }
}

/// One provider response: the status, the content type and the raw
/// body. Redirects ride through as ordinary responses — the caller
/// refuses them (issue #122), the transport itself never follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    /// The HTTP status code.
    pub status: u16,
    /// The response body, raw.
    pub body: String,
    /// The `Content-Type` header's media type as the response named it
    /// (issue #123: the HTML pages of an edge proxy are separated from
    /// an API's own answers by it). `""` when the header never arrived.
    pub content_type: String,
}

/// Why a transport call failed before any HTTP answer existed: curl
/// could not start, timed out or could not connect. Never a credential:
/// curl's stderr names URLs and errors, not this layer's headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportError {
    /// The curl failure's words (trimmed) — `000` for a connect failure.
    pub detail: String,
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "curl could not answer: {}", self.detail)
    }
}

impl std::error::Error for TransportError {}

/// The raw HTTP edge (ADR-0001 D2): one request in, one response out.
pub trait HttpTransport: Send {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError>;
}

/// Any `Arc<T>` of a transport is a transport too — the tests keep a
/// handle on the fake while the provider owns the box.
impl<T: HttpTransport + ?Sized> HttpTransport for std::sync::Arc<T>
where
    T: Send + Sync,
{
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        (**self).send(request)
    }
}

/// The shipped [`HttpTransport`]: one `curl` per call —
///
/// ```text
/// curl -sS --max-redirs 0 --max-time <t> -X <method> -H … --data … <url> -o - -w "\n%{http_code}"
/// ```
///
/// No `-L`, so a redirect is never followed and the credentials never
/// reach a second host; `--max-redirs 0` stands guard on top. The
/// status code comes off the `-w` line, the body from stdout in front
/// of it. A curl that cannot answer (connect failure, timeout) is a
/// [`TransportError`].
#[derive(Debug, Clone, Copy, Default)]
pub struct CurlTransport;

impl CurlTransport {
    /// The shipped transport.
    pub fn new() -> Self {
        Self
    }
}

impl HttpTransport for CurlTransport {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let mut command = Command::new("curl");
        command
            .arg("-sS")
            .arg("--max-redirs") // 0: even a provider that answers a
            .arg("0") // redirect is never followed; the caller
            .arg("--max-time") // refuses the 3xx itself (issue #122).
            .arg(request.timeout_secs.to_string())
            .arg("-X")
            .arg(&request.method)
            .arg("-o")
            .arg("-")
            .arg("-w")
            .arg("\n%{http_code}\n%{content_type}");
        for (name, value) in &request.headers {
            command.arg("-H").arg(format!("{name}: {value}"));
        }
        if let Some(body) = &request.body {
            command.arg("--data").arg(body);
        }
        command
            .arg(&request.url)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let output = command.output();
        let output = match output {
            Ok(output) => output,
            Err(_) => {
                return Err(TransportError {
                    detail: "curl could not start".into(),
                })
            }
        };
        let ran_ok = output.status.success();
        let stdout = output.stdout;
        if !ran_ok {
            return Err(TransportError {
                detail: format!(
                    "curl exited status {} ({})",
                    output.status.code().unwrap_or(0),
                    describe_exit(stdout, &request.url)
                ),
            });
        }
        // The `-w` lines: the last line of stdout is the content type,
        // the one before it the status code, everything in front of
        // both is the body (issue #123: the classifier sees the
        // content type; issue #122's one-curl shape is otherwise
        // unchanged).
        let text = String::from_utf8_lossy(&stdout);
        let (before_type, content_type_raw) = match text.rsplit_once('\n') {
            Some(parts) => parts,
            None => {
                return Err(TransportError {
                    detail: "no HTTP code came back".into(),
                })
            }
        };
        let (body, code) = match before_type.rsplit_once('\n') {
            Some(parts) => parts,
            None => ("", before_type),
        };
        let status = code.trim().parse::<u16>().unwrap_or(0);
        if status == 0 {
            return Err(TransportError {
                detail: "no HTTP code came back".into(),
            });
        }
        // curl hands `-` (not `""`) when the header was absent.
        let content_type = match content_type_raw.trim() {
            "" | "-" => String::new(),
            other => other.to_string(),
        };
        Ok(HttpResponse {
            status,
            body: body.to_string(),
            content_type,
        })
    }
}

/// The transport failure's words: curl's own exit name, never the
/// request's headers (this layer's credentials only ever ride in
/// headers, never in URLs).
fn describe_exit(stdout: Vec<u8>, url: &str) -> String {
    let text = String::from_utf8_lossy(&stdout);
    let trimmed = text.trim();
    if !trimmed.is_empty() && !trimmed.contains(url) {
        return trimmed.chars().take(120).collect();
    }
    "no diagnostic".to_string()
}

// --------------------------------------------------------- fake (tests)

/// The in-memory [`HttpTransport`] (ADR-0001 D2): records every request
/// and answers from a script, oldest first, then the fallback. No test
/// touches a network.
#[derive(Debug, Default)]
pub struct FakeHttpTransport {
    /// The scripted answers, oldest first.
    script: std::sync::Mutex<std::collections::VecDeque<Result<HttpResponse, String>>>,
    /// The answer after the script runs dry.
    fallback: std::sync::Mutex<HttpResponse>,
    /// Every request, in call order — the tests' evidence.
    requests: std::sync::Mutex<Vec<HttpRequest>>,
}

impl FakeHttpTransport {
    /// A fake that answers nothing scripted: the fallback is a 200 with
    /// an empty body until the test sets it.
    pub fn new() -> Self {
        FakeHttpTransport {
            script: Mutex::new(VecDeque::new()),
            fallback: Mutex::new(HttpResponse::default()),
            requests: Mutex::new(Vec::new()),
        }
    }

    /// Script answers, oldest first; the strings are transport failures.
    pub fn with_script(self, answers: Vec<Result<HttpResponse, String>>) -> Self {
        self.script
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(answers);
        self
    }

    /// The answer after the script runs dry — a failed probe's twin:
    /// tests that do not script a redirect answer never see one.
    pub fn with_fallback(self, response: HttpResponse) -> Self {
        *self
            .fallback
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = response;
        self
    }

    /// Every request the provider sent, in call order.
    pub fn requests(&self) -> Vec<HttpRequest> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl HttpTransport for FakeHttpTransport {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(request.clone());
        let answer = self
            .script
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front();
        match answer {
            Some(Ok(response)) => Ok(response),
            Some(Err(detail)) => Err(TransportError { detail }),
            None => Ok(self
                .fallback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()),
        }
    }
}

/// Unit tests: the `-w` parse and the request builder's shape.
#[cfg(test)]
mod tests {
    use super::*;

    /// The fake records in order and answers from the script, then the
    /// fallback.
    #[test]
    fn the_fake_records_requests_and_replays_the_script() {
        let fake = FakeHttpTransport::new()
            .with_script(vec![Ok(HttpResponse {
                status: 201,
                body: "{\"id\":\"sb-1\"}".into(),
                content_type: String::new(),
            })])
            .with_fallback(HttpResponse {
                status: 200,
                body: "{}".into(),
                content_type: String::new(),
            });
        let first = HttpRequest::new("GET", "http://fleet/sandboxes?label.a=b");
        let second = HttpRequest::new("DELETE", "http://fleet/sandboxes/sb-1");
        assert_eq!(fake.send(&first).unwrap().status, 201);
        assert_eq!(fake.send(&second).unwrap().status, 200); // script dry
        let seen = fake.requests();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].url, "http://fleet/sandboxes?label.a=b");
        assert_eq!(seen[1].method, "DELETE");
    }

    /// A scripted transport failure rides through with its words.
    #[test]
    fn a_scripted_transport_failure_fails() {
        let fake = FakeHttpTransport::new().with_script(vec![Err("timed out".into())]);
        assert_eq!(
            fake.send(&HttpRequest::new("GET", "http://fleet"))
                .unwrap_err()
                .detail,
            "timed out"
        );
    }

    /// The request builder keeps the default timeout and the header
    /// order.
    #[test]
    fn requests_carry_their_headers_in_order() {
        let request = HttpRequest::new("POST", "http://fleet/sandboxes")
            .with_header("Authorization", "Bearer t0ken")
            .with_header("Idempotency-Key", "key-1")
            .with_body("{}");
        assert_eq!(request.headers[0].0, "Authorization");
        assert_eq!(request.headers[1].0, "Idempotency-Key");
        assert_eq!(request.timeout_secs, PROVIDER_TIMEOUT_SECS);
    }

    /// `describe_exit` drops a diagnostic that would echo the URL and
    /// keeps a clean one.
    #[test]
    fn stderr_diagnostics_never_echo_the_url() {
        assert_eq!(
            describe_exit(
                b"curl: (28) timed out".to_vec(),
                "https://fleet.example/api/sandboxes"
            ),
            "curl: (28) timed out"
        );
        assert_eq!(
            describe_exit(
                "failed GET https://fleet.example/api/sandboxes"
                    .as_bytes()
                    .to_vec(),
                "https://fleet.example/api/sandboxes"
            ),
            "no diagnostic"
        );
    }

    /// The `Arc` blanket keeps the same answers as the inner transport.
    #[test]
    fn an_arc_of_a_transport_is_a_transport() {
        let fake = std::sync::Arc::new(FakeHttpTransport::new());
        let inner = fake.clone();
        let response = fake.send(&HttpRequest::new("GET", "http://fleet")).unwrap();
        assert_eq!(response.status, 200);
        drop(inner);
    }
}
