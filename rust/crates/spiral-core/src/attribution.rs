//! spiral_core::attribution — intake source attribution (issue #106).
//!
//! Every work item carries two independently tracked answers: *where did
//! the work come from* (the automation or intake channel that delivered
//! it) and *who or what created it* (the event's author or trigger).
//! They are separate fields on purpose: the creator of a work item is a
//! person or a process, while the origin ticket is the event or issue
//! that brought it in — conflating them loses one of the two answers.
//!
//! The classification key is `source_identity`, a stable immutable
//! identity (a GitHub sender's numeric id, spelt `github-<kind>-<id>`),
//! never a display name: renaming an automation changes only
//! `source_label`, captured at ingestion time, so historical items keep
//! classifying under the stable identity (the rename regression test of
//! issue #106).
//!
//! Pure: takes data and returns data — no I/O, no clock (ADR-0001 D2).

use crate::intake::WebhookEvent;
use crate::span::{ItemRef, Span};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The `source_identity` the backward migration backfills when a span
/// predates attribution (issue #106): queries against historical data
/// bucket it the same way the JSON API answers.
pub const SOURCE_UNKNOWN: &str = "unknown";

/// The identity prefix of attributions derived from a GitHub sender, as
/// `github-<kind>-<id>` (`github-user-…`, `github-bot-…`).
pub const GITHUB_IDENTITY_PREFIX: &str = "github-";

/// Intake source attribution of one event, one record or one derived
/// span (issue #106): all four parts optional, because a record may
/// carry none of them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attribution {
    /// The stable, immutable identity of the automation or intake
    /// channel that produced the work item. Never a display name: this
    /// is the key every source classification reads.
    pub source_identity: Option<String>,
    /// The source's display name as it was at ingestion time — for
    /// humans, mutable, never the classification key.
    pub source_label: Option<String>,
    /// Who or what created the work item (the event's author or
    /// trigger): a login the way the event carried it. Independent of
    /// `source_identity`.
    pub creator_identity: Option<String>,
    /// The originating event or issue, canonical `owner/repo#issue`.
    /// Independent of `creator_identity`.
    pub origin_ticket: Option<String>,
}

impl Attribution {
    /// Write the attribution onto a span: four optional fields on the
    /// span schema (issue #106). Unset parts leave the span's fields
    /// untouched, so attribution never erases what a record carried.
    pub fn apply_to(&self, span: &mut Span) {
        if let Some(identity) = &self.source_identity {
            span.source_identity = Some(identity.clone());
        }
        if let Some(label) = &self.source_label {
            span.source_label = Some(label.clone());
        }
        if let Some(creator) = &self.creator_identity {
            span.creator_identity = Some(creator.clone());
        }
        if let Some(ticket) = &self.origin_ticket {
            span.origin_ticket = Some(ticket.clone());
        }
    }

    /// True when the attribution carries nothing at all.
    pub fn is_empty(&self) -> bool {
        self.source_identity.is_none()
            && self.source_label.is_none()
            && self.creator_identity.is_none()
            && self.origin_ticket.is_none()
    }

    /// True when every field is settled.
    pub fn is_complete(&self) -> bool {
        self.source_identity.is_some()
            && self.source_label.is_some()
            && self.creator_identity.is_some()
            && self.origin_ticket.is_some()
    }
}

/// One item's attribution out of all its spans (issue #106): the first
/// value of each field in the store's slice order — the intake-time
/// spellings the item was created under. Later spans (re-queued jobs, a
/// renamed automation) write their own spans; the classification key of
/// the item stays the first `source_identity` it was seen under, and
/// renaming the automation changes only later spans' `source_label`.
pub fn first_in(spans: &[Span]) -> Attribution {
    let mut found = Attribution::default();
    for span in spans {
        if found.is_complete() {
            break;
        }
        if found.source_identity.is_none() {
            found.source_identity = span.source_identity.clone();
        }
        if found.source_label.is_none() {
            found.source_label = span.source_label.clone();
        }
        if found.creator_identity.is_none() {
            found.creator_identity = span.creator_identity.clone();
        }
        if found.origin_ticket.is_none() {
            found.origin_ticket = span.origin_ticket.clone();
        }
    }
    found
}

