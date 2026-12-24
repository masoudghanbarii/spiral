//! spiral_core::refresh — the shared response normalizer of the refresh
//! path (issue #192). Every refresh call site that reads an HTTP
//! response body — the desktop app's manual-run POST, the gh-CLI reads
//! whose stderr carries the API's error bodies — used to pass error
//! bodies through as they arrived, so a gateway's HTML interstitial (a
//! 502 apology, a firewall's 403 page) flowed into warnings and trace
//! spans verbatim.
//!
//! This module sits at the boundary: one failed response in, one
//! [`RefreshError`] out — the [`RefreshErrorKind`] (an HTML-page gateway
//! error, a JSON-shaped permission refusal and an HTML deny page are
//! three distinct kinds, so park/ retry/ surface decisions can differ),
//! the original status, the endpoint, the probe headers a gateway
//! interstitial carries (retry-after and content length, capped) and a
//! one-line description that never carries a byte of markup: the page
//! body is reduced to a bounded plain-text excerpt
//! ([`EXCERPT_BYTES`]) and the whole record is capped
//! ([`MAX_DESCRIPTION_BYTES`]), so error telemetry never ingests more
//! than the cap.
//!
//! Pure: data in, data out — no I/O, no clock, no spawning (ADR-0001
//! D2). The message embeds the status and the endpoint, never the raw
//! body.

use std::fmt;

use crate::error_classification::{is_html_body, is_html_response, HTML_SNIFF_PREFIX};

/// How much of the body the plain-text extraction may read (issue
/// #192): a bounded opening — a huge page is never read whole.
pub const EXCERPT_WINDOW: usize = 2048;

/// How much plain text the record keeps from an error body (issue
/// #192): a title or a first line — enough to name the page, never the
/// page.
pub const EXCERPT_BYTES: usize = 120;

/// The hard cap of the one-line description the warnings, the toast and
/// every error store receive (issue #192): a structured line, never a
/// wall of markup.
pub const MAX_DESCRIPTION_BYTES: usize = 320;

/// The recorded content-length cap (issue #192: "content length up to a
/// cap"): a probe header is context, and an absurd one stays out.
pub const CONTENT_LENGTH_CAP: u64 = 1 << 30;

/// The class of a failed refresh response (issue #192). The kinds are
/// the record's `kind` field — snake_case, aggregable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshErrorKind {
    /// A gateway, proxy or edge hop answered (its own error page or a
    /// 5xx) — the application may never have seen the request.
    GatewayError,
    /// The application refused the credentials or permissions, with a
    /// JSON body — an API-level denial. Distinct from the HTML deny
    /// page below, so policy (park vs. retry vs. surface) can differ.
    PermissionDenied,
    /// A firewall / WAF / edge deny page (HTML 401/403) answered before
    /// the application — its own class, never confused with a JSON
    /// permission error.
    PermissionDeniedHtml,
    /// The body was not a usable refresh payload (unparseable text
    /// where JSON was expected, or an HTML page outside the gateway and
    /// permission ranges).
    ParseFailure,
}

impl RefreshErrorKind {
    /// The structured `kind` field name.
    pub fn name(self) -> &'static str {
        match self {
            RefreshErrorKind::GatewayError => "gateway_error",
            RefreshErrorKind::PermissionDenied => "permission_denied",
            RefreshErrorKind::PermissionDeniedHtml => "permission_denied_html",
            RefreshErrorKind::ParseFailure => "parse_failure",
        }
    }
}

