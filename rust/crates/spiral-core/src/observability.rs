//! spiral_core::observability — the pluggable observability integration
//! catalog (issue #209): the pure half of the integration layer. A catalog
//! names the observability destinations a deployment forwards its fleet's
//! state-fold transitions to; every destination is one pluggable entry —
//! a name, a kind, an enabled flag, a configuration schema and the filter
//! rules — and the fan-out edge (serve's sampler) pushes the events out.
//! No vendor logic lives here: the two shipped kinds, `webhook` and
//! `metrics`, are generic transports, and a third destination is a new
//! configuration of the same shape, not new core code.
//!
//! The catalog file sits alongside the factory definition (checked-in
//! owner data, D11) and is versioned the same way the definition is:
//! [`Catalog::version`] is an FNV-1a 64-bit digest over the sorted
//! destination entries, rendered as the first 12 lowercase hex
//! characters. Every outbound event carries that digest as its
//! `generation` — the integration-generation stamp — so a catalog change
//! re-arms emission while a re-ingested (retried) record with the same
//! identity under the same generation can never double-emit.
//!
//! Credentials never appear here or in any event: a destination names an
//! environment variable (`credential_env`), the fan-out edge reads the
//! value at push time, and the value — name or contents — never lands
//! in a span, a log or a serialized config (the secrets discipline of
//! issue #102's credential proxy and #34's health URLs).
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2).

use crate::state::ItemState;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The catalog's schema version. A file with a different stamp is an
/// error (the reader names it), so a future dialect is never misread.
pub const CATALOG_SCHEMA: u64 = 1;

/// The event payload's schema version (the `schema` field of every
/// outbound event).
pub const EVENT_SCHEMA: u64 = 1;

/// The default per-destination rate ceiling: pushes per minute (the
/// forwarding budget — observability forwarding can never consume the
/// runs budget by construction).
pub const DEFAULT_RATE_PER_MIN: u64 = 120;

/// The default per-push timeout, in seconds: one bounded attempt, no
/// retry storm — a slow destination costs exactly its timeout (the
/// prober's bounded-call rule, ADR-0001 D5).
pub const DEFAULT_TIMEOUT_SECS: u64 = 10;

/// The default sampler cadence, seconds: one fold-plus-diff pass per
/// interval — fresh enough for on-call, one store pass per dashboard
/// poll.
pub const DEFAULT_INTERVAL_SECS: u64 = 2;

/// A destination's transport kind. The two shipped kinds prove the
/// abstraction is vendor-neutral: a plain JSON-over-HTTP webhook and the
/// Prometheus-style text exposition the loopback server renders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestinationKind {
    /// POST one JSON event per transition to the configured endpoint.
    Webhook,
    /// The `GET /metrics` text exposition: delivery is the counter the
    /// server keeps, emission stays on the existing loopback interface.
    Metrics,
}

impl DestinationKind {
    /// The kind's TOML word.
    pub fn as_str(&self) -> &'static str {
        match self {
            DestinationKind::Webhook => "webhook",
            DestinationKind::Metrics => "metrics",
        }
    }
}

impl Serialize for DestinationKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for DestinationKind {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let word = String::deserialize(deserializer)?;
        match word.as_str() {
            "webhook" => Ok(DestinationKind::Webhook),
            "metrics" => Ok(DestinationKind::Metrics),
            other => Err(serde::de::Error::custom(format!(
                "unknown kind {other:?} (the shipped kinds: \"webhook\", \"metrics\")",
            ))),
        }
    }
}

/// One entry of the catalog: an observability destination. The fields
/// below are the whole configuration schema — an unknown field is a
/// parse error, so a typo'd credential setting never silently forwards
/// unauthenticated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Destination {
    /// The destination's name — stable, unique in the catalog, the key
    /// every delivery health row reports.
    pub name: String,
    /// The transport kind.
    pub kind: DestinationKind,
    /// Whether the fan-out forwards here. A disabled entry stays
    /// readable (the operator's pause switch) and its delivery health
    /// stays visible.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// `kind = "webhook"` only: the absolute http(s) URL to POST events
    /// to. The metrics kind needs no endpoint — it delivers to the
    /// process's own `/metrics` exposition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// The environment variable whose value authenticates the push
    /// (`Authorization: Bearer <value>`). The name only: the value is
    /// read by the fan-out edge, never serialised, logged or stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_env: Option<String>,
    /// The event names this destination accepts (the snake_case state
    /// words — `failed`, `parked`, `rolled_back`, …). Empty or absent
    /// means every transition.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<String>,
    /// The per-destination rate ceiling, pushes per minute
    /// ([`DEFAULT_RATE_PER_MIN`] when unset). Over the ceiling the push
    /// is dropped and counted, never queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_per_min: Option<u64>,
    /// The per-push timeout in seconds ([`DEFAULT_TIMEOUT_SECS`] when
    /// unset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