/// The stable `github-<kind>-<id>` identity of a sender's numeric id
/// and kind: `Some` only with an id. The kind is the lowercased
/// `sender.type` (`User`, `Bot`, …) — it distinguishes a human filing
/// an issue from an automated trigger; the numeric id is what survives
/// a rename. A login alone yields no identity: keying a stable identity
/// on a display name is the pitfall this design exists to prevent
/// (issue #106).
pub fn github_identity(id: Option<u64>, kind: Option<&str>) -> Option<String> {
    let id = id?;
    let kind = kind
        .map(str::trim)
        .filter(|kind| !kind.is_empty())
        .map(|kind| kind.to_ascii_lowercase())
        .unwrap_or_else(|| "user".to_string());
    Some(format!("{GITHUB_IDENTITY_PREFIX}{kind}-{id}"))
}

/// Attribution of one webhook event (issue #106): the sender is the
/// source (stable `github-<kind>-<id>` identity, mutable login as the
/// label), the issue's or comment's author is the creator, and the
/// event's work item is the origin ticket.
pub fn from_webhook(event: &WebhookEvent) -> Attribution {
    let parts = sender_parts_from(event.body.as_ref().and_then(Value::as_object));
    Attribution {
        origin_ticket: event.item().map(|item| item.to_string()),
        ..parts
    }
}

/// Attribution of one queued job (issue #106): the job's webhook payload
/// is the body; the job's own work item is the origin ticket. A payload
/// that is not a JSON object (none is expected — a queued job always
/// carries one) degrades to an origin-only attribution.
pub fn from_job(job_item: &ItemRef, payload: Option<&Value>) -> Attribution {
    Attribution {
        origin_ticket: Some(job_item.to_string()),
        ..sender_parts_from(payload.and_then(Value::as_object))
    }
}

/// Attribution of one daemon record (issue #106): the log line or ledger
/// row's `sender` fields name the trigger, the `issue`/`comment` `user`
/// names the author, and the routed item is the origin ticket. Keys the
/// daemon does not spell degrade to `None` — attribution is optional,
/// never an error.
pub fn from_record(obj: &Map<String, Value>, item: Option<&ItemRef>) -> Attribution {
    Attribution {
        origin_ticket: item.map(|item| item.to_string()),
        ..sender_parts_from(Some(obj))
    }
}

/// The sender/author parts of one webhook payload or daemon record, as
/// the shared `Attribution` head (`origin_ticket` is the caller's: the
/// origin of a work item is the routed item, whatever shape named it).
///
/// The `sender` key may be
///
///   - an object — `{login, id, type}` (the GitHub webhook shape), or
///   - a string — a bare login (the daemon's log-line shape), with
///     `sender_id` / `sender_type` keys beside it when the daemon
///     carried them, or absent.
///
/// The creator is the author of the event's content — `issue.user.login`
/// for issue events, `comment.user.login` for comments, `user.login`
/// otherwise — falling back to the sender itself.
fn sender_parts_from(body: Option<&Map<String, Value>>) -> Attribution {
    let Some(obj) = body else {
        return Attribution::default();
    };
    let Some(sender) = obj.get("sender") else {
        // No `sender` key at all: fields the daemon may spell directly
        // (`sender_id`, `sender_type`) or not at all — `None` either way
        // when none of it is present (issue #106: attribution is best
        // effort, a legacy record stays exactly as unattributed).
        let id = obj.get("sender_id").and_then(as_u64);
        let kind = non_empty_str(obj, "sender_type");
        if id.is_none() {
            return Attribution::default();
        }
        return Attribution {
            source_identity: github_identity(id, kind.as_deref()),
            ..Attribution::default()
        };
    };
    let (login, id, kind) = match sender {
        Value::Object(sender) => (
            non_empty_str(sender, "login"),
            sender.get("id").and_then(as_u64),
            non_empty_str(sender, "type"),
        ),
        Value::String(login) => (
            non_empty_login(login),
            obj.get("sender_id").and_then(as_u64),
            non_empty_str(obj, "sender_type"),
        ),
        _ => (None, None, None),
    };
    let login = login.or_else(|| non_empty_str(obj, "sender_login"));
    if login.is_none() && id.is_none() {
        return Attribution::default();
    }
    Attribution {
        source_identity: github_identity(id, kind.as_deref()),
        source_label: login.clone(),
        creator_identity: author_of(obj)
            .or_else(|| non_empty_str(obj, "author_login"))
            .or(non_empty_str(obj, "author"))
            .or(login),
        origin_ticket: None,
    }
}