/// One normalized refresh failure (issue #192): the classification, the
/// original status, the endpoint, the probe headers of a gateway
/// interstitial (retry-after, content length) and the one-line
/// description every warning and log renders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshError {
    /// The kind.
    pub kind: RefreshErrorKind,
    /// The response's HTTP status code, as the response said it.
    pub status: u16,
    /// The endpoint (the path or the hop's name — never credentials,
    /// never a full signed URL the caller's contract keeps out).
    pub endpoint: String,
    /// The one-line description, at most [`MAX_DESCRIPTION_BYTES`]
    /// bytes: the kind, the status, the endpoint and at most
    /// [`EXCERPT_BYTES`] of the body's plain text. No markup, no
    /// control characters, one line.
    pub description: String,
    /// The `Retry-After` header in seconds, when the response carried a
    /// numeric one.
    pub retry_after_s: Option<u64>,
    /// The `Content-Length` header, when carried and at most
    /// [`CONTENT_LENGTH_CAP`].
    pub content_length: Option<u64>,
}

impl fmt::Display for RefreshError {
    /// The exact words warnings, toasts and error stores print (issue
    /// #192: render warnings from this record only).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.description)
    }
}

/// Normalize one failed HTTP response (issue #192): the status, the
/// `Content-Type` (`None` when the header never arrived), the body and
/// the endpoint in — one [`RefreshError`] out. Callers hand this every
/// non-2xx body of the refresh path; the classification rides the
/// content type and the JSON parse, not the raw body's look.
pub fn normalize_response(
    status: u16,
    content_type: Option<&str>,
    body: &[u8],
    endpoint: &str,
) -> RefreshError {
    let html = is_html_response(content_type, body);
    let value: Option<serde_json::Value> =
        serde_json::from_slice(&body[..body.len().min(EXCERPT_WINDOW * 2)]).ok();
    let kind = kind_for(status, html, value.is_some());
    let excerpt = if html {
        page_excerpt(body)
    } else if let Some(value) = &value {
        json_message(value)
    } else {
        plain_excerpt(body)
    };
    RefreshError {
        kind,
        status,
        endpoint: endpoint.trim().to_string(),
        description: describe(kind, status, endpoint, &excerpt),
        // The probe headers are the caller's to attach: the four
        // arguments here are everything every refresh edge carries.
        retry_after_s: None,
        content_length: None,
    }
}

impl RefreshError {
    /// Attach the probe headers a captured response carried (issue
    /// #192: retry-after and content length, up to the cap). Numeric
    /// parses only; an HTTP-date or a junk value stays `None`.
    pub fn with_probe_headers(
        mut self,
        retry_after: Option<&str>,
        content_length: Option<&str>,
    ) -> Self {
        self.retry_after_s = retry_after.and_then(|v| v.trim().parse::<u64>().ok());
        self.content_length = content_length
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&n| n <= CONTENT_LENGTH_CAP);
        self
    }
}

/// The structured words of an error *text* that carries an HTML page —
/// the gh-CLI edge (issue #192): gh's stderr can ride a gateway's page,
/// and the raw text flowed into spans and console lines verbatim. The
/// first `<` starts the page; the status gh named rides the line; the
/// description is the capped one-liner. `None` when the text carries no
/// page — the caller keeps its own words.
pub fn normalize_error_text(text: &str, endpoint: &str) -> Option<String> {
    if !is_html_body(text.as_bytes()) {
        return None;
    }
    let from_tag = text.find('<').unwrap_or(text.len());
    let status = status_in_text(text);
    Some(normalize_response_raw(
        status,
        Some("text/html"),
        &text[from_tag..],
        endpoint,
    ))
}

/// Same as [`normalize_response`] but takes the text form callers hold.
fn normalize_response_raw(
    status: u16,
    content_type: Option<&str>,
    text: &str,
    endpoint: &str,
) -> String {
    let html = is_html_response(content_type, text.as_bytes());
    let excerpt = if html {
        page_excerpt(text.as_bytes())
    } else {
        plain_excerpt(text.as_bytes())
    };
    describe(kind_for(status, html, false), status, endpoint, &excerpt)
}

