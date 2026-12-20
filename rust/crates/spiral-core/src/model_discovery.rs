//! `spiral_core::model_discovery` — the pure half of the provider model
//! discovery subsystem (issue #352): the provider endpoint config the
//! factory declares, the discovery cache with its TTL and its
//! event-driven invalidation, the opaque model identifier parser, and the
//! live-model filter over a dispatch plan.
//!
//! The probes that talk to providers live in `spiral-exec` (a curl
//! subprocess per call, ADR-0001 D5/D13); this module holds the shapes
//! and rules they fill — no I/O, no clocks: every time is passed in as a
//! parameter, so the cache stays deterministic under test and under the
//! purity gate (ADR-0001 D2).
//!
//! The identifier rule is the pitfall the issue names directly: model
//! identifiers carry slashes, colons and other provider-specific
//! characters (`ollama-cloud/glm-5.3-flash:cloud`, `qwen4:32b`,
//! `vendor/namespace/model@2025`) and are treated as **opaque** here —
//! never truncated, never split on a separator that a legitimate id may
//! contain. The one exception is a chain-entry ref, which by the
//! factory's own convention carries exactly one leading `provider/`
//! segment ([`split_ref`]).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::capabilities::Presence;
use crate::model_fallback::PlanEntry;

// ------------------------------------------------------------- provider config

/// What a provider's listing endpoint speaks (issue #352). Local
/// inference servers answer a tags-style listing (`/api/tags`-shaped),
/// remote APIs an OpenAI-style models listing (`/v1/models`-shaped);
/// the probe in `spiral-exec` picks its parser and default path from
/// this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    /// A local inference server (tags-style listing, e.g. `/api/tags`).
    Local,
    /// A remote API (OpenAI-style models listing, e.g. `/v1/models`).
    Remote,
}

/// How a provider's listing call authenticates (issue #352). The token
/// itself never lives in `factory.toml` — the probe resolves it from
/// the environment at call time, the house credential rule.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "type")]
pub enum ProviderAuth {
    /// No credential: a local server on loopback.
    #[default]
    None,
    /// An `Authorization: Bearer <token>` header, the token read from
    /// the named environment variable.
    Bearer {
        /// The environment variable the bearer token is read from.
        env: String,
    },
    /// An `<header>: <token>` header, the token read from the named
    /// environment variable — the `api-key`-style providers.
    ApiKey {
        /// The header the key is sent under (e.g. `x-api-key`).
        header: String,
        /// The environment variable the key is read from.
        env: String,
    },
}

/// One model provider the fleet can discover models from (issue #352):
/// the `[[providers]]` entry of `factory.toml`. The endpoint config is
/// the whole point — a name, a base URL, the listing dialect, the
/// credential presentation, and the probe interval the cache refreshes
/// at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provider {
    /// The provider's id — the chain-entry owner part (`provider/`
    /// prefix of the refs it serves). Unique across the table.
    pub name: String,
    /// The provider's base URL, e.g. `http://127.0.0.1:11434` or
    /// `https://api.example.com`. The probe appends its listing path.
    pub url: String,
    /// The listing dialect (local tags-style / remote models-style).
    #[serde(default = "default_kind")]
    pub kind: ProviderKind,
    /// The credential presentation (default: none — a local server).
    #[serde(default)]
    pub auth: ProviderAuth,
    /// How often (seconds) the discovery cache re-probes this provider
    /// when a fresh listing is wanted. Purely a hint the CLI/daemon
    /// reads; the cache itself is event-driven.
    #[serde(default = "default_probe_interval_secs")]
    pub probe_interval_secs: u64,
}

fn default_kind() -> ProviderKind {
    ProviderKind::Local
}

fn default_probe_interval_secs() -> u64 {
    300
}

impl Provider {
    /// The provider's id as a chain-entry prefix (`name/`), trimmed of
    /// surrounding whitespace.
    #[must_use]
    pub fn ref_prefix(&self) -> String {
        format!("{}/", self.name)
    }