/// The content author of one event body, as this codebase reads it: the
/// `issue.user.login` of an issue event, the `comment.user.login` of a
/// comment, the `user.login` otherwise — the first that is present wins.
fn author_of(obj: &Map<String, Value>) -> Option<String> {
    for path in ["issue", "comment", "user"] {
        if let Some(Value::Object(nested)) = obj.get(path) {
            if let Some(login) = login_of(nested) {
                return Some(login);
            }
        }
    }
    None
}

/// The `login` of one GitHub user shape: the object's own `login` key, or
/// a nested `user` object carrying it — `{login: …}` and `{user: {login:
/// …}}` are the two spellings the payloads and records use.
fn login_of(obj: &Map<String, Value>) -> Option<String> {
    if let Some(login) = non_empty_str(obj, "login") {
        return Some(login);
    }
    match obj.get("user") {
        Some(Value::Object(user)) => non_empty_str(user, "login"),
        _ => None,
    }
}

fn non_empty_str(obj: &Map<String, Value>, key: &str) -> Option<String> {
    match obj.get(key) {
        Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
        _ => None,
    }
}

/// A bare-login string a record may spell `sender` as: trimmed to its
/// first line, non-empty.
fn non_empty_login(login: &str) -> Option<String> {
    let login = login.trim().lines().next().unwrap_or_default().trim();
    (!login.is_empty()).then_some(login.to_string())
}