fn default_true() -> bool {
    true
}

impl Destination {
    /// Whether the destination accepts an event name. An absent filter
    /// accepts everything; the filter is exact-match.
    pub fn accepts(&self, event: &str) -> bool {
        self.events.is_empty() || self.events.iter().any(|e| e == event)
    }

    /// The effective rate ceiling.
    pub fn rate(&self) -> u64 {
        self.rate_per_min.unwrap_or(DEFAULT_RATE_PER_MIN)
    }

    /// The effective push timeout.
    pub fn timeout(&self) -> u64 {
        self.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS)
    }
}

/// The raw TOML shape of the catalog file:
///
/// ```toml
/// schema = 1
///
/// [settings]
/// interval_secs = 2
///
/// [[destination]]
/// name = "oncall-hook"
/// kind = "webhook"
/// endpoint = "https://hooks.example/spiral"
/// credential_env = "SPIRAL_OBS_ONCALL_TOKEN"
/// events = ["failed", "parked", "rolled_back"]
/// rate_per_min = 120
/// timeout_secs = 10
/// ```
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCatalog {
    schema: u64,
    #[serde(default)]
    settings: Option<RawSettings>,
    #[serde(default, rename = "destination")]
    destinations: Option<Vec<RawDestination>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSettings {
    #[serde(default)]
    interval_secs: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDestination {
    name: String,
    kind: DestinationKind,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    endpoint: Option<String>,
    #[serde(default)]
    credential_env: Option<String>,
    #[serde(default)]
    events: Vec<String>,
    #[serde(default)]
    rate_per_min: Option<u64>,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

/// The parsed catalog (issue #209): the `[settings]` table and the
/// `[[destination]]` entries, schema-stamped like every definition file.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Catalog {
    /// The file's schema stamp; [`CATALOG_SCHEMA`] today.
    #[serde(default)]
    pub schema: u64,
    /// The sampler's cadence, seconds (`[settings] interval_secs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_secs: Option<u64>,
    /// The destinations, in file order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub destinations: Vec<Destination>,
}

/// The schema-stamped, validated catalog one field at a time. A missing
/// `schema` or a dropped name is an error — a half-configured catalog
/// must never half-read.
impl Catalog {
    /// The default catalog: schema-stamped, no destinations, the
    /// default cadence.
    pub fn empty() -> Catalog {
        Catalog {
            schema: CATALOG_SCHEMA,
            interval_secs: None,
            destinations: Vec::new(),
        }
    }

    /// Parse the catalog file's text.
    pub fn parse(text: &str) -> Result<Catalog, String> {
        let raw: RawCatalog = toml::from_str(text).map_err(|e| e.to_string())?;
        if raw.schema != CATALOG_SCHEMA {
            return Err(format!(
                "schema {} is not {CATALOG_SCHEMA} (this build reads schema {CATALOG_SCHEMA})",
                raw.schema
            ));
        }
        let interval_secs = match raw.settings.as_ref().and_then(|s| s.interval_secs) {
            Some(secs) if secs < 1 => {
                return Err("settings.interval_secs is below 1 — the sampler would spin".into())
            }
            Some(secs) if secs > 3600 => return Err("settings.interval_secs is above 3600".into()),
            other => other,
        };
        let mut destinations: Vec<Destination> = raw
            .destinations
            .unwrap_or_default()
            .into_iter()
            .map(|d| Destination {
                name: d.name,
                kind: d.kind,
                enabled: d.enabled.unwrap_or(true),
                endpoint: d.endpoint,
                credential_env: d.credential_env,
                events: d.events,
                rate_per_min: d.rate_per_min,
                timeout_secs: d.timeout_secs,
            })
            .collect();
        for destination in &mut destinations {
            if destination.name.trim().is_empty() {
                return Err("destination name must be a non-empty string".into());
            }
            match destination.kind {
                DestinationKind::Webhook => {
                    let endpoint = destination
                        .endpoint
                        .as_deref()
                        .map(str::trim)
                        .filter(|e| !e.is_empty())
                        .ok_or_else(|| {
                            format!(
                                "destination {:?}: the webhook kind needs an endpoint",
                                destination.name
                            )
                        })?;
                    if !endpoint.starts_with("http://") && !endpoint.starts_with("https://") {
                        return Err(format!(
                            "destination {:?}: endpoint must be an absolute http(s) URL",
                            destination.name
                        ));
                    }
                }
                DestinationKind::Metrics => {
                    if destination.endpoint.is_some() {
                        return Err(format!(
                            "destination {:?}: the metrics kind delivers to the loopback \
                             /metrics exposition and takes no endpoint",
                            destination.name
                        ));
                    }
                }
            }
            for event in &destination.events {
                if ItemState::parse_event(event).is_none() {
                    return Err(format!(
                        "destination {:?}: event {event:?} is not a state name (snake_case, \
                         e.g. \"failed\")",
                        destination.name
                    ));
                }
            }
            if destination.rate_per_min == Some(0) {
                return Err(format!(
                    "destination {:?}: rate_per_min 0 drops every push — omit the field \
                     instead",
                    destination.name
                ));
            }
            if let Some(timeout) = destination.timeout_secs {
                if timeout == 0 || timeout > 60 {
                    return Err(format!(
                        "destination {:?}: timeout_secs is out of range 1..=60",
                        destination.name
                    ));
                }
            }
        }
        let mut names: Vec<&str> = destinations.iter().map(|d| d.name.as_str()).collect();
        names.sort_unstable();
        if names.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err("duplicate destination name in the catalog".into());
        }
        Ok(Catalog {
            schema: CATALOG_SCHEMA,
            interval_secs,
            destinations,
        })
    }

    /// The catalog's integration generation (the stamp every outbound
    /// event carries): FNV-1a 64-bit over the destinations' canonical
    /// texts sorted by name, first 12 lowercase hex characters — the
    /// same digest shape the factory definition's version uses
    /// (ADR-0001 D9), so a catalog change is visible in every event.
    pub fn version(&self) -> String {
        let mut entries: Vec<(String, String)> = self
            .destinations
            .iter()
            .map(|d| (d.name.clone(), canonical_destination(d)))
            .collect();
        entries.sort();
        crate::factory::factory_version(&entries)
    }

    /// The sampler cadence in seconds.
    pub fn interval(&self) -> u64 {
        self.interval_secs.unwrap_or(DEFAULT_INTERVAL_SECS)
    }

    /// The enabled destinations, in file order — the fan-out's set.
    pub fn enabled(&self) -> Vec<&Destination> {
        self.destinations.iter().filter(|d| d.enabled).collect()
    }

    /// One destination by name.
    pub fn destination(&self, name: &str) -> Option<&Destination> {
        self.destinations.iter().find(|d| d.name == name)
    }
}

/// A destination's canonical text for [`Catalog::version`]: the stable
/// field order and spellings — the same shape any writer produces, so
/// equal configurations hash equal.
fn canonical_destination(destination: &Destination) -> String {
    let mut text = String::new();
    text.push_str(&format!("name={}\n", destination.name));
    text.push_str(&format!("kind={}\n", destination.kind.as_str()));
    text.push_str(&format!("enabled={}\n", destination.enabled));
    text.push_str(&format!(
        "endpoint={}\n",
        destination.endpoint.as_deref().unwrap_or("")
    ));
    text.push_str(&format!(
        "credential_env={}\n",
        destination.credential_env.as_deref().unwrap_or("")
    ));
    text.push_str(&format!("events={}\n", destination.events.join(",")));
    text.push_str(&format!(
        "rate_per_min={}\n",
        destination.rate_per_min.unwrap_or(0)
    ));
    text.push_str(&format!(
        "timeout_secs={}\n",
        destination.timeout_secs.unwrap_or(0)
    ));
    text
}

/// One outbound observability event (issue #209): one state-fold
/// transition. Keyed on span identity plus the integration generation,
/// so a re-ingested (retried) record produces the same key under the
/// same generation and deduplicates to exactly one push per
/// destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedEvent {
    /// [`EVENT_SCHEMA`].
    pub schema: u64,
    /// The catalog version the event was generated under (the
    /// integration-generation stamp).
    pub generation: String,
    /// The dedup key: `<span id>|<generation>|<item>|<to>`.
    pub key: String,
    /// The work item, `owner/repo#issue`.
    pub item: String,
    /// The state before the transition (`None` = the item's first
    /// state).
    pub from: Option<ItemState>,
    /// The state after the transition.
    pub to: ItemState,
    /// The causing span's identity (16 lowercase hex).
    pub span_id: String,
    /// The causing span's timestamp (RFC 3339 UTC).
    pub ts: String,
    /// The item view's failure summary at the transition (`real_failure`,
    /// `interrupted`, `split`, …) — the on-call signal beside the state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    /// The failed step of the run behind a real failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_step: Option<String>,
    /// The item's external issue URL, when any run carried one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_url: Option<String>,
}