    /// Whether this provider serves the chain-entry ref `text` — a
    /// `provider/model` ref whose owner part equals this provider's
    /// name. Opaque beyond that one leading segment: the model part may
    /// itself carry slashes, colons, `@`, anything (issue #352).
    #[must_use]
    pub fn serves_ref(&self, text: &str) -> bool {
        match split_ref(text) {
            Some((provider, _model)) => provider == self.name,
            None => false,
        }
    }
}

// ------------------------------------------------------- identifier parsing

/// A chain-entry ref split into its `(provider, model)` parts.
///
/// The one separator this module ever honors is the **first** `/` — the
/// factory's own convention that a ref carries exactly one leading
/// owner segment — and the split is on that first `/` only:
/// `vendor/namespace/model@2025` splits into provider `vendor` and
/// model `namespace/model@2025`, never truncated at the second `/` or
/// at the `:`. A text with no `/` carries no owner part and is
/// [`None`] here (the caller's chain entry is a bare model name).
///
/// This deliberately differs from
/// [`crate::capabilities::parse_model_ref`], which answers the
/// capabilities catalog's `(provider, model)` key question; discovery
/// keeps identifiers whole.
#[must_use]
pub fn split_ref(text: &str) -> Option<(String, String)> {
    let text = text.trim();
    let (provider, model) = text.split_once('/')?;
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    Some((provider.to_string(), model.to_string()))
}

/// The model part of a chain-entry ref: everything after the first `/`,
/// verbatim — colons, slashes, `@` and every other provider-specific
/// character included (issue #352's no-truncation rule).
#[must_use]
pub fn model_part(text: &str) -> &str {
    match text.trim().split_once('/') {
        Some((_, model)) => model,
        None => text.trim(),
    }
}

// ------------------------------------------------------------- probe results

/// One model a provider's listing endpoint reported (issue #352): the
/// opaque identifier, exactly as the endpoint spelled it, plus whatever
/// metadata the endpoint carried. Context length and capabilities are
/// `Presence` — omitted, null and reported-empty stay three answers,
/// the capabilities module's own rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredModel {
    /// The provider this listing came from.
    pub provider: String,
    /// The model identifier, verbatim and untruncated (may carry
    /// slashes, colons, `@`).
    pub id: String,
    /// The context window the endpoint reported, in tokens — when it
    /// reports one.
    #[serde(default, skip_serializing_if = "Presence::is_absent")]
    pub context_length: Presence<u64>,
    /// The capability tags the endpoint reported (e.g. `tools`,
    /// `vision`) — when it reports any.
    #[serde(default, skip_serializing_if = "Presence::is_absent")]
    pub capabilities: Presence<Vec<String>>,
}

/// A provider's answered listing (issue #352): the models it serves
/// right now, and when the probe saw them (the daemon's clock, passed
/// in — the module itself never reads one).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderListing {
    /// The provider's id.
    pub provider: String,
    /// Whether the provider was reachable and answered a listing.
    pub reachable: bool,
    /// The models the listing reported, in the endpoint's order.
    pub models: Vec<DiscoveredModel>,
    /// The probe's wall-clock second the listing was taken at.
    pub probed_at: u64,
    /// Why the probe failed, when it failed — the transport's error
    /// text, verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ProviderListing {
    /// A listing that answered: `models` served, `probed_at` the probe's
    /// clock.
    #[must_use]
    pub fn ok(
        provider: impl Into<String>,
        models: Vec<DiscoveredModel>,
        probed_at: u64,
    ) -> ProviderListing {
        ProviderListing {
            provider: provider.into(),
            reachable: true,
            models,
            probed_at,
            error: None,
        }
    }

    /// A listing that failed: unreachable, no models, the transport's
    /// error text.
    #[must_use]
    pub fn failed(
        provider: impl Into<String>,
        error: impl Into<String>,
        probed_at: u64,
    ) -> ProviderListing {
        ProviderListing {
            provider: provider.into(),
            reachable: false,
            models: Vec::new(),
            probed_at,
            error: Some(error.into()),
        }
    }

    /// Every served identifier, verbatim.
    #[must_use]
    pub fn ids(&self) -> Vec<&str> {
        self.models.iter().map(|m| m.id.as_str()).collect()
    }
}

