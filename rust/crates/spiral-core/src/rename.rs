//! spiral_core::rename - the operator's work-item rename (issue #1595,
//! ADR-0001 D2). An operator renames a work item: the rename is an
//! append-only `title_renamed` span on the item's trace, carrying the
//! new title, the previous one (when the trace held one) and the actor
//! kind that performed it. The pure half:
//!
//!   - [`Actor`], who performs a rename: the item's owner (the human
//!     driving the desktop app or the CLI) or the bot (an automation
//!     or an agent acting on the owner's behalf) - a rename body must
//!     name one, and an unsupported actor is refused, never guessed;
//!   - [`clean_title`], the title validation: trimmed, non-blank and at
//!     most [`MAX_TITLE_CHARS`] characters - the same cap the trace
//!     spans hold other operator words under;
//!   - [`rename_span`], the span builder for the append: one new span
//!     linked to the same work item, never a rewrite of the item's
//!     history (the store is append-only).
//!
//! Pure: takes data and returns data - no I/O, no clock, no spawning
//! (ADR-0001 D2). The optimistic-locking revision check and the row
//! lock are the server's edge concern (`spiral-cli::serve` owns them);
//! the core only sees the spans.

use crate::lifecycle::iso;
use crate::span::{span_id, ItemRef, Span, Stage};

/// The span kind the server appends on a successful rename (issue
/// #1595). The kind is open (ADR-0001 D4); the state fold maps it: the
/// newest rename's title and revision ride the view, every earlier
/// span of the item's history stays readable in place.
pub const TITLE_RENAMED_KIND: &str = "title_renamed";

/// The `attrs` key carrying the new title (issue #1595).
pub const TITLE_ATTR: &str = "title";

/// The `attrs` key carrying the previous title, when the trace held one.
pub const PREVIOUS_TITLE_ATTR: &str = "previous_title";

/// The `attrs` key carrying the actor kind that performed the rename
/// (issue #1595): [`ACTOR_OWNER`] or [`ACTOR_BOT`].
pub const ACTOR_ATTR: &str = "actor";

/// The `attrs` key carrying the operator identity (issue #1595), the
/// same key the manual-run span reads.
pub const OPERATOR_ATTR: &str = "operator";

/// The `attrs` key carrying the optional reason note (issue #1595).
pub const NOTE_ATTR: &str = "note";

/// The owner actor kind (issue #1595): the human driving the app.
pub const ACTOR_OWNER: &str = "owner";

/// The bot actor kind (issue #1595): an automation or agent acting on
/// the owner's behalf.
pub const ACTOR_BOT: &str = "bot";

/// The longest title a rename accepts (issue #1595), in characters -
/// the same cap the trace spans hold other operator words under.
pub const MAX_TITLE_CHARS: usize = 200;

/// Who performs a rename (issue #1595). The rename body must name one:
/// a rename with no actor, or an actor outside these two spellings, is
/// refused at the API edge with the actor's error code - never guessed
/// into a default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Actor {
    /// The item's owner - the human driving the desktop app or the CLI.
    Owner,
    /// An automation or agent acting on the owner's behalf.
    Bot,
}

impl Actor {
    /// The spelling the wire and the span attrs use.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Actor::Owner => ACTOR_OWNER,
            Actor::Bot => ACTOR_BOT,
        }
    }

    /// Parse the body's `actor` field: exactly the two spellings above,
    /// trimmed. Anything else (missing, blank, other words) is `None` -
    /// the caller refuses it, never defaults.
    #[must_use]
    pub fn parse(text: &str) -> Option<Actor> {
        match text.trim() {
            ACTOR_OWNER => Some(Actor::Owner),
            ACTOR_BOT => Some(Actor::Bot),
            _ => None,
        }
    }
}

/// The rename's title, validated (issue #1595): trimmed, non-blank and
/// at most [`MAX_TITLE_CHARS`] characters. `None` for a blank or
/// oversized title - the caller refuses it with the title's error code.
#[must_use]
pub fn clean_title(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let title = trimmed
        .chars()
        .take(MAX_TITLE_CHARS + 1)
        .collect::<String>();
    if title.chars().count() > MAX_TITLE_CHARS {
        return None;
    }
    Some(trimmed.to_string())
}

/// The optional reason note of a rename (issue #1595): trimmed, kept
/// when non-empty, capped at 200 characters. `None` when the body
/// carried no usable note.
#[must_use]
pub fn clean_note(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(200).collect::<String>())
}

/// The `title_renamed` span of a written rename (issue #1595): one per
/// rename, attrs carrying the new title, the previous one (when the
/// trace held one), the actor kind and the operator identity, and the
/// optional reason note.
#[must_use]
pub fn rename_span(
    item: &ItemRef,
    title: &str,
    previous: Option<&str>,
    actor: Actor,
    operator: &str,
    note: Option<&str>,
    ts: f64,
) -> Span {
    let mut attrs = serde_json::Map::new();
    attrs.insert(TITLE_ATTR.into(), serde_json::json!(title));
    if let Some(previous) = previous {
        attrs.insert(PREVIOUS_TITLE_ATTR.into(), serde_json::json!(previous));
    }
    attrs.insert(ACTOR_ATTR.into(), serde_json::json!(actor.word()));
    let operator = operator.trim();
    let operator = if operator.is_empty() {
        crate::force_start::DEFAULT_OPERATOR
    } else {
        operator
    };
    attrs.insert(
        OPERATOR_ATTR.into(),
        serde_json::json!(operator.chars().take(200).collect::<String>()),
    );
    if let Some(note) = note.map(str::trim).filter(|note| !note.is_empty()) {
        attrs.insert(
            NOTE_ATTR.into(),
            serde_json::json!(note.chars().take(200).collect::<String>()),
        );
    }
    Span::new(
        span_id("spiral", &format!("rename:{item}:{ts}")),
        iso(Some(ts)).unwrap_or_else(|| ts.to_string()),
        Some(item.clone()),
        None,
        Stage::Run,
        TITLE_RENAMED_KIND,
        "spiral",
        "unknown",
        attrs,
    )
}