impl ObservedEvent {
    /// Build the event for one transition. `view` is the folded item
    /// view the pass computed (the summary fields read off it). A
    /// transition with no resulting state (none exists today) or no
    /// item ref at all is not an event.
    pub fn transition(
        generation: &str,
        transition: &crate::state::Transition,
        view: &crate::state::ItemView,
    ) -> Option<ObservedEvent> {
        let to = transition.to?;
        let item = transition.item.as_ref().or(view.item.as_ref())?;
        Some(ObservedEvent {
            schema: EVENT_SCHEMA,
            generation: generation.to_string(),
            key: format!(
                "{}|{}|{}|{}",
                transition.span_id,
                generation,
                item,
                to.event_name()
            ),
            item: item.to_string(),
            from: transition.from,
            to,
            span_id: transition.span_id.clone(),
            ts: transition.ts.clone(),
            failure_reason: view.failure_reason.clone(),
            failed_step: view.failed_step.clone(),
            issue_url: view.issue_url.clone(),
        })
    }

    /// The event's name — the snake_case word of its new state.
    pub fn event_name(&self) -> &'static str {
        self.to.event_name()
    }

    /// The webhook payload: the event itself (it holds no credential
    /// material — the struct carries the variable's name, never a
    /// value).
    pub fn payload(&self) -> Value {
        json!({
            "schema": self.schema,
            "generation": self.generation,
            "key": self.key,
            "item": self.item,
            "from": self.from.map(|s| s.event_name()),
            "to": self.event_name(),
            "span_id": self.span_id,
            "ts": self.ts,
            "failure_reason": self.failure_reason,
            "failed_step": self.failed_step,
            "issue_url": self.issue_url,
        })
    }
}