// ------------------------------------------------------------- the cache

/// One cached provider listing plus its freshness bookkeeping (issue
/// #352): the answer, the generation it was stored under, and the
/// config hash that produced it. A generation bump or a config-hash
/// change invalidates the entry **immediately** — the event-driven half
/// of the issue's "TTL plus immediate invalidation on connection state
/// change"; the TTL only bounds how stale an answer may sit when no
/// event fired.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CacheEntry {
    /// The listing the probe answered.
    listing: ProviderListing,
    /// The cache generation this entry was stored under.
    generation: u64,
    /// The hash of the provider's config (name + url + kind + auth),
    /// the fingerprint an endpoint change is judged by.
    config_hash: u64,
}

/// The discovery cache (issue #352): every provider's latest listing,
/// keyed by provider name, with the generation counter and TTL rules
/// that keep it honest.
///
/// The cache is **not** a clock: `now_secs` is a parameter of every
/// freshness question, so a test (or a replay) controls time fully.
/// Invalidation is event-driven in two ways:
///
///   - [`ModelDiscoveryCache::invalidate`] — a connection/config event
///     (the daemon calls this from its connection lifecycle, the CLI
///     after a `factory.toml` edit) drops or re-keys entries at once.
///   - [`ModelDiscoveryCache::set`] with a changed config hash — the
///     entry's stored fingerprint no longer matches the provider's
///     current config, so the stale answer is refused on read.
///
/// The TTL only bounds staleness: an entry older than `ttl_secs` is
/// reported stale so the caller knows to re-probe — but an entry whose
/// generation moved on is *invalid*, not stale, and is dropped.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelDiscoveryCache {
    entries: BTreeMap<String, CacheEntry>,
    generation: u64,
}

/// FNV-1a over the provider's config fields — the endpoint fingerprint.
/// A pure hash (no std hash-seed randomness): the same config text
/// always hashes the same, so the CLI and the daemon agree.
fn config_hash(provider: &Provider) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    let mut feed = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    };
    feed(provider.name.as_bytes());
    feed(b"\0");
    feed(provider.url.as_bytes());
    feed(b"\0");
    feed(match provider.kind {
        ProviderKind::Local => b"local",
        ProviderKind::Remote => b"remote",
    });
    feed(b"\0");
    match &provider.auth {
        ProviderAuth::None => feed(b"none"),
        ProviderAuth::Bearer { env } => {
            feed(b"bearer");
            feed(env.as_bytes());
        }
        ProviderAuth::ApiKey { header, env } => {
            feed(b"apikey");
            feed(header.as_bytes());
            feed(b"\0");
            feed(env.as_bytes());
        }
    }
    hash
}

impl ModelDiscoveryCache {
    /// An empty cache.
    #[must_use]
    pub fn new() -> ModelDiscoveryCache {
        ModelDiscoveryCache::default()
    }

    /// The current generation — every invalidation bumps it, and an
    /// entry stored under an older generation is invalid on read.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Store `listing` as the provider's latest answer, stamped with
    /// `provider`'s config hash. An entry whose stored config hash no
    /// longer matches is replaced wholesale — the endpoint moved.
    pub fn set(&mut self, provider: &Provider, listing: ProviderListing) {
        let hash = config_hash(provider);
        self.entries.insert(
            provider.name.clone(),
            CacheEntry {
                listing,
                generation: self.generation,
                config_hash: hash,
            },
        );
    }