/// The `HTTP <three digits>` status gh names in its stderr, `0` when
/// none. The first match wins (gh prints one per failure).
fn status_in_text(text: &str) -> u16 {
    let lower = text.to_ascii_lowercase();
    let mut rest = lower.as_str();
    while let Some(at) = rest.find("http ") {
        let tail = &rest[at + "http ".len()..];
        let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.len() == 3 {
            return digits.parse::<u16>().unwrap_or(0);
        }
        rest = tail;
    }
    0
}

/// The kind of one failed response: the content type plus the JSON
/// parse decide (issue #192) — an HTML page is never an application
/// permission error, and a JSON 403 is never an edge deny page.
pub fn kind_for(status: u16, html: bool, json: bool) -> RefreshErrorKind {
    if html {
        match status {
            429 | 500..=599 => RefreshErrorKind::GatewayError,
            401 | 403 => RefreshErrorKind::PermissionDeniedHtml,
            _ => RefreshErrorKind::ParseFailure,
        }
    } else if json {
        match status {
            401 | 403 => RefreshErrorKind::PermissionDenied,
            429 | 500..=599 => RefreshErrorKind::GatewayError,
            _ => RefreshErrorKind::ParseFailure,
        }
    } else {
        RefreshErrorKind::ParseFailure
    }
}

/// The one-line description (issue #192): kind words, the status, the
/// endpoint, and — when there was readable text — the bounded excerpt.
/// Capped at [`MAX_DESCRIPTION_BYTES`], no tags, one line.
fn describe(kind: RefreshErrorKind, status: u16, endpoint: &str, excerpt: &str) -> String {
    let words = match kind {
        RefreshErrorKind::GatewayError => "gateway error",
        RefreshErrorKind::PermissionDenied | RefreshErrorKind::PermissionDeniedHtml => {
            "permission denied"
        }
        RefreshErrorKind::ParseFailure => "refresh failed",
    };
    let detail = if excerpt.is_empty() {
        format!("HTTP {status} from {endpoint} — the body carried no readable text")
    } else {
        format!("HTTP {status} from {endpoint} — says: {excerpt}")
    };
    cap(format!("{words}: {detail}"))
}

/// The bounded plain-text excerpt of an HTML page body (issue #192):
/// the `<title>`'s text when the bounded opening carries one, else the
/// first readable words with the tags stripped. Tags, attribute text,
/// control characters and newlines never survive — the excerpt is plain
/// text only.
pub fn page_excerpt(body: &[u8]) -> String {
    let prefix_len = body.len().min(EXCERPT_WINDOW.max(HTML_SNIFF_PREFIX));
    let text = String::from_utf8_lossy(&body[..prefix_len]);
    let raw = match title_text(&text) {
        Some(t) if !t.trim().is_empty() => t,
        _ => strip_tags(&text),
    };
    plain(Some(&raw), EXCERPT_BYTES)
}

/// The `<title>…</title>` text of a page, when the opening carries one.
fn title_text(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let after = text[start..].find('>')? + start + 1;
    let end = lower[after..].find("</title>")?;
    Some(text[after..after + end].to_string())
}

/// The tags stripped: everything between `<` and `>` is gone.
fn strip_tags(text: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for ch in text.chars() {
        match ch {
            '<' => inside = true,
            '>' => inside = false,
            c if !inside => out.push(c),
            _ => {}
        }
    }
    out
}

/// The bounded `message`/`error` words of a JSON error body (issue
/// #192) — the API's own one-liner, control-stripped and capped.
fn json_message(value: &serde_json::Value) -> String {
    let words = value
        .get("message")
        .and_then(|v| v.as_str())
        .filter(|w| !w.trim().is_empty())
        .or_else(|| {
            value
                .get("error")
                .and_then(|v| v.as_str())
                .filter(|w| !w.trim().is_empty())
        });
    plain(words, EXCERPT_BYTES)
}

/// The bounded plain text of a non-JSON, non-HTML body (issue #192).
fn plain_excerpt(body: &[u8]) -> String {
    let prefix_len = body.len().min(EXCERPT_WINDOW);
    let text = String::from_utf8_lossy(&body[..prefix_len]);
    plain(Some(&text), EXCERPT_BYTES)
}