/// A Prometheus text-exposition label value, escaped: backslash, quote
/// and newline encoded, control characters hex-escaped — a destination
/// or state name carrying a quote must not break the stream.
pub fn prom_label(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// One Prometheus series of the loopback exposition: the metric name,
/// the pre-joined label string (e.g.
/// `to="failed",generation="abc"`) and the integer counter.
pub struct PromSeries {
    /// `spiral_work_item_transitions_total` and friends.
    pub name: &'static str,
    /// The label set, without braces.
    pub labels: String,
    /// The counter's value.
    pub value: u64,
}

impl PromSeries {
    /// The label string for one `name="value"` label.
    pub fn label(name: &str, value: &str) -> String {
        format!("{}=\"{}\"", name, prom_label(value))
    }
}

/// Render the series into the Prometheus text exposition (a `# HELP` /
/// `# TYPE` header pair at each metric's first appearance, series in
/// the order given).
pub fn prom_exposition(series: &[PromSeries]) -> String {
    let mut out = String::new();
    let mut seen: std::collections::BTreeSet<&'static str> = std::collections::BTreeSet::new();
    for entry in series {
        if seen.insert(entry.name) {
            out.push_str(&format!(
                "# HELP {} the loopback observability counter (issue #209)\n\
                 # TYPE {} counter\n",
                entry.name, entry.name
            ));
        }
        if entry.labels.is_empty() {
            out.push_str(&format!("{} {}\n", entry.name, entry.value));
        } else {
            out.push_str(&format!(
                "{}{{{}}} {}\n",
                entry.name, entry.labels, entry.value
            ));
        }
    }
    out
}

/// One delivery-health row (issue #209): how a destination is doing —
/// the counters the JSON API and dashboards read so a broken
/// destination never silently drops events. Pure data; the fan-out
/// edge updates it, the store persists it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestinationHealth {
    /// The destination's name.
    pub name: String,
    /// The generation this health row is current for (a catalog change
    /// restarts the counters' relevance, the counters themselves roll).
    pub generation: String,
    /// Whether the catalog currently enables the destination.
    pub enabled: bool,
    /// Successfully delivered events.
    pub sent: u64,
    /// Events the worker gave up on (a failed bounded attempt counts
    /// here — the event itself is dropped, not queued).
    pub failed: u64,
    /// Events dropped because the destination's bounded queue was full
    /// (the backpressure valve: the fold never stalls, the drop is
    /// counted).
    pub dropped: u64,
    /// Events skipped over the rate ceiling.
    pub rate_limited: u64,
    /// The last delivery attempt's timestamp (RFC 3339 UTC), when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt_ts: Option<String>,
    /// The last successful delivery's timestamp, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_ts: Option<String>,
    /// The last error's message — transport words, never credential
    /// material — truncated to a bounded length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// The consecutive failures of the newest attempt streak.
    #[serde(default)]
    pub consecutive_failures: u64,
}