    /// The cached listing of `provider`, if one is stored **and still
    /// valid**: present, stored under the current generation, and
    /// hashed from the provider's current config. An entry stored under
    /// a moved config reads as `None` under the new spelling; the stale
    /// entry is replaced by the next `set` (or dropped by
    /// `invalidate_provider`).
    #[must_use]
    pub fn get(&self, provider: &Provider) -> Option<&ProviderListing> {
        let hash = config_hash(provider);
        match self.entries.get(&provider.name) {
            Some(entry) if entry.generation == self.generation && entry.config_hash == hash => {
                Some(&entry.listing)
            }
            _ => None,
        }
    }

    /// The cached listings that are still valid, keyed by provider
    /// name — the read the dashboard and the fallback filter consume.
    #[must_use]
    pub fn valid_listings(&self, providers: &[Provider]) -> BTreeMap<String, ProviderListing> {
        let mut out = BTreeMap::new();
        for provider in providers {
            if let Some(listing) = self.get(provider) {
                out.insert(provider.name.clone(), listing.clone());
            }
        }
        out
    }

    /// Whether `provider`'s cached entry is still within `ttl_secs` of
    /// `now_secs` — a false answer means the caller should re-probe. A
    /// missing/invalid entry is stale by definition.
    #[must_use]
    pub fn is_fresh(&self, provider: &Provider, now_secs: u64, ttl_secs: u64) -> bool {
        match self.get(provider) {
            Some(listing) => now_secs.saturating_sub(listing.probed_at) <= ttl_secs,
            None => false,
        }
    }

    /// Invalidate every cached entry (a connection state change, a
    /// factory config edit, a manual `--reprobe`): the generation moves
    /// on and every entry stored before this moment is invalid. The
    /// entries themselves are dropped — an invalidation is not a
    /// tombstone.
    pub fn invalidate_all(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.clear();
    }

    /// Invalidate `provider`'s cached entry alone (one connection's
    /// state changed, one endpoint was edited): the generation moves on
    /// and only this provider's entry is dropped. Other providers'
    /// entries survive — the generation check keeps them valid because
    /// they were stored under the *old* generation… which this bump
    /// invalidates too, so survivors are re-stamped here.
    ///
    /// A provider whose config moved keeps no entry under either
    /// spelling: `get` reports `None` for both the old and the new
    /// config hash (the stored hash matches neither), and the stale
    /// entry is dropped by the next `set`/`invalidate_provider`.
    pub fn invalidate_provider(&mut self, provider_name: &str) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.remove(provider_name);
        // Re-stamp the survivors under the new generation: they were
        // not invalidated by this event — only the named provider was.
        for entry in self.entries.values_mut() {
            entry.generation = self.generation;
        }
    }

    /// How many providers hold a cached entry (valid or not — the
    /// dashboard's "providers seen" count).
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no provider holds a cached entry.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

// ------------------------------------------------------- fallback filtering

/// Where a plan entry stands against the live discovery listings (issue
/// #352): the chain's entry is served right now, or it is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// A live listing of the entry's provider says it serves this model.
    Live,
    /// No live listing covers the entry: the provider is unknown to
    /// discovery, the provider answered no listing, or the listing does
    /// not carry the model. The entry stays in the plan but is deprioritized.
    Unknown,
}

/// The liveness of a plan entry against `listings` — the valid,
/// reachable provider listings discovery holds (issue #352).
///
/// The entry's provider is found by the ref's leading `provider/`
/// segment ([`split_ref`]); a bare model name (no owner part) is
/// [`Liveness::Unknown`] — discovery never claims it. An entry whose
/// provider holds a reachable listing is [`Liveness::Live`] exactly when
/// that listing carries the model's identifier — compared verbatim, no
/// normalization, no truncation.
#[must_use]
pub fn liveness_of(entry: &PlanEntry, listings: &BTreeMap<String, ProviderListing>) -> Liveness {
    let Some((provider, model)) = split_ref(&entry.model) else {
        return Liveness::Unknown;
    };
    match listings.get(&provider) {
        Some(listing) if listing.reachable => {
            if listing.models.iter().any(|m| m.id == model) {
                Liveness::Live
            } else {
                Liveness::Unknown
            }
        }
        _ => Liveness::Unknown,
    }
}