/// The excerpt's final form: whitespace collapsed, control characters
/// and tags dropped, at most `bytes` long, trimmed.
fn plain(text: Option<&str>, bytes: usize) -> String {
    let Some(text) = text else {
        return String::new();
    };
    let mut out = String::new();
    let mut space = true;
    for ch in text.chars() {
        let clean = match ch {
            '\t' | '\n' | '\r' => {
                if space {
                    continue;
                }
                space = true;
                ' '
            }
            ' ' => {
                if space {
                    continue;
                }
                space = true;
                ch
            }
            '<' | '>' | '\u{fffd}' | '\u{0}'..='\u{1f}' | '\u{7f}' => continue,
            c => {
                space = false;
                c
            }
        };
        if out.len() + clean.len_utf8() > bytes {
            break;
        }
        out.push(clean);
    }
    out.trim_end().to_string()
}

/// The one-line cap: at most [`MAX_DESCRIPTION_BYTES`] bytes, the tail
/// marked. A record that runs through here is always log-sized.
fn cap(line: String) -> String {
    let reserve = '…'.len_utf8();
    if line.len() <= MAX_DESCRIPTION_BYTES {
        return line;
    }
    let mut cut = MAX_DESCRIPTION_BYTES.saturating_sub(reserve);
    while cut > 0 && !line.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &line[..cut])
}