/// The JSON API's and the dashboard's integrations payload schema
/// ([`IntegrationsView`]).
pub const INTEGRATIONS_SCHEMA: u64 = 1;

/// One row of the integrations view (issue #209): a destination's
/// configuration (as the catalog carries it — the credential's
/// environment-variable NAME, never a value) merged with the fan-out's
/// delivery health. A row the first pass has not touched yet carries
/// the zeroed counters; a row the live catalog no longer carries (the
/// file's stale view) keeps its counters with [`Self::stale`] set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrationsRow {
    /// The destination's name (the health rows' key).
    pub name: String,
    /// The transport kind (`webhook`, `metrics`); empty on a stale row
    /// whose defining generation is no longer resolvable.
    pub kind: String,
    /// Whether the destination is enabled (the pause switch).
    pub enabled: bool,
    /// The webhook endpoint, when the row's configuration is known.
    pub endpoint: Option<String>,
    /// The credential's environment-variable NAME, when known.
    pub credential_env: Option<String>,
    /// The event-name filter (empty = every transition).
    pub events: Vec<String>,
    /// The effective rate ceiling (pushes per minute), when known.
    pub rate_per_min: Option<u64>,
    /// The effective per-push timeout (seconds), when known.
    pub timeout_secs: Option<u64>,
    /// Successfully delivered events.
    pub sent: u64,
    /// Failed bounded attempts (the event dropped, not queued).
    pub failed: u64,
    /// Queue-full drops (the backpressure valve's count).
    pub dropped: u64,
    /// Rate-ceiling drops.
    pub rate_limited: u64,
    /// The newest attempt streak's consecutive failures.
    pub consecutive_failures: u64,
    /// The last attempt's timestamp, when any.
    pub last_attempt_ts: Option<String>,
    /// The last success's timestamp, when any.
    pub last_success_ts: Option<String>,
    /// The last error's transport words, when any.
    pub last_error: Option<String>,
    /// True when the persisted health carries this row but no live
    /// catalog does (a previous generation's leftover).
    pub stale: bool,
}

/// `GET /api/integrations`' payload and the dashboard's integrations
/// view (issue #209): the resolved catalog plus the fan-out's
/// delivery health, merged per destination. `configured` distinguishes
/// the no-catalog posture from the broken one — `error` carries the
/// parse failure's words (never credential material) and both leave
/// `catalog` null. The stale view (a health file without a resolvable
/// catalog) rides the same shape with `stale` rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrationsView {
    /// [`INTEGRATIONS_SCHEMA`].
    pub schema: u64,
    /// Whether any catalog resolves at all (`false`: unconfigured or
    /// unresolvable-by-absence; `true` also for the broken case).
    pub configured: bool,
    /// The broken catalog's parse error, when configured-but-broken.
    pub error: Option<String>,
    /// The parsed live catalog, when configured and valid.
    pub catalog: Option<Catalog>,
    /// The live catalog's version, or the stale health file's.
    pub generation: Option<String>,
    /// One row per destination, catalog file order (stale rows after,
    /// in file order).
    pub destinations: Vec<IntegrationsRow>,
    /// The health file's pass timestamp, when a pass has ever run.
    pub updated_ts: Option<String>,
    /// The work-item transitions by event name, accumulated over the
    /// snapshots' lifetime (the `/metrics` `transitions_total`
    /// family).
    pub transitions: std::collections::BTreeMap<String, u64>,
}