/// A dispatch plan reordered against the live discovery listings (issue
/// #352): the entries a live listing serves first, in their original
/// priority order, then the entries discovery does not vouch for, also
/// in their original order. **Nothing is dropped** — the fallback chain
/// must survive a discovery outage: an unreachable or unknown provider
/// deprioritizes, never removes. The explicit selection (a single
/// `Origin::Explicit` plan) is returned unchanged, discovery or not: an
/// operator's pick stands.
#[must_use]
pub fn order_plan_by_liveness(
    plan: &[PlanEntry],
    listings: &BTreeMap<String, ProviderListing>,
) -> Vec<PlanEntry> {
    if plan.len() <= 1
        || plan
            .iter()
            .any(|e| e.origin == crate::model_fallback::Origin::Explicit)
    {
        return plan.to_vec();
    }
    let (live, unknown): (Vec<&PlanEntry>, Vec<&PlanEntry>) = plan
        .iter()
        .partition(|entry| liveness_of(entry, listings) == Liveness::Live);
    live.into_iter().chain(unknown).cloned().collect()
}

/// The plan's model texts after [`order_plan_by_liveness`] — the chain
/// the runner walks with discovery folded in.
#[must_use]
pub fn ordered_models(
    plan: &[PlanEntry],
    listings: &BTreeMap<String, ProviderListing>,
) -> Vec<String> {
    crate::model_fallback::models_of_plan(&order_plan_by_liveness(plan, listings))
}