// --------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    const ENDPOINT: &str = "/api/runs/octo/widget#7/force-start";

    fn norm(status: u16, content_type: Option<&str>, body: &str) -> RefreshError {
        normalize_response(status, content_type, body.as_bytes(), ENDPOINT)
    }

    // Pitfall (a): a gateway 502 with a full HTML body is one structured
    // line carrying the status — no markup survives.
    #[test]
    fn a_gateway_502_html_page_is_one_structured_line_with_no_markup() {
        let page = concat!(
            "<!DOCTYPE html><html><head><title>502 Bad Gateway</title></head><body><h1>502",
            "</h1><p>nginx/1.24</p><blockquote>The proxy could not reach the upstream.",
            "</blockquote></body></html>"
        );
        let e = norm(502, Some("text/html; charset=utf-8"), page);
        assert_eq!(e.kind, RefreshErrorKind::GatewayError);
        assert_eq!(e.endpoint, ENDPOINT);
        assert!(e.description.contains("gateway error"), "{e:?}");
        assert!(e.description.contains("HTTP 502"), "{e:?}");
        assert!(
            e.description.contains("Bad Gateway"),
            "the title names the page: {e:?}"
        );
        assert!(!e.description.contains('<'), "no markup in the line: {e:?}");
        assert!(
            !e.description.contains("nginx"),
            "no page body in the line: {e:?}"
        );
        assert!(!e.description.contains('\n'), "one line only: {e:?}");
        assert!(e.description.len() <= MAX_DESCRIPTION_BYTES, "{e:?}");
        assert_eq!(e.to_string(), e.description);
    }

    // Pitfall (b): the log sink receives the capped record only — a
    // megabyte page in, a one-liner out.
    #[test]
    fn a_huge_page_never_inflates_the_record_or_the_log() {
        let filler = "lorem ipsum gateway apology repeated to megabytes ".repeat(20_000);
        let page = format!("<html><title>503</title><body>{filler}</body></html>");
        let e = norm(503, Some("text/html"), &page);
        assert_eq!(e.kind, RefreshErrorKind::GatewayError);
        assert!(e.description.len() <= MAX_DESCRIPTION_BYTES);
        let logged = e.to_string();
        assert!(logged.len() <= MAX_DESCRIPTION_BYTES);
        assert!(
            !logged.contains("lorem ipsum"),
            "the body's fill never reaches the log: {logged:?}"
        );
        assert!(!logged.contains('<'), "{logged:?}");
    }

    // Pitfall (c): an HTML firewall 403 is its own class, distinct from
    // a JSON permission error.
    #[test]
    fn an_html_403_is_not_a_json_permission_error() {
        let html_403 = norm(
            403,
            Some("text/html"),
            "<html><head><title>Access Denied</title></head><body>policy block</body></html>",
        );
        let json_403 = norm(403, Some("application/json"), r#"{"message":"blocked"}"#);
        assert_eq!(html_403.kind, RefreshErrorKind::PermissionDeniedHtml);
        assert_eq!(json_403.kind, RefreshErrorKind::PermissionDenied);
        assert_ne!(html_403.kind, json_403.kind);
        assert!(
            html_403.description.contains("Access Denied"),
            "{html_403:?}"
        );
        assert!(
            !html_403.description.contains("policy block"),
            "{html_403:?}"
        );
        assert_eq!(
            json_403.description,
            "permission denied: HTTP 403 from /api/runs/octo/widget#7/force-start — says: blocked"
        );
    }

    #[test]
    fn a_json_gateway_error_keeps_kind_and_status_and_names_the_message() {
        let e = norm(
            504,
            Some("application/json"),
            r#"{"error":"upstream timeout"}"#,
        );
        assert_eq!(e.kind, RefreshErrorKind::GatewayError);
        assert!(e.description.contains("HTTP 504"), "{e:?}");
        assert!(e.description.contains("upstream timeout"), "{e:?}");
    }

    #[test]
    fn a_non_json_non_html_body_is_a_parse_failure_with_bounded_text() {
        let e = norm(
            503,
            None,
            "upstream connect error or disconnect/reset before headers\n",
        );
        assert_eq!(e.kind, RefreshErrorKind::ParseFailure);
        assert!(e.description.contains("refresh failed"), "{e:?}");
        assert!(e.description.contains("upstream connect error"), "{e:?}");
        assert!(!e.description.contains('\n'), "{e:?}");
        // A refresh with a genuinely empty body: the line still carries
        // the status and the endpoint.
        let e = norm(502, None, "");
        assert_eq!(e.kind, RefreshErrorKind::ParseFailure);
        assert!(e.description.contains("no readable text"), "{e:?}");
        assert!(e.description.contains("HTTP 502"), "{e:?}");
    }

    #[test]
    fn the_excerpt_is_bounded_by_design() {
        let page = format!("<title>{}</title>", "x".repeat(4_000));
        let e = norm(502, Some("text/html"), &page);
        // The whole line stays under the cap; the excerpt under its own.
        assert!(e.description.len() <= MAX_DESCRIPTION_BYTES, "{e:?}");
        let e = norm(
            403,
            Some("text/html"),
            &format!("<html>{}</html>", "y".repeat(2_000)),
        );
        let start = e.description.find("says: ").unwrap_or(0) + "says: ".len();
        let excerpt = &e.description[start..];
        assert!(excerpt.len() <= EXCERPT_BYTES + 1, "{excerpt:?}");
    }

    #[test]
    fn the_probe_headers_parse_to_bounded_structured_fields() {
        let e = norm(429, Some("text/html"), "<html>slow down</html>")
            .with_probe_headers(Some("30"), Some("524288"));
        assert_eq!(e.retry_after_s, Some(30));
        assert_eq!(e.content_length, Some(524_288));
        assert_eq!(e.kind.name(), "gateway_error");
        // A date-shaped retry-after and a megabyte-scale length stay
        // out (the cap).
        let e = norm(503, None, "busy").with_probe_headers(
            Some("Thu, 16 Dec 2026 13:00:00 GMT"),
            Some(&(1u64 << 40).to_string()),
        );
        assert_eq!(e.retry_after_s, None);
        assert_eq!(e.content_length, None);
    }

    #[test]
    fn a_titleless_page_keeps_its_first_readable_words() {
        let e = norm(
            502,
            None,
            "<html><body>\n<h1>Bad Gateway</h1>\n<p>hop down</p></body></html>",
        );
        // No title: the first readable words name the page — tags and
        // attribute text never survive.
        assert!(e.description.contains("Bad Gateway"), "{e:?}");
        assert!(!e.description.contains('<'), "{e:?}");
        assert!(!e.description.contains("</h1>"), "{e:?}");
    }

    #[test]
    fn an_html_404_degrades_to_parse_failure_without_leaking() {
        let e = norm(
            404,
            Some("text/html"),
            "<html><title>Not Found</title><b>whole page here</b></html>",
        );
        assert_eq!(e.kind, RefreshErrorKind::ParseFailure);
        assert!(e.description.contains("Not Found"), "{e:?}");
        assert!(!e.description.contains("whole page here"), "{e:?}");
    }

    #[test]
    fn a_json_permission_body_past_the_cap_stays_capped() {
        let long = "m".repeat(EXCERPT_BYTES * 3);
        let e = norm(
            401,
            Some("application/json"),
            &format!(r#"{{"message":"{long}"}}"#),
        );
        let start = e.description.find("says: ").unwrap_or(0) + "says: ".len();
        let excerpt = &e.description[start..];
        assert!(excerpt.len() <= EXCERPT_BYTES, "{excerpt:?}");
        assert_eq!(excerpt.len(), EXCERPT_BYTES, "the bound bites: {excerpt:?}");
        assert!(!e.description.contains("exceeded"));
        assert!(e.description.len() <= MAX_DESCRIPTION_BYTES);
    }

    // The gh edge (issue #192): prose stderr that happens to carry a
    // gateway's HTML page is condensed; plain prose is left alone.
    #[test]
    fn an_error_text_carrying_a_page_is_condensed_and_plain_prose_is_not() {
        let stderr = concat!(
            "gh: * request failed: HTTP 502: ",
            "<html><head><title>Bad Gateway</title></head><body>the page nginx wrote",
            "</body></html>"
        );
        let line = normalize_error_text(stderr, "github api").expect("a page is named");
        assert!(line.contains("gateway error"), "{line:?}");
        assert!(line.contains("HTTP 502"), "{line:?}");
        assert!(line.contains("Bad Gateway"), "{line:?}");
        assert!(!line.contains('<'), "{line:?}");
        assert!(!line.contains("nginx"), "{line:?}");
        assert!(
            normalize_error_text("gh: HTTP 403: Resource not accessible", "github api").is_none(),
            "plain prose keeps the caller's own words"
        );
    }

    #[test]
    fn an_error_text_with_an_html_deny_page_names_the_permission_kind() {
        // The gh edge's HTML 403: its own class (issue #192's distinct
        // HTML permission kind), never the JSON permission wording.
        let stderr = concat!(
            "gh: * request failed: HTTP 403: ",
            "<html><head><title>Access Denied</title></head><body>firewall block</body></html>"
        );
        let line = normalize_error_text(stderr, "github api").expect("a page is named");
        assert!(line.contains("permission denied"), "{line:?}");
        assert!(line.contains("HTTP 403"), "{line:?}");
        assert!(line.contains("Access Denied"), "{line:?}");
        assert!(!line.contains("firewall block"), "{line:?}");
    }

    #[test]
    fn a_prose_status_outside_the_digit_count_is_not_a_status() {
        let stderr = "gh: http this is a word then <html><title>403</title></html>";
        let line = normalize_error_text(stderr, "github api").expect("a page");
        // The prose word was not mistaken for a status: the record
        // carries the honest zero, the page's own title only.
        assert!(!line.contains("http this"), "{line:?}");
        assert!(line.contains("403"), "{line:?}");
    }

    #[test]
    fn the_cap_never_splits_a_character() {
        let line = "✁".repeat(MAX_DESCRIPTION_BYTES);
        let capped = cap(line);
        assert!(capped.len() <= MAX_DESCRIPTION_BYTES);
        assert!(capped.ends_with('…'));
    }
}