impl Default for IntegrationsView {
    fn default() -> Self {
        Self {
            schema: INTEGRATIONS_SCHEMA,
            configured: false,
            error: None,
            catalog: None,
            generation: None,
            destinations: Vec::new(),
            updated_ts: None,
            transitions: std::collections::BTreeMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rejects_missing_schema() {
        let error = Catalog::parse("[[destination]]\nname=\"a\"\nkind=\"webhook\"\n")
            .expect_err("missing schema must fail");
        assert!(
            error.contains("missing field") && error.contains("schema"),
            "{error}"
        );
    }

    #[test]
    fn parse_rejects_wrong_schema_and_unknown_kind() {
        assert!(Catalog::parse("schema = 99\n").is_err());
        let error = Catalog::parse(
            "schema = 1\n[[destination]]\nname=\"a\"\nkind=\"splunk\"\nendpoint=\"http://x\"\n",
        )
        .expect_err("unknown kind must fail");
        assert!(error.contains("splunk"), "{error}");
        assert!(error.contains("webhook"), "{error}");
    }

    #[test]
    fn parse_rejects_unknown_fields() {
        let text = "schema = 1\n[[destination]]\nname=\"a\"\nkind=\"metrics\"\nsecrets=\"x\"\n";
        assert!(
            Catalog::parse(text).is_err(),
            "a typo'd field must fail loud"
        );
    }

    #[test]
    fn parse_rejects_endpointless_webhook_and_endpoints_metrics() {
        assert!(
            Catalog::parse("schema = 1\n[[destination]]\nname=\"a\"\nkind=\"webhook\"\n").is_err()
        );
        let text = "schema = 1\n[[destination]]\nname=\"m\"\nkind=\"metrics\"\n\
                    endpoint=\"http://x\"\n";
        assert!(Catalog::parse(text).is_err());
    }

    #[test]
    fn parse_rejects_bad_interval_duplicate_names_and_zero_rates() {
        assert!(Catalog::parse("schema = 1\n[settings]\ninterval_secs = 0\n").is_err());
        let dup = "schema = 1\n[[destination]]\nname=\"a\"\nkind=\"metrics\"\n\
                   [[destination]]\nname=\"a\"\nkind=\"metrics\"\n";
        assert!(Catalog::parse(dup).is_err());
        let zero = "schema = 1\n[[destination]]\nname=\"a\"\nkind=\"metrics\"\nrate_per_min=0\n";
        assert!(Catalog::parse(zero).is_err());
    }

    #[test]
    fn version_changes_when_a_destination_changes_and_is_stable() {
        let catalog =
            Catalog::parse("schema = 1\n[[destination]]\nname=\"a\"\nkind=\"metrics\"\n").unwrap();
        let other = Catalog::parse(
            "schema = 1\n[[destination]]\nname=\"a\"\nkind=\"metrics\"\nenabled=false\n",
        )
        .unwrap();
        assert_ne!(catalog.version(), other.version());
        assert_eq!(catalog.version(), catalog.version());
        assert_eq!(Catalog::empty().version(), Catalog::empty().version());
    }

    #[test]
    fn filter_and_defaults_read_off_the_entry() {
        let catalog = Catalog::parse(
            "schema = 1\n[[destination]]\nname=\"a\"\nkind=\"metrics\"\nevents=[\"failed\"]\n",
        )
        .unwrap();
        let entry = catalog.destination("a").unwrap();
        assert!(entry.accepts("failed"));
        assert!(!entry.accepts("parked"));
        assert_eq!(entry.rate(), DEFAULT_RATE_PER_MIN);
        assert_eq!(entry.timeout(), DEFAULT_TIMEOUT_SECS);
        assert_eq!(catalog.enabled().len(), 1);
        assert!(catalog.destination("a").unwrap().enabled);
    }

    #[test]
    fn exposition_escapes_labels_and_headers_once_per_metric() {
        let series = vec![
            PromSeries {
                name: "spiral_observability_delivery_total",
                labels: PromSeries::label("destination", "on\"call"),
                value: 3,
            },
            PromSeries {
                name: "spiral_observability_delivery_total",
                labels: PromSeries::label("destination", "other"),
                value: 1,
            },
        ];
        let text = prom_exposition(&series);
        assert!(text.contains("destination=\"on\\\"call\""));
        assert_eq!(
            text.matches("# TYPE spiral_observability_delivery_total counter")
                .count(),
            1
        );
        assert!(text.ends_with("\n"));
    }
}