/// Span kinds stamped by the alias routes (issue #1673). `alias_set` rides
/// on a written alias (attrs carry the new alias and the previous one);
/// `alias_cleared` rides on removing one. Both are pure display history:
/// `state::fold` has no arm for them, so a rollback or a state-fold replay
/// never touches the alias table they describe.
pub const ALIAS_SET_KIND: &str = "alias_set";
pub const ALIAS_CLEARED_KIND: &str = "alias_cleared";

/// The `alias_set` span of a written edit (issue #1673): one per change,
/// attrs carrying the new alias and the previous one (when there was one).
#[must_use]
pub fn alias_span(item: &ItemRef, alias: &str, previous: Option<&str>, now: f64) -> Span {
    let mut attrs = serde_json::Map::new();
    attrs.insert("alias".into(), serde_json::json!(alias));
    if let Some(previous) = previous {
        attrs.insert("previous".into(), serde_json::json!(previous));
    }
    Span::new(
        span_id("spiral", &format!("alias_set:{}:{}", item, now)),
        iso(Some(now)).unwrap_or_else(|| now.to_string()),
        Some(item.clone()),
        None,
        Stage::Run,
        ALIAS_SET_KIND,
        "spiral",
        "unknown",
        attrs,
    )
}

/// The `alias_cleared` span of a removal (issue #1673): attrs carry the
/// alias that was removed.
#[must_use]
pub fn alias_cleared_span(item: &ItemRef, alias: &str, now: f64) -> Span {
    let mut attrs = serde_json::Map::new();
    attrs.insert("alias".into(), serde_json::json!(alias));
    Span::new(
        span_id("spiral", &format!("alias_cleared:{}:{}", item, now)),
        iso(Some(now)).unwrap_or_else(|| now.to_string()),
        Some(item.clone()),
        None,
        Stage::Run,
        ALIAS_CLEARED_KIND,
        "spiral",
        "unknown",
        attrs,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item() -> ItemRef {
        ItemRef::parse("masoudghanbarii/spiral#1595").unwrap()
    }

    #[test]
    fn the_two_actors_parse_and_their_words_round_trip() {
        assert_eq!(Actor::parse("owner"), Some(Actor::Owner));
        assert_eq!(Actor::parse("bot"), Some(Actor::Bot));
        // Whitespace around the word does not change the answer.
        assert_eq!(Actor::parse(" owner "), Some(Actor::Owner));
        assert_eq!(Actor::parse(" bot"), Some(Actor::Bot));
        assert_eq!(Actor::Owner.word(), "owner");
        assert_eq!(Actor::Bot.word(), "bot");
    }

    #[test]
    fn an_unsupported_actor_is_refused_not_guessed() {
        assert_eq!(Actor::parse(""), None);
        assert_eq!(Actor::parse("  "), None);
        assert_eq!(Actor::parse("human"), None);
        assert_eq!(Actor::parse("Owner"), None);
        assert_eq!(Actor::parse("agent"), None);
    }

    #[test]
    fn a_title_is_trimmed_nonblank_and_capped() {
        assert_eq!(clean_title("  new title  ").as_deref(), Some("new title"));
        assert_eq!(clean_title(""), None);
        assert_eq!(clean_title("   "), None);
        // Exactly the cap is fine; one over is refused whole.
        let exactly = "a".repeat(MAX_TITLE_CHARS);
        assert_eq!(
            clean_title(&exactly).map(|t| t.len()),
            Some(MAX_TITLE_CHARS)
        );
        let over = "a".repeat(MAX_TITLE_CHARS + 1);
        assert_eq!(clean_title(&over), None);
    }

    #[test]
    fn a_note_is_trimmed_capped_and_optional() {
        assert_eq!(clean_note("  because  ").as_deref(), Some("because"));
        assert_eq!(clean_note(""), None);
        assert_eq!(clean_note("   "), None);
        let long = clean_note(&"n".repeat(300));
        assert_eq!(long.map(|t| t.chars().count()), Some(200));
    }

    #[test]
    fn the_span_carries_the_new_previous_actor_operator_and_note() {
        let span = rename_span(
            &item(),
            "new title",
            Some("old title"),
            Actor::Bot,
            "  some-operator  ",
            Some("a reason"),
            1_734_000_000.0,
        );
        assert_eq!(span.kind, TITLE_RENAMED_KIND);
        assert_eq!(
            span.id,
            span_id("spiral", &format!("rename:{}:{}", item(), 1_734_000_000.0))
        );
        assert_eq!(span.item, Some(item()));
        assert_eq!(span.attrs["title"], serde_json::json!("new title"));
        assert_eq!(span.attrs["previous_title"], serde_json::json!("old title"));
        assert_eq!(span.attrs["actor"], serde_json::json!("bot"));
        // The operator is trimmed, the note capped at 200.
        assert_eq!(span.attrs["operator"], serde_json::json!("some-operator"));
        assert_eq!(span.attrs["note"], serde_json::json!("a reason"));
    }

    #[test]
    fn no_previous_title_keeps_the_attr_off_the_span() {
        let span = rename_span(&item(), "t", None, Actor::Owner, "", None, 0.0);
        assert!(span.attrs.get(PREVIOUS_TITLE_ATTR).is_none());
        assert!(span.attrs.get(NOTE_ATTR).is_none());
        // An empty operator falls back to the default spelling.
        assert_eq!(span.attrs[OPERATOR_ATTR], serde_json::json!("operator"));
    }
}
