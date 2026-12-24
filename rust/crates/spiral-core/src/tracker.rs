//! spiral_core::tracker — the external work tracker's mapping half
//! (issue #284). A factory can name an external tracker (`linear`,
//! `jira`, …) whose states move alongside the spiral's own work-item
//! states; this module maps one of its states onto the internal
//! vocabulary ([`crate::state::ItemState`]) and builds the `tracker_event`
//! span the mapping records.
//!
//! The mapping's two sources, the explicit override first:
//!
//!   - the factory's `[tracker].states` table, `external = internal`
//!     (validated at load time against [`crate::state::ItemState`]);
//!   - the built-in defaults of a known system ([`default_state_map`]).
//!
//! A state that maps to nothing names itself unmapped: the event is
//! still recorded as a span, its `internal_state` attribute simply stays
//! absent — never silently mapped to the wrong internal state.
//!
//! The span's id rides on `(system, external_id, external_state)`, so the
//! same external fact delivered twice — the duplicate-trap redelivery —
//! writes one span, and the trace store's append-once rule makes the
//! second delivery a no-op (ADR-0001 D4).
//!
//! Pure: takes data and returns data — no I/O, no clock, no network and
//! no tracker in this crate (ADR-0001 D2): the external system is an
//! address, not a dependency.

use crate::span::{span_id, ItemRef, Span, Stage};
use crate::state::ItemState;
use serde_json::{json, Map};
use std::collections::BTreeMap;

/// The span kind one applied tracker fact lands as.
pub const TRACKER_EVENT_KIND: &str = "tracker_event";

/// The built-in state map of a known external system: the external
/// state's display name → the internal state's name, conservative (only
/// the states the pipeline can honestly speak; anything else maps to
/// nothing).
pub fn default_state_map(system: &str) -> &'static [(&'static str, &'static str)] {
    match system {
        "linear" | "jira" => &[
            ("In Progress", "building"),
            ("In Review", "verifying"),
            ("Done", "merged"),
            ("Blocked", "parked"),
        ],
        _ => &[],
    }
}

/// One external state's internal spelling — the factory's `[tracker]
/// .states` override first, then the system's built-in map. `None` is
/// unmapped: the caller records the span without `internal_state`.
pub fn map_external_state(
    system: &str,
    external: &str,
    custom: &BTreeMap<String, String>,
) -> Option<String> {
    if let Some(internal) = custom.get(external) {
        return Some(internal.clone());
    }
    default_state_map(system)
        .iter()
        .find(|(key, _)| *key == external)
        .map(|(_, internal)| (*internal).to_string())
}

/// Whether a `[tracker].states` value names an internal state — the
/// load-time check the factory validate runs. `Err` is the message.
pub fn state_map_problem(states: &BTreeMap<String, String>) -> Option<String> {
    for (external, internal) in states {
        if ItemState::parse_name(internal).is_none() {
            return Some(format!(
                "tracker.states maps {external:?} to {internal:?} — not an internal state name"
            ));
        }
    }
    None
}

/// `tracker_event` (issue #284): one external fact about the item —
/// `attrs.external_id` is the fact's identity in the external system,
/// `external_state` the state the system reports, `internal_state` the
/// mapped internal state (absent when the fact maps to nothing). The
/// span's **source is the system's name** (ADR-0001 D3: the source set
/// is open) — a trace reader can tell a linear fact from a spiral one.
pub fn tracker_event_span(
    item: &ItemRef,
    system: &str,
    external_id: &str,
    external_state: &str,
    internal_state: Option<&str>,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("external_id".into(), json!(external_id));
    attrs.insert("external_state".into(), json!(external_state));
    if let Some(internal) = internal_state {
        attrs.insert("internal_state".into(), json!(internal));
    }
    let mut span = Span::new(
        span_id(
            system,
            &format!("tracker_event:{external_id}:{external_state}"),
        ),
        ts.to_string(),
        Some(item.clone()),
        None,
        Stage::Intake,
        TRACKER_EVENT_KIND,
        system,
        factory_version,
        attrs,
    );
    // The item file's one routing habit: the span that lands in the
    // item's trace names the item as its origin ticket.
    span.origin_ticket = Some(item.to_string());
    span
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::ItemRef;
    use std::str::FromStr;

    fn item() -> ItemRef {
        ItemRef::from_str("masoudghanbarii/spiral#284").expect("parses")
    }

    #[test]
    fn the_same_external_fact_yields_the_same_span() {
        let first = tracker_event_span(
            &item(),
            "linear",
            "LIN-9",
            "In Progress",
            Some("building"),
            "t",
            "f",
        );
        let replay = tracker_event_span(
            &item(),
            "linear",
            "LIN-9",
            "In Progress",
            Some("building"),
            "t",
            "f",
        );
        assert_eq!(first.id, replay.id);
        let other =
            tracker_event_span(&item(), "linear", "LIN-9", "Done", Some("merged"), "t", "f");
        assert_ne!(first.id, other.id);
    }

    #[test]
    fn the_override_wins_over_the_builtin_map() {
        let mut custom = BTreeMap::new();
        custom.insert("Done".into(), "live".into());
        assert_eq!(
            map_external_state("linear", "Done", &custom).as_deref(),
            Some("live")
        );
        assert_eq!(
            map_external_state("linear", "In Review", &custom),
            Some("verifying".to_string())
        );
        assert_eq!(map_external_state("linear", "Cancelled", &custom), None);
    }

    #[test]
    fn an_unknown_system_maps_to_nothing_but_its_explicit_states() {
        let mut custom = BTreeMap::new();
        custom.insert("Shipped".into(), "released".into());
        assert_eq!(map_external_state("asana", "In Progress", &custom), None);
        assert_eq!(
            map_external_state("asana", "Shipped", &custom).as_deref(),
            Some("released")
        );
    }

    #[test]
    fn a_misnamed_map_value_is_a_problem() {
        let mut states = BTreeMap::new();
        states.insert("Done".into(), "done_not_a_state".into());
        assert!(state_map_problem(&states).is_some());
        states.insert("Done".into(), "merged".into());
        assert_eq!(state_map_problem(&states), None);
    }
}