/// `as_u64` of a JSON number or numeric string (the daemon's usual
/// double spelling; a non-numeric string has no id to key on).
fn as_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::{span_id, Stage};

    fn item() -> ItemRef {
        ItemRef::parse("masoudghanbarii/spiral#106").expect("item")
    }

    /// A span with the attribution applied carries the four fields; a
    /// `None` part never overwrites what the span already held.
    #[test]
    fn apply_to_sets_fields_and_never_erasess() {
        let mut span = Span::new(
            span_id("test", "a"),
            "2026-12-13T00:00:00Z".into(),
            Some(item()),
            None,
            Stage::Intake,
            "queued",
            "spiral",
            "test",
            Map::new(),
        );
        span.creator_identity = Some("kept".to_string());
        Attribution {
            source_identity: Some("github-bot-42".into()),
            source_label: Some("old-name".into()),
            creator_identity: None,
            origin_ticket: Some("masoudghanbarii/spiral#106".into()),
        }
        .apply_to(&mut span);
        assert_eq!(span.source_identity.as_deref(), Some("github-bot-42"));
        assert_eq!(span.source_label.as_deref(), Some("old-name"));
        assert_eq!(
            span.creator_identity.as_deref(),
            Some("kept"),
            "None part must not overwrite"
        );
        assert_eq!(
            span.origin_ticket.as_deref(),
            Some("masoudghanbarii/spiral#106")
        );
    }

    /// The stable identity keys on the numeric id with the lowercased
    /// kind (`github-<kind>-<id>`); a login alone yields none.
    #[test]
    fn github_identity_keys_on_the_numeric_id() {
        assert_eq!(
            github_identity(Some(119741), Some("Bot")).as_deref(),
            Some("github-bot-119741")
        );
        assert_eq!(
            github_identity(Some(50294), None).as_deref(),
            Some("github-user-50294")
        );
        assert_eq!(github_identity(None, Some("Bot")), None);
    }

    /// A span's attribution out of all its spans: the first-carried
    /// spellings (issue #106). Renaming the automation later changes the
    /// later spans' `source_label`, never the identity a historical
    /// query classifies the item under, and never the intake-time label
    /// the item's view answers with.
    #[test]
    fn first_in_keeps_the_intake_time_identity_and_label() {
        let old = span_with("github-bot-42", Some("old-name"));
        let new = span_with("github-bot-42", Some("new-name"));
        assert_eq!(new.source_identity.clone(), old.source_identity.clone());
        assert_ne!(
            new.source_label.as_deref(),
            old.source_label.as_deref(),
            "the display name is mutable by design"
        );
        let found = first_in(&[old, new]);
        assert_eq!(found.source_identity.as_deref(), Some("github-bot-42"));
        assert_eq!(
            found.source_label.as_deref(),
            Some("old-name"),
            "the item's label stays the intake-time spelling"
        );
    }

    /// A record attributes sender, creator and origin independently
    /// (issue #106's creator-vs-origin regression): recording a different
    /// creator never moves `origin_ticket`, and a different origin never
    /// moves `creator_identity` — the two fields answer two different
    /// questions and are stored under two different keys.
    #[test]
    fn creator_and_origin_are_stored_independently() {
        let mut fields = record_with(
            r#"{"sender":{"login":"automation-bot","id":7,"type":"Bot"},"issue":{"user":{"login":"alice"}}}"#,
        );
        fields.creator_identity = Some("alice".to_string());
        assert_eq!(fields.creator_identity.as_deref(), Some("alice"));
        assert_eq!(
            fields.origin_ticket.as_deref(),
            Some("masoudghanbarii/spiral#106")
        );
        assert_eq!(fields.source_identity.as_deref(), Some("github-bot-7"));

        // A different creator (the comment's author, say) and the same
        // origin: the origin must not move.
        let changed_creator = record_with(
            r#"{"sender":{"login":"automation-bot","id":7,"type":"Bot"},"comment":{"user":{"login":"bob"}}}"#,
        );
        assert_eq!(changed_creator.creator_identity.as_deref(), Some("bob"));
        assert_eq!(
            changed_creator.origin_ticket.as_deref(),
            fields.origin_ticket.as_deref(),
            "changing the creator does not move the origin"
        );
        assert_eq!(
            changed_creator.source_identity, fields.source_identity,
            "the identity keys on the sender id, not the author"
        );
    }

    /// A record with no sender spells and no author — the daemon's
    /// legacy shape — stays unattributed (issue #106: graceful legacy
    /// spans, no invented identities): no identity, no label, no
    /// creator; the routed item stays the origin ticket.
    #[test]
    fn a_record_without_sender_stays_unattributed() {
        let none = record_with(r#"{"repo":"o/r","issue":1}"#);
        assert_eq!(none.source_identity, None);
        assert_eq!(none.source_label, None);
        assert_eq!(none.creator_identity, None);
        assert_eq!(
            none.origin_ticket.as_deref(),
            Some("masoudghanbarii/spiral#106")
        );
        let bare = record_with(r#"{"sender":"legacy-name"}"#);
        assert_eq!(bare.source_identity, None, "no id is no identity");
        assert_eq!(bare.source_label.as_deref(), Some("legacy-name"));
        assert_eq!(
            bare.creator_identity.as_deref(),
            Some("legacy-name"),
            "the sender is the creator when nothing else names one"
        );
    }

    /// A queued job attributes from its webhook payload, with the job's
    /// own item as the origin ticket (issue #106).
    #[test]
    fn a_job_attributes_from_its_payload() {
        let payload: Value = serde_json::from_str(
            r#"{"action":"opened","sender":{"login":"old-name","id":42,"type":"Bot"},"issue":{"user":{"login":"alice"}}}"#,
        )
        .unwrap();
        let found = from_job(&item(), Some(&payload));
        assert_eq!(found.source_identity.as_deref(), Some("github-bot-42"));
        assert_eq!(found.source_label.as_deref(), Some("old-name"));
        assert_eq!(found.creator_identity.as_deref(), Some("alice"));
        assert_eq!(
            found.origin_ticket.as_deref(),
            Some("masoudghanbarii/spiral#106")
        );
    }

    /// A span with only some of the four fields: `first_in` reads the
    /// fields that exist and leaves the unset ones unset — a partially
    /// attributed history never invents values (issue #106).
    #[test]
    fn first_in_reads_fields_independently() {
        let mut only_label = Span::new(
            span_id("test", "b"),
            "2026-12-13T00:00:01Z".into(),
            None,
            None,
            Stage::Intake,
            "stream_open",
            "spiral",
            "test",
            Map::new(),
        );
        only_label.source_label = Some("label-only".into());
        let found = first_in(&[only_label]);
        assert_eq!(found.source_label.as_deref(), Some("label-only"));
        assert_eq!(found.source_identity, None);
    }

    /// A span carrying one `source_identity` + `source_label`, nothing else.
    fn span_with(identity: &str, label: Option<&str>) -> Span {
        let mut span = Span::new(
            span_id("test", "a"),
            "2026-12-13T00:00:00Z".into(),
            Some(item()),
            None,
            Stage::Intake,
            "queued",
            "spiral",
            "test",
            Map::new(),
        );
        span.source_identity = Some(identity.to_string());
        span.source_label = label.map(str::to_string);
        span
    }

    /// `from_record` over an inline JSON object, routed to the #106 item.
    fn record_with(body: &str) -> Attribution {
        let value: Value = serde_json::from_str(body).expect("test body parses");
        from_record(value.as_object().expect("object"), Some(&item()))
    }
}
