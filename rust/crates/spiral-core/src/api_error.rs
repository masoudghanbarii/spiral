//! spiral_core::api_error — the server-side HTTP error classification
//! of the JSON API `spiral serve` answers on (issue #282). One shared
//! classifier for every REST route and the WebSocket handshake, so a
//! malformed or unknown resource reference surfaces as a clean 404 and
//! never as an unhandled HTTP 500 — the server-error class stays
//! reserved for genuine operational failures (a store that cannot
//! open, a file that cannot be read), which is what spurious
//! server-error alerts used to fire on the wrong input.
//!
//! Three classes the API distinguishes (`ApiError`):
//!
//!   - [`ApiError::NotFound`] — the resource reference is well formed
//!     but the resource is not there; 404;
//!   - [`ApiError::InvalidFormat`] — the resource reference is
//!     malformed (invalid key, missing required key, non-numeric
//!     identifier); mapped to 404 *alongside* not-found (issue #282:
//!     the same response, so the caller's malformed-path probes do not
//!     split errors across status codes and dashboards do not alert on
//!     expected bad input);
//!   - [`ApiError::Operational`] — a genuine server failure; 500.
//!
//! [`classify`] turns one error into one [`ApiStatus`] — the status
//! code, the stable JSON `error` code and the message. [`not_found`]
//! and [`invalid_key`] build the two 404 classes; [`operational`]
//! builds the 500 one. The WebSocket handshake paths run the same
//! classification *before* the 101 upgrade is written (issue #282), so
//! a malformed `item` query parameter is answered as JSON, never
//! swallowed into an open stream.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2).

// ------------------------------------------------------------- errors

/// One API-side failure, in the three classes the server answers on
/// (issue #282). `NotFound` and `InvalidFormat` are both 404s;
/// `Operational` is the only 500.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// The reference is well formed and the resource is absent.
    NotFound(String),
    /// The reference is malformed: an invalid key, a missing required
    /// key, a non-numeric identifier or any other spelling the
    /// resource grammar refuses.
    InvalidFormat(String),
    /// A genuine server failure — the store would not open, a read
    /// failed, the run log is unreadable. Never raised by a validation
    /// path.
    Operational(String),
}

/// Build a [`ApiError::NotFound`].
pub fn not_found(message: impl Into<String>) -> ApiError {
    ApiError::NotFound(message.into())
}

/// Build a [`ApiError::InvalidFormat`] for a malformed resource
/// reference (`invalid key`, `required key`, malformed identifier).
pub fn invalid_key(message: impl Into<String>) -> ApiError {
    ApiError::InvalidFormat(message.into())
}

/// Build a [`ApiError::Operational`] for a genuine server failure.
pub fn operational(message: impl Into<String>) -> ApiError {
    ApiError::Operational(message.into())
}

/// Map a resource-reference parse failure to its API class. Every
/// `ParseError` the grammar raises is by definition malformed *input*,
/// never a server fault — so an item key that fails the grammar is
/// classified invalid-format (issue #282: the same 404 as not-found).
pub fn from_parse_error(text: &str, error: &crate::span::SpanError) -> ApiError {
    ApiError::InvalidFormat(format!("{text}: {error}"))
}

/// Whether the error is one of the two 404 classes.
pub fn is_client_side(error: &ApiError) -> bool {
    !matches!(error, ApiError::Operational(_))
}

// ---------------------------------------------------------- status

/// The classified answer: the HTTP status code, the stable JSON
/// `error` code strings aggregate on, and the human message (which
/// never embeds attacker-controlled bytes beyond the trimmed reference
/// text it names).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiStatus {
    /// The HTTP status code the route answers with.
    pub status: u16,
    /// The stable JSON `error` code (`not_found`, `invalid_key`,
    /// `internal`).
    pub code: &'static str,
    /// The concise message.
    pub message: String,
}

/// Classify one API error (issue #282):
///
///   - `NotFound` and `InvalidFormat` both answer 404 with the
///     `not_found` error code — the shared classification maps
///     key-validation errors alongside not-found onto the single
///     not-found response, preserving whatever visibility checks the
///     caller already applied;
///   - `Operational` answers 500 with the `internal` error code — the
///     only class allowed to be a server error.
pub fn classify(error: &ApiError) -> ApiStatus {
    let (status, code, message) = match error {
        ApiError::NotFound(message) => (404, "not_found", format!("not found: {message}")),
        ApiError::InvalidFormat(message) => (404, "invalid_key", format!("invalid key: {message}")),
        ApiError::Operational(message) => (500, "internal", format!("internal: {message}")),
    };
    ApiStatus {
        status,
        code,
        message,
    }
}

// --------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_found_maps_to_404() {
        let s = classify(&not_found("owner/repo#404 is not in the store"));
        assert_eq!(s.status, 404);
        assert_eq!(s.code, "not_found");
        assert!(s.message.contains("owner/repo#404"));
    }

    #[test]
    fn invalid_key_maps_to_404_alongside_not_found() {
        // issue #282: invalid key, required key and malformed
        // identifier share the not-found status, never a 500.
        for text in [
            "no slash in the key at all",
            "owner/repo#not-a-number",
            "a/b/c#1",
            "",
        ] {
            let s = classify(&invalid_key(text));
            assert_eq!(s.status, 404, "{text:?}: {s:?}");
            assert_ne!(s.code, "internal", "{text:?}: {s:?}");
        }
        // The required-key variant: an absent reference still 404s.
        let s = classify(&ApiError::InvalidFormat("a required key is missing".into()));
        assert_eq!(s.status, 404);
    }

    #[test]
    fn operational_maps_to_500_and_never_overlaps_the_404s() {
        let s = classify(&operational("the trace store would not open"));
        assert_eq!(s.status, 500);
        assert_eq!(s.code, "internal");
        assert!(!is_client_side(&ApiError::Operational("fail".into())));
        assert!(is_client_side(&ApiError::NotFound("gone".into())));
        assert!(is_client_side(&ApiError::InvalidFormat("bad".into())));
    }

    #[test]
    fn parse_errors_classify_as_invalid_format() {
        let error = crate::span::ItemRef::parse("owner#1").expect_err("refused");
        let api = from_parse_error("owner#1", &error);
        let s = classify(&api);
        assert_eq!(s.status, 404, "malformed references must not 500: {s:?}");
        assert_eq!(s.code, "invalid_key");
        assert!(s.message.contains("owner#1"), "{s:?}");
        // The valid spelling classifies to no error at all.
        assert!(crate::span::ItemRef::parse("owner/repo#1").is_ok());
    }

    #[test]
    fn a_non_uuid_and_a_garbage_path_never_become_operational() {
        // The regression variants of issue #282's pitfall list.
        for text in [
            "0000-not-a-uuid",
            "workspace-slug-with-%20-space",
            "line key with spaces",
        ] {
            let error = crate::span::ItemRef::parse(text).expect_err("unparseable");
            let api = from_parse_error(text, &error);
            assert!(
                is_client_side(&api),
                "{text:?} must not classify as operational"
            );
        }
    }
}