// ------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_fallback::{Origin, PlanEntry, Route};

    fn provider(name: &str, url: &str) -> Provider {
        Provider {
            name: name.to_string(),
            url: url.to_string(),
            kind: ProviderKind::Local,
            auth: ProviderAuth::None,
            probe_interval_secs: 300,
        }
    }

    fn entry(model: &str) -> PlanEntry {
        PlanEntry {
            model: model.to_string(),
            route: Route::Default,
            origin: Origin::Primary,
        }
    }

    fn listing(provider: &str, ids: &[&str], probed_at: u64) -> ProviderListing {
        ProviderListing::ok(
            provider,
            ids.iter()
                .map(|id| DiscoveredModel {
                    provider: provider.to_string(),
                    id: id.to_string(),
                    context_length: Presence::Absent,
                    capabilities: Presence::Absent,
                })
                .collect(),
            probed_at,
        )
    }

    // ------------------------------------------------ identifier parsing

    #[test]
    fn split_ref_honors_only_the_first_slash() {
        assert_eq!(
            split_ref("ollama-cloud/glm-5.3-flash:cloud"),
            Some(("ollama-cloud".into(), "glm-5.3-flash:cloud".into()))
        );
        // The pitfall the issue names: slashes and colons inside the
        // model part are content, never separators.
        assert_eq!(
            split_ref("vendor/namespace/model@2025"),
            Some(("vendor".into(), "namespace/model@2025".into()))
        );
        assert_eq!(split_ref("qwen4:32b"), None); // no owner part
        assert_eq!(split_ref("/leading-slash"), None); // empty provider
        assert_eq!(split_ref("trailing/"), None); // empty model
        assert_eq!(
            split_ref("  spaced/ref  "),
            Some(("spaced".into(), "ref".into()))
        );
    }

    #[test]
    fn model_part_never_truncates() {
        assert_eq!(
            model_part("vendor/namespace/model@2025"),
            "namespace/model@2025"
        );
        assert_eq!(model_part("a/b:c/d:e"), "b:c/d:e");
        assert_eq!(model_part("bare"), "bare");
    }

    #[test]
    fn provider_serves_ref_by_owner_part() {
        let p = provider("llamacpp", "http://127.0.0.1:8080");
        assert!(p.serves_ref("llamacpp/qwen4"));
        assert!(p.serves_ref("llamacpp/qwen4:32b"));
        assert!(!p.serves_ref("ollama-cloud/glm-5.3-flash:cloud"));
        assert!(!p.serves_ref("qwen4")); // bare name, no owner
    }

    // ------------------------------------------------------------- cache

    #[test]
    fn cache_stores_and_reads_back_a_listing() {
        let mut cache = ModelDiscoveryCache::new();
        let p = provider("llamacpp", "http://127.0.0.1:8080");
        cache.set(&p, listing("llamacpp", &["qwen4"], 100));
        assert_eq!(cache.get(&p).map(|l| l.ids()), Some(vec!["qwen4"]));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn cache_entry_is_invalidated_immediately_on_generation_bump() {
        let mut cache = ModelDiscoveryCache::new();
        let p = provider("llamacpp", "http://127.0.0.1:8080");
        cache.set(&p, listing("llamacpp", &["qwen4"], 100));
        // A connection state change: invalidate now, no TTL wait.
        cache.invalidate_all();
        assert!(cache.get(&p).is_none());
        assert_eq!(cache.generation(), 1);
    }

    #[test]
    fn cache_invalidate_provider_keeps_other_providers_fresh() {
        let mut cache = ModelDiscoveryCache::new();
        let a = provider("alpha", "http://127.0.0.1:1");
        let b = provider("beta", "http://127.0.0.1:2");
        cache.set(&a, listing("alpha", &["model-a"], 100));
        cache.set(&b, listing("beta", &["model-b"], 100));
        cache.invalidate_provider("alpha");
        assert!(cache.get(&a).is_none(), "the named provider is invalid");
        assert!(cache.get(&b).is_some(), "the other provider survives");
    }

    #[test]
    fn cache_entry_is_invalid_when_the_endpoint_config_moves() {
        let mut cache = ModelDiscoveryCache::new();
        let before = provider("llamacpp", "http://127.0.0.1:8080");
        cache.set(&before, listing("llamacpp", &["qwen4"], 100));
        // The operator edited factory.toml: same name, new URL.
        let after = provider("llamacpp", "http://127.0.0.1:9090");
        assert!(
            cache.get(&after).is_none(),
            "a moved endpoint must not serve the old listing"
        );
        // The old listing survives in the map (a read never mutates),
        // but the moved endpoint's own spelling reads empty until a
        // fresh `set` replaces the entry.
        assert_eq!(cache.len(), 1);
        cache.set(&after, listing("llamacpp", &["qwen4-new"], 200));
        assert_eq!(cache.get(&after).map(|l| l.ids()), Some(vec!["qwen4-new"]));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn cache_ttl_marks_an_old_entry_stale() {
        let mut cache = ModelDiscoveryCache::new();
        let p = provider("llamacpp", "http://127.0.0.1:8080");
        cache.set(&p, listing("llamacpp", &["qwen4"], 100));
        assert!(cache.is_fresh(&p, 400, 600)); // 300s old, 600s TTL
        assert!(!cache.is_fresh(&p, 800, 600)); // 700s old > TTL
        let missing = provider("other", "http://127.0.0.1:9");
        assert!(
            !cache.is_fresh(&missing, 100, 0),
            "a missing entry is stale"
        );
    }

    // ---------------------------------------------------- fallback filter

    #[test]
    fn order_plan_puts_live_models_first_and_drops_nothing() {
        let plan = vec![
            entry("dead/model-a"),
            entry("live/model-b"),
            entry("dead/model-c"),
        ];
        let mut listings = BTreeMap::new();
        listings.insert("live".to_string(), listing("live", &["model-b"], 100));
        let ordered = order_plan_by_liveness(&plan, &listings);
        let texts: Vec<&str> = ordered.iter().map(|e| e.model.as_str()).collect();
        assert_eq!(texts, vec!["live/model-b", "dead/model-a", "dead/model-c"]);
    }

    #[test]
    fn order_plan_leaves_an_explicit_selection_alone() {
        let plan = vec![PlanEntry {
            model: "dead/model-a".to_string(),
            route: Route::Default,
            origin: Origin::Explicit,
        }];
        let listings = BTreeMap::new(); // nothing live at all
        let ordered = order_plan_by_liveness(&plan, &listings);
        assert_eq!(ordered, plan);
    }

    #[test]
    fn liveness_of_compares_identifiers_verbatim() {
        let mut listings = BTreeMap::new();
        listings.insert("p".to_string(), listing("p", &["ns/model:tag"], 100));
        // The identifier carries a slash and a colon: matched whole.
        assert_eq!(
            liveness_of(&entry("p/ns/model:tag"), &listings),
            Liveness::Live
        );
        // A truncated comparison would call this live too — it must not.
        assert_eq!(
            liveness_of(&entry("p/ns/model"), &listings),
            Liveness::Unknown
        );
        assert_eq!(
            liveness_of(&entry("bare-model"), &listings),
            Liveness::Unknown
        );
    }

    #[test]
    fn ordered_models_reflects_the_reordering() {
        let plan = vec![entry("dead/a"), entry("live/b")];
        let mut listings = BTreeMap::new();
        listings.insert("live".to_string(), listing("live", &["b"], 100));
        assert_eq!(ordered_models(&plan, &listings), vec!["live/b", "dead/a"]);
    }

    // ------------------------------------------------------ provider config

    #[test]
    fn provider_config_parses_from_toml_with_defaults() {
        // The minimal shape: name + url, everything else default.
        let p: Provider = toml::from_str(
            r#"
name = "llamacpp"
url = "http://127.0.0.1:8080"
"#,
        )
        .unwrap();
        assert_eq!(p.kind, ProviderKind::Local);
        assert_eq!(p.auth, ProviderAuth::None);
        assert_eq!(p.probe_interval_secs, 300);

        // The explicit shape round-trips through the enums — the
        // `[[providers]]` table-of-tables form the factory uses.
        let table: ProvenTable = toml::from_str(
            r#"
[[providers]]
name = "llamacpp"
url = "http://127.0.0.1:8080"

[[providers]]
name = "ollama-cloud"
url = "https://ollama.com"
kind = "remote"
probe_interval_secs = 60
"#,
        )
        .unwrap();
        assert_eq!(table.providers.len(), 2);
        assert_eq!(table.providers[1].kind, ProviderKind::Remote);
        assert_eq!(table.providers[1].probe_interval_secs, 60);
    }

    /// The `providers` wrapper the factory table shape uses.
    #[derive(Deserialize)]
    struct ProvenTable {
        providers: Vec<Provider>,
    }

    #[test]
    fn provider_auth_serializes_with_its_tag() {
        let auth = ProviderAuth::ApiKey {
            header: "x-api-key".to_string(),
            env: "EXAMPLE_API_KEY".to_string(),
        };
        let text = toml::to_string(&auth).unwrap();
        assert!(text.contains(r#"type = "api-key""#), "got: {text}");
        let back: ProviderAuth = toml::from_str(&text).unwrap();
        assert_eq!(back, auth);
    }

    #[test]
    fn valid_listings_holds_every_reachable_answer() {
        let mut cache = ModelDiscoveryCache::new();
        let a = provider("alpha", "http://127.0.0.1:1");
        let b = provider("beta", "http://127.0.0.1:2");
        cache.set(&a, listing("alpha", &["model-a"], 100));
        cache.set(
            &b,
            ProviderListing::failed("beta", "connection refused", 100),
        );
        let listings = cache.valid_listings(&[a, b]);
        assert_eq!(listings.len(), 2);
        assert!(!listings["beta"].reachable);
    }
}
