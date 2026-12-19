//! spiral_core::capabilities — the model capability catalog (issue #105).
//!
//! The factory's model chain (`factory.models.chain`) names models by
//! `provider/model` id — e.g. `ollama-cloud/glm-5.3-flash:cloud` — plus
//! `""`, opencode's default. Issue #105 gives the factory a structured
//! answer to "what can this model actually do": per model, its provider,
//! the effort levels it supports, whether it does extended thinking and
//! which other provider-specific reasoning capabilities it carries —
//! validated before a run is dispatched and re-checked at the moment of
//! invocation, wherever the fallback chain has moved to.
//!
//! The pieces and their jobs:
//!
//!   - [`EffortLevel`] — the reasoning-effort vocabulary, ordered;
//!   - [`Presence`] — the three-state field: absent ≠ null ≠ value. A
//!     provider response that omits a field, names it null, or names it
//!     an empty list says three different things, and conflating them is
//!     how a catalog starts "knowing" what it was never told;
//!   - [`ModelEntry`], [`ModelCatalog`] — the per-model record and the
//!     catalog keyed by `(provider, model)` so the same model id on two
//!     providers never collapses into one entry, and duplicates inside
//!     one provider's listing merge instead of hiding the model;
//!   - [`CatalogFetcher`], [`CatalogPage`], [`ScanBudget`],
//!     [`refresh_catalog`] — the provider-metadata cache walk: cursor
//!     pagination under a bounded per-cycle budget, so a huge provider
//!     listing cannot starve everything else, with merge-on-refresh
//!     semantics — an incomplete response never overwrites a complete
//!     cached entry;
//!   - [`RefreshLock`], [`RefreshTicket`], [`MemoryRefreshLock`] — replica
//!     coordination: only one replica performs a refresh at a time (the
//!     file-backed lock lives in `spiral_store::catalog`);
//!   - [`EffortPolicy`], [`EffortDecision`], [`check_effort`] — pre-run
//!     validation of a configured effort level against the target model;
//!   - [`plan_source_switch`] — validation of a model-source switch
//!     (issue #258): the provider-specific effort setting is carried
//!     only when the destination proves it, else reset to the
//!     destination's default or dropped;
//!   - [`enforce_effort`], [`EnforcedRun`], [`enforce_chain`] — the
//!     execution-time safety net: the model actually invoked, after a
//!     fallback-chain transition, is re-checked before dispatch;
//!   - [`SavedEffortRow`], [`saved_effort_rows`] — the desktop's saved
//!     effort settings as the UI must show them: a model that has left
//!     the provider listing keeps its saved row.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2). The file-backed catalog cache, the file refresh lock
//! and the saved-effort reader live in `spiral-store`; the runner wiring
//! (pre-run validation, per-attempt enforcement, usage-record stamping)
//! lives in `spiral-exec`.

use serde::{Deserialize, Serialize, Serializer};
use std::collections::BTreeMap;

// --------------------------------------------------------------- effort

/// A reasoning-effort level (issue #105), ordered: `minimal` < `low` <
/// `medium` < `high`. The vocabulary is the provider-agnostic contract —
/// a provider's own names map onto it when its page is merged in, and an
/// unknown name is rejected rather than guessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EffortLevel {
    Minimal,
    Low,
    Medium,
    High,
}

impl EffortLevel {
    /// Every level, low to high — [`check_effort`]'s downgrade walk.
    pub const ALL: [EffortLevel; 4] = [
        EffortLevel::Minimal,
        EffortLevel::Low,
        EffortLevel::Medium,
        EffortLevel::High,
    ];

    /// The level's name, `None` for anything the vocabulary does not
    /// carry (case-insensitive; the settings file is hand-written).
    #[must_use]
    pub fn parse_name(name: &str) -> Option<EffortLevel> {
        match name.trim().to_ascii_lowercase().as_str() {
            "minimal" => Some(EffortLevel::Minimal),
            "low" => Some(EffortLevel::Low),
            "medium" => Some(EffortLevel::Medium),
            "high" => Some(EffortLevel::High),
            _ => None,
        }
    }

    /// The lowercase name the settings file and the usage records spell.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            EffortLevel::Minimal => "minimal",
            EffortLevel::Low => "low",
            EffortLevel::Medium => "medium",
            EffortLevel::High => "high",
        }
    }
}

impl std::fmt::Display for EffortLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// -------------------------------------------------------------- presence

/// One provider-reported field's three states (issue #105): absent, and
/// null, and a value — three different things.
///
/// The pitfall this guards: "null", "empty collection" and "omitted
/// field" each carry different meaning, and conflating them is how a
/// catalog invents facts. An **absent** field (`Absent`) says the
/// response said nothing — never authoritative over a cached value
/// ([`Presence::merge`]); **null** (`Null`) is the provider *stating*
/// the value is unset; a **value** is the provider's answer — for
/// collection fields an empty `Vec` *is* the empty collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Presence<T> {
    /// The response does not name the field: nothing was said.
    Absent,
    /// The response names the field null: the value is (now) unset.
    Null,
    /// The response names the field. Collections: an empty `Vec` is set
    /// and empty, distinct from both other states.
    Value(T),
}

impl<T> Default for Presence<T> {
    /// The field's default when a record does not name it: [`Presence::Absent`].
    fn default() -> Presence<T> {
        Presence::Absent
    }
}

impl<T> Presence<T> {
    /// `true` only for [`Presence::Absent`] — the state serde omits from
    /// serialised objects (`skip_serializing_if`) and a `default`ing
    /// field reads back (`#[serde(default)]`).
    #[must_use]
    pub fn is_absent(&self) -> bool {
        matches!(self, Presence::Absent)
    }

    /// The value, `None` for both [`Presence::Absent`] and
    /// [`Presence::Null`] — *what* the field is absent about stays
    /// distinguishable on the `Presence` itself.
    #[must_use]
    pub fn value(&self) -> Option<&T> {
        match self {
            Presence::Absent | Presence::Null => None,
            Presence::Value(value) => Some(value),
        }
    }

    /// The merge of `self` (the refresh) over `cached`: a refresh that
    /// named the field (`Null` or `Value`) is authoritative; an `Absent`
    /// field is not — the cached value survives a partial response, and
    /// a complete cached entry is never overwritten with less.
    #[must_use]
    pub fn merge(self, cached: Presence<T>) -> Presence<T>
    where
        T: Clone,
    {
        match self {
            Presence::Absent => cached,
            present => present,
        }
    }
}

impl<T: Serialize> Serialize for Presence<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            // Absent is omitted at the field level; serialised bare (a
            // whole-object round-trip) it reads back as null — the state
            // still round-trips because the reader of the field is the
            // entry's `#[serde(default)]`, not that bare spelling.
            Presence::Absent => serializer.serialize_none(),
            Presence::Null => serializer.serialize_none(),
            Presence::Value(value) => value.serialize(serializer),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Presence<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        if value.is_null() {
            Ok(Presence::Null)
        } else {
            T::deserialize(value)
                .map(Presence::Value)
                .map_err(serde::de::Error::custom)
        }
    }
}

// ---------------------------------------------------------------- models

/// One model's capabilities (issue #105): its provider, the effort
/// levels it supports, whether extended thinking is on the table, and
/// the other provider-specific reasoning capabilities it carries — every
/// reported field a [`Presence`], so "omitted", "null" and "empty" stay
/// three answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelEntry {
    /// The model id, the chain entry's name part (after the `/`).
    pub model: String,
    /// The provider id, the chain entry's owner part (before the `/`).
    pub provider: String,
    /// The effort levels the model supports. `Absent` = not reported;
    /// `Null` = the provider states effort does not apply to this model;
    /// `Value([])` = reported and empty — none of them.
    #[serde(default, skip_serializing_if = "Presence::is_absent")]
    pub efforts: Presence<Vec<EffortLevel>>,
    /// The effort level the model defaults to.
    #[serde(default, skip_serializing_if = "Presence::is_absent")]
    pub default_effort: Presence<EffortLevel>,
    /// Whether the model supports extended thinking.
    #[serde(default, skip_serializing_if = "Presence::is_absent")]
    pub extended_thinking: Presence<bool>,
    /// Other provider-specific reasoning capabilities, e.g.
    /// `reasoning-summary`, `thinking-budget`. Empty = reported and none.
    #[serde(default, skip_serializing_if = "Presence::is_absent")]
    pub capabilities: Presence<Vec<String>>,
}

impl ModelEntry {
    /// An entry with every reported field [`Presence::Absent`] — a
    /// partial listing row the refresh will fill in.
    #[must_use]
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> ModelEntry {
        ModelEntry {
            model: model.into(),
            provider: provider.into(),
            efforts: Presence::Absent,
            default_effort: Presence::Absent,
            extended_thinking: Presence::Absent,
            capabilities: Presence::Absent,
        }
    }

    /// The catalog's key: `(provider, model)` — the pair that keeps the
    /// same model id on two providers two distinct entries.
    #[must_use]
    pub fn key(&self) -> (String, String) {
        (self.provider.clone(), self.model.clone())
    }

    /// Whether every reported field is a value — a *complete* entry,
    /// the only kind a partial refresh may not overwrite with less.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.efforts.value().is_some()
            && self.default_effort.value().is_some()
            && self.extended_thinking.value().is_some()
            && self.capabilities.value().is_some()
    }

    /// `refreshed` merged over `self` (the cached entry): per field,
    /// [`Presence::merge`] — a refresh that **named** the field (`Null`
    /// or a `Value`) is authoritative, an `Absent` field never
    /// overwrites the cache — and, the identity fields, a refresh row
    /// blank about them keeps the cached name. A partial response
    /// (fields omitted) therefore adds to the cache instead of
    /// replacing it; a complete cached entry survives a partial
    /// refresh's silence.
    #[must_use]
    pub fn merge(self, refreshed: ModelEntry) -> ModelEntry {
        let when_blank = |refreshed: &String, cached: &String| -> String {
            if refreshed.is_empty() {
                cached.clone()
            } else {
                refreshed.clone()
            }
        };
        ModelEntry {
            model: when_blank(&refreshed.model, &self.model),
            provider: when_blank(&refreshed.provider, &self.provider),
            efforts: refreshed.efforts.merge(self.efforts),
            default_effort: refreshed.default_effort.merge(self.default_effort),
            extended_thinking: refreshed.extended_thinking.merge(self.extended_thinking),
            capabilities: refreshed.capabilities.merge(self.capabilities),
        }
    }

    /// The chain-entry text of the entry: `provider/model`.
    #[must_use]
    pub fn model_ref(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

/// `provider`/`model` — the chain-entry shape
/// (`ollama-cloud/glm-5.3-flash:cloud`). `""` (opencode's default) and
/// anything that is not the two-part shape is no catalog id: `None`.
#[must_use]
pub fn parse_model_ref(model_ref: &str) -> Option<(&str, &str)> {
    let (provider, model) = model_ref.split_once('/')?;
    (!provider.is_empty() && !model.is_empty()).then_some((provider, model))
}

/// The model capability catalog (issue #105): every entry keyed by
/// `(provider, model)`. A `BTreeMap`, so the catalog is ordered and two
/// pages carrying the same row merge rather than hide the model; entries
/// are complete or partial records the refresh fills in over time.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelCatalog {
    entries: BTreeMap<(String, String), ModelEntry>,
}

impl ModelCatalog {
    /// An empty catalog.
    #[must_use]
    pub fn new() -> ModelCatalog {
        ModelCatalog::default()
    }

    /// How many distinctive (provider, model) entries it holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no entry is held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The entry of one exact `(provider, model)` pair.
    #[must_use]
    pub fn get(&self, provider: &str, model: &str) -> Option<&ModelEntry> {
        self.entries.get(&(provider.to_string(), model.to_string()))
    }

    /// The entry of a chain-entry text.
    #[must_use]
    pub fn get_ref(&self, model_ref: &str) -> Option<&ModelEntry> {
        parse_model_ref(model_ref).and_then(|(provider, model)| self.get(provider, model))
    }

    /// Replace-or-set with `entry`. The raw shape of the catalog —
    /// merging lives in [`ModelCatalog::merge_insert`], what every
    /// refresh uses.
    pub fn insert(&mut self, entry: ModelEntry) {
        self.entries.insert(entry.key(), entry);
    }

    /// `entry` merged into the catalog: a fresh pair is inserted, a
    /// known pair is [`ModelEntry::merge`]d — so a partial refresh
    /// response adds to the cached entry instead of replacing it.
    pub fn merge_insert(&mut self, entry: ModelEntry) {
        let key = entry.key();
        let merged = match self.entries.get(&key) {
            Some(cached) => cached.clone().merge(entry),
            None => entry,
        };
        if !merged.provider.is_empty() && !merged.model.is_empty() {
            self.entries.insert(key, merged);
        }
    }

    /// Every entry, key order.
    pub fn entries(&self) -> impl Iterator<Item = &ModelEntry> + '_ {
        self.entries.values()
    }

    /// The listing the desktop UI compares its saved rows against: every
    /// `provider/model` text, key order.
    #[must_use]
    pub fn model_refs(&self) -> Vec<String> {
        self.entries.values().map(ModelEntry::model_ref).collect()
    }
}

// -------------------------------------------------------- refresh / cache

/// One page of a provider's catalog listing (issue #105).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CatalogPage {
    /// The page's rows, whatever shape they came in (complete or
    /// partial); rows are merged in, never taken as replacements.
    pub entries: Vec<ModelEntry>,
    /// The cursor to the next page, `None` when the listing ended here.
    pub next_cursor: Option<String>,
}

/// One provider's catalog listing (issue #105): a cursor-walked reader.
/// The trait is the I/O boundary — the provider API's client lives with
/// the callers; the store and the tests bring their own.
pub trait CatalogFetcher {
    /// One listing page. `None` is the provider call *failing* — the
    /// refresh then keeps the cache exactly as it is.
    fn fetch(&mut self, cursor: Option<&str>) -> Option<CatalogPage>;
}

/// The bound of one refresh cycle's scan (issue #105): a large provider
/// listing is walked only this far before the cycle stops and hands the
/// cursor to the next one, so no provider's catalog can starve the other
/// integrations. A zero stops the cycle without reading any page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanBudget {
    /// At most this many pages per refresh cycle.
    pub max_pages: usize,
    /// At most this many listing rows per refresh cycle.
    pub max_items: usize,
}

impl ScanBudget {
    /// The default bound: eight pages, five hundred rows a cycle.
    #[must_use]
    pub const fn bounded() -> ScanBudget {
        ScanBudget {
            max_pages: 8,
            max_items: 500,
        }
    }
}

impl Default for ScanBudget {
    fn default() -> ScanBudget {
        ScanBudget::bounded()
    }
}

/// What one refresh cycle did (issue #105).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RefreshReport {
    /// Provider pages read this cycle.
    pub pages_read: usize,
    /// Listing rows seen, duplicates included.
    pub items_seen: usize,
    /// Rows merged into the catalog (fresh or merged-over).
    pub entries_merged: usize,
    /// Where the listing stands when a budget stopped the cycle — the
    /// next cycle's start cursor. `None`: the listing was swept whole,
    /// the cycle never started, or the provider failed.
    pub next_cursor: Option<String>,
    /// `true` when a budget stopped the cycle early (rows remain).
    pub budget_reached: bool,
    /// `true` when the provider call failed. The cache is untouched —
    /// an incomplete response never replaces it.
    pub provider_failed: bool,
}

/// One refresh cycle (issue #105): walk `fetcher`'s listing from
/// `start_cursor`, merging every row into `catalog` (partial responses
/// never overwrite complete cached entries), until the listing ends or
/// `budget` cuts the cycle. A failed provider call leaves the catalog
/// untouched and reports `provider_failed`. Existing cached entries the
/// listing does not name this cycle are left exactly as they are.
pub fn refresh_catalog(
    catalog: &mut ModelCatalog,
    fetcher: &mut dyn CatalogFetcher,
    budget: &ScanBudget,
    start_cursor: Option<&str>,
) -> RefreshReport {
    let mut report = RefreshReport::default();
    if budget.max_pages == 0 || budget.max_items == 0 {
        // No scan is allowed this cycle: hand the cursor on untouched.
        report.next_cursor = start_cursor.map(str::to_string);
        report.budget_reached = true;
        return report;
    }
    let mut cursor = start_cursor.map(str::to_string);
    loop {
        let Some(page) = fetcher.fetch(cursor.as_deref()) else {
            report.provider_failed = true;
            report.next_cursor = cursor;
            return report;
        };
        report.items_seen += page.entries.len();
        for entry in page.entries {
            catalog.merge_insert(entry);
            report.entries_merged += 1;
        }
        report.pages_read += 1;
        let Some(next) = page.next_cursor else {
            report.next_cursor = None;
            return report;
        };
        if report.pages_read >= budget.max_pages || report.items_seen >= budget.max_items {
            report.budget_reached = true;
            report.next_cursor = Some(next);
            return report;
        }
        cursor = Some(next);
    }
}

// ----------------------------------------------------- replica coordination

/// One held refresh lock (issue #105). The holder's proof; release it
/// through the [`RefreshLock`] that issued it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshTicket {
    holder: String,
}

impl RefreshTicket {
    /// The holder the ticket names.
    #[must_use]
    pub fn holder(&self) -> &str {
        &self.holder
    }

    /// A ticket for `holder` — the constructor a file-backed lock
    /// needs to mint the disk's leaf name into the returned ticket.
    /// The ticket is not a secret: it is a release handle a holder
    /// keeps, and every lock verifies the release against the holder
    /// actually on record.
    #[must_use]
    pub fn new(holder: impl Into<String>) -> RefreshTicket {
        RefreshTicket {
            holder: holder.into(),
        }
    }
}

/// The refresh coordination (issue #105): worker replicas calling the
/// provider one at a time. A replica that cannot take the lock skips its
/// refresh cycle — no wasted provider quota, no racing merges.
pub trait RefreshLock {
    /// Take the lock for `holder`: `Some(ticket)` when taken, `None`
    /// while another replica holds it.
    fn try_acquire(&mut self, holder: &str) -> Option<RefreshTicket>;
    /// The current holder, when the lock is held.
    fn holder(&self) -> Option<String>;
    /// Release a ticket this lock issued (a foreign ticket is ignored).
    fn release(&mut self, ticket: RefreshTicket);
}

/// The in-process [`RefreshLock`] — the reference coordination one
/// replica set shares one memory. The file-backed cross-process lock is
/// `spiral_store::catalog::FileRefreshLock`.
#[derive(Debug, Default)]
pub struct MemoryRefreshLock {
    holder: Option<String>,
}

impl RefreshLock for MemoryRefreshLock {
    fn try_acquire(&mut self, holder: &str) -> Option<RefreshTicket> {
        if self.holder.is_none() {
            self.holder = Some(holder.to_string());
            Some(RefreshTicket {
                holder: holder.to_string(),
            })
        } else {
            None
        }
    }

    fn holder(&self) -> Option<String> {
        self.holder.clone()
    }

    fn release(&mut self, ticket: RefreshTicket) {
        if self.holder.as_deref() == Some(ticket.holder()) {
            self.holder = None;
        }
    }
}

// -------------------------------------------------------------- decisions

/// How [`check_effort`] answers an unsupported configured level (issue
/// #105). `Downgrade` is the runner's posture — a run with a level the
/// catalog cannot prove is sent with the greatest provable level (or
/// none) and the warning logged; `Reject` fails the run instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffortPolicy {
    /// Send the highest supported level at or below the requested one
    /// (or drop the override when none provable), with the warning.
    Downgrade,
    /// Fail the check: the run must not dispatch with this level.
    Reject,
}

/// What the capability check decided (issue #105).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffortDecision {
    /// The request applies as named; `requested` and `applied` are both
    /// `None` when no level was configured (the run's model default).
    Applied {
        requested: Option<EffortLevel>,
        applied: Option<EffortLevel>,
    },
    /// The requested level is unsupported; `applied` — when not `None`
    /// — is the greatest provable level strictly below it.
    Downgraded {
        requested: EffortLevel,
        applied: Option<EffortLevel>,
        reason: String,
    },
    /// Nothing valid can be applied under the policy.
    Rejected { reason: String },
}

impl EffortDecision {
    /// The level to actually send with the invocation, `None` for none
    /// (the model's own default) and for a rejected request.
    #[must_use]
    pub fn applied(&self) -> Option<EffortLevel> {
        match self {
            EffortDecision::Applied { applied, .. } => *applied,
            EffortDecision::Downgraded { applied, .. } => *applied,
            EffortDecision::Rejected { .. } => None,
        }
    }

    /// The warning a check that changed or dropped the request carries —
    /// logged, never silent ([`EffortPolicy::Downgrade`]'s contract).
    #[must_use]
    pub fn warning(&self) -> Option<String> {
        match self {
            EffortDecision::Applied { .. } => None,
            EffortDecision::Downgraded { reason, .. } | EffortDecision::Rejected { reason } => {
                Some(reason.clone())
            }
        }
    }

    /// Whether the decision changed what was requested.
    #[must_use]
    pub fn is_downgraded(&self) -> bool {
        matches!(self, EffortDecision::Downgraded { .. })
    }
}

/// The pre-run check (issue #105): the configured `requested` effort
/// level — `None` when the run carries no override — against the target
/// model's catalog entry. The model's answer decides:
///
/// - listed and supported → [`EffortDecision::Applied`];
/// - listed but unsupported → the greatest supported level strictly
///   below it, else the override dropped (the model's default); the
///   reason names the change ([`EffortPolicy::Downgrade`]) or the check
///   fails ([`EffortPolicy::Reject`]);
/// - `Null`/`Absent`/unknown model → the override dropped (or the check
///   failed) — a catalog that cannot prove a level never sends one.
pub fn check_effort(
    entry: Option<&ModelEntry>,
    requested: Option<EffortLevel>,
    policy: EffortPolicy,
) -> EffortDecision {
    let Some(requested) = requested else {
        return EffortDecision::Applied {
            requested: None,
            applied: None,
        };
    };
    let proven = entry
        .map(|entry| &entry.efforts)
        .and_then(Presence::value)
        .map(Vec::as_slice);
    let Some(proven) = proven else {
        // Unknown model, or the provider named efforts null/absent: the
        // requested level cannot be proven — dropping it is the honest
        // downgrade, rejecting it the strict policy's answer.
        return match policy {
            EffortPolicy::Downgrade => EffortDecision::Downgraded {
                requested,
                applied: None,
                reason: format!(
                    "the catalog cannot prove the effort level `{requested}` for this model — \
                     running with the model's own default instead"
                ),
            },
            EffortPolicy::Reject => EffortDecision::Rejected {
                reason: format!(
                    "the catalog cannot prove the effort level `{requested}` for this model"
                ),
            },
        };
    };
    if proven.contains(&requested) {
        return EffortDecision::Applied {
            requested: Some(requested),
            applied: Some(requested),
        };
    }
    let reason = format!("this model does not list the effort level `{requested}`");
    match policy {
        // The strict policy never rewrites a request: the run fails.
        EffortPolicy::Reject => EffortDecision::Rejected { reason },
        // The downgrade posture sends the greatest provable level
        // strictly below (or none, the model's own default), warned.
        EffortPolicy::Downgrade => {
            let applied = EffortLevel::ALL
                .into_iter()
                .filter(|level| *level < requested && proven.contains(level))
                .max();
            match applied {
                Some(applied) => EffortDecision::Downgraded {
                    requested,
                    applied: Some(applied),
                    reason: format!(
                        "{reason} — downgraded to `{applied}`, its greatest listed level below"
                    ),
                },
                None => EffortDecision::Downgraded {
                    requested,
                    applied: None,
                    reason: format!("{reason} — running with the model's own default instead"),
                },
            }
        }
    }
}

/// The execution-time check (issue #105, the safety net): the model
/// *actually invoked* — whatever the fallback chain did to get there —
/// against the catalog, at the moment of dispatch. `None` catalog is a
/// cold cache; the check then reads the unknown-model answer.
pub fn enforce_effort(
    catalog: Option<&ModelCatalog>,
    model_chain_entry: &str,
    requested: Option<EffortLevel>,
    policy: EffortPolicy,
) -> EffortDecision {
    let entry = catalog.and_then(|catalog| catalog.get_ref(model_chain_entry));
    check_effort(entry, requested, policy)
}

/// One chain entry's runtime verdict ([`enforce_chain`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnforcedRun {
    /// The chain entry (the raw text; `""` is opencode's default).
    pub model: String,
    /// The verdict for the model the run lands on here.
    pub decision: EffortDecision,
}

/// The whole chain walked ahead of a run (issue #105): each entry's own
/// verdict, in attempt order — `requested` is the model's own saved
/// level from `saved` (keyed by the chain-entry text), so a fallback
/// transition re-checks the level of whichever model it landed on.
pub fn enforce_chain(
    catalog: Option<&ModelCatalog>,
    chain: &[String],
    saved: &BTreeMap<String, EffortLevel>,
    policy: EffortPolicy,
) -> Vec<EnforcedRun> {
    chain
        .iter()
        .map(|entry| {
            let requested = saved.get(entry).copied();
            EnforcedRun {
                model: entry.clone(),
                decision: enforce_effort(catalog, entry, requested, policy),
            }
        })
        .collect()
}

// ------------------------------------------------------ source switching

/// What validating one model-source switch (issue #258) keeps and
/// changes: the provider-specific settings the switch carries are
/// compatible → preserved; incompatible → reset to the destination's
/// default; nothing provable → dropped. The plan is what both the live
/// config and the persisted definition must adopt (the caller writes
/// them together or not at all).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSwitchPlan {
    /// The switch's origin, as named.
    pub from: String,
    /// The switch's destination, as named.
    pub to: String,
    /// The effort level carried over unchanged (compatible with the
    /// destination, or no level was saved and none applies).
    pub preserved: Option<EffortLevel>,
    /// The level the saved one reset to (the destination's default):
    /// set exactly when the saved level is unsupported by the
    /// destination and a default could prove it.
    pub reset: Option<EffortLevel>,
    /// The explanation for the operator (an empty string when nothing
    /// changed).
    pub note: String,
}

impl ModelSwitchPlan {
    /// Whether the switch changed any provider-specific setting.
    #[must_use]
    pub fn is_changed(&self) -> bool {
        !self.note.is_empty()
    }
}

/// Validate a model-source switch before it is applied (issue #258):
/// the provider-specific settings live with the source's provider, and
/// carrying them across unvalidated is how a run fails before it
/// starts. `saved_effort_name` is the level the source's settings
/// spell (the run-only or saved override); the catalog's destination
/// entry decides:
///
/// - listed and supported → the level is **preserved**;
/// - listed but unsupported → reset to the destination's default level
///   (when the entry proves one), otherwise dropped;
/// - the destination unknown, or its efforts null/absent → the level
///   is dropped (a catalog that cannot prove a level never sends one).
///
/// `to == from` or an empty destination is a no-op plan.
pub fn plan_source_switch(
    catalog: Option<&ModelCatalog>,
    from_ref: &str,
    to_ref: &str,
    saved_effort_name: Option<&str>,
) -> ModelSwitchPlan {
    let plan = ModelSwitchPlan {
        from: from_ref.to_string(),
        to: to_ref.to_string(),
        preserved: None,
        reset: None,
        note: String::new(),
    };
    if to_ref.is_empty() || from_ref == to_ref {
        return plan;
    }
    let Some(requested) = saved_effort_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .and_then(EffortLevel::parse_name)
    else {
        return plan;
    };
    let entry = catalog.and_then(|catalog| catalog.get_ref(to_ref));
    let proven = entry.map(|entry| &entry.efforts).and_then(Presence::value);
    match proven {
        Some(levels) if levels.contains(&requested) => ModelSwitchPlan {
            note: String::new(),
            preserved: Some(requested),
            ..plan
        },
        Some(_) => {
            let default = entry.and_then(|entry| entry.default_effort.clone().value().copied());
            match default {
                Some(default) => ModelSwitchPlan {
                    note: format!(
                        "the level `{requested}` is unsupported by {to_ref} — reset to its \
                         default `{default}`"
                    ),
                    preserved: None,
                    reset: Some(default),
                    ..plan
                },
                None => ModelSwitchPlan {
                    note: format!(
                        "the level `{requested}` is unsupported by {to_ref} and no default is \
                         listed — the level is dropped (the model's own default applies)"
                    ),
                    preserved: None,
                    reset: None,
                    ..plan
                },
            }
        }
        None => ModelSwitchPlan {
            note: format!(
                "the catalog cannot prove which effort levels {to_ref} supports — the level \
                 `{requested}` is dropped (the model's own default applies)"
            ),
            preserved: None,
            reset: None,
            ..plan
        },
    }
}

// ------------------------------------------------------- desktop settings

/// One saved effort setting as the desktop UI shows it (issue #105).

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedEffortRow {
    /// The model the setting names — the chain-entry text.
    pub model: String,
    /// The saved level's name, as saved (an unparseable name stays
    /// visible as itself — never silently dropped).
    pub effort_name: String,
    /// Whether the current provider listing still names the model. A
    /// `false` row stays visible: the saved configuration is never
    /// dropped because the listing moved on.
    pub listed: bool,
}

/// The saved effort settings as the UI display (issue #105): every saved
/// model, in model order, with `listed` saying whether the current
/// provider catalog still names it — the models that left the listing
/// keep their rows (and stay editable).
pub fn saved_effort_rows(
    saved: &BTreeMap<String, String>,
    listed_models: &[String],
) -> Vec<SavedEffortRow> {
    saved
        .iter()
        .map(|(model, effort_name)| SavedEffortRow {
            model: model.clone(),
            effort_name: effort_name.clone(),
            listed: listed_models.iter().any(|listed| listed == model),
        })
        .collect()
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(provider: &str, model: &str, efforts: Presence<Vec<EffortLevel>>) -> ModelEntry {
        ModelEntry {
            efforts,
            ..ModelEntry::new(provider, model)
        }
    }

    // --------------------------------------------------- three states

    #[test]
    fn the_three_field_states_are_stored_and_read_back_distinctly() {
        // The provider said nothing / said null / named an empty list /
        // named levels — four records, four distinct answers (issue
        // #105's pitfall: never conflate absent, null and empty).
        let mut catalog = ModelCatalog::new();
        catalog.insert(entry("p", "absent-model", Presence::Absent));
        catalog.insert(entry("p", "null-model", Presence::Null));
        catalog.insert(entry("p", "empty-model", Presence::Value(vec![])));
        catalog.insert(entry(
            "p",
            "listed-model",
            Presence::Value(vec![EffortLevel::Low]),
        ));
        assert_eq!(catalog.len(), 4, "the four rows never collapse");
        let state = |model: &str| {
            catalog
                .get("p", model)
                .map(|entry| entry.efforts.clone())
                .expect("the entry is stored")
        };
        assert_eq!(state("absent-model"), Presence::Absent);
        assert_eq!(state("null-model"), Presence::Null);
        assert_eq!(state("empty-model"), Presence::Value(vec![]));
        assert_eq!(
            state("listed-model"),
            Presence::Value(vec![EffortLevel::Low])
        );
        // The readers keep them apart, too: the same-model ids on two
        // providers stay two entries, the dedupe pitfall.
        catalog.insert(entry("q", "listed-model", Presence::Value(vec![])));
        assert_eq!(
            catalog.get("p", "listed-model").unwrap().efforts,
            Presence::Value(vec![EffortLevel::Low])
        );
        assert_eq!(
            catalog.get("q", "listed-model").unwrap().efforts,
            Presence::Value(vec![])
        );
        assert_eq!(catalog.len(), 5);
    }

    #[test]
    fn entries_round_trip_the_three_states_through_serde() {
        let entry = |efforts| entry("p", "m", efforts);
        let json = |entry: ModelEntry| serde_json::to_value(&entry).unwrap();
        let absent = json(entry(Presence::Absent));
        let null = json(entry(Presence::Null));
        let empty = json(entry(Presence::Value(vec![])));
        // Absent is omitted, null is null, empty is an empty list.
        assert!(
            !absent.get("efforts").is_some(),
            "absent rows omit the field"
        );
        assert!(null.get("efforts").unwrap().is_null());
        assert_eq!(
            empty.get("efforts").unwrap(),
            &serde_json::json!([]),
            "empty is a list"
        );
        let read = |value: serde_json::Value| serde_json::from_value::<ModelEntry>(value).unwrap();
        assert_eq!(read(absent).efforts, Presence::Absent);
        assert_eq!(read(null).efforts, Presence::Null);
        assert_eq!(read(empty).efforts, Presence::Value(vec![]));
    }

    // ------------------------------------------------------------ merge

    #[test]
    fn a_partial_refresh_never_overwrites_a_complete_cached_entry() {
        let mut catalog = ModelCatalog::new();
        catalog.merge_insert(ModelEntry {
            efforts: Presence::Value(vec![
                EffortLevel::Low,
                EffortLevel::Medium,
                EffortLevel::High,
            ]),
            default_effort: Presence::Value(EffortLevel::Medium),
            extended_thinking: Presence::Value(true),
            capabilities: Presence::Value(vec![
                "thinking-budget".into(),
                "reasoning-summary".into(),
            ]),
            ..ModelEntry::new("p", "m")
        });
        assert!(catalog.get("p", "m").unwrap().is_complete());

        // A partial response: it names efforts (and an empty
        // capabilities list), and says nothing of the other fields —
        // the named ones are authoritative, the silent ones keep the
        // cache. Nothing the entry knew is lost to silence.
        let mut refresh = ModelCatalog::new();
        refresh.merge_insert(ModelEntry {
            efforts: Presence::Value(vec![EffortLevel::Medium]),
            capabilities: Presence::Value(vec![]),
            ..ModelEntry::new("p", "m")
        });
        let kept = catalog.clone();
        for entry in refresh.entries() {
            catalog.merge_insert(entry.clone());
        }
        let merged = catalog.get("p", "m").unwrap();
        // Efforts: the refresh NAMED the field — its answer is
        // authoritative, shorter or not.
        assert_eq!(
            merged.efforts,
            Presence::Value(vec![EffortLevel::Medium]),
            "the refresh's value wins: it named the field"
        );
        // The rest: the refresh was silent — the cache stands.
        assert_eq!(
            merged.default_effort,
            Presence::Value(EffortLevel::Medium),
            "the refresh was absent here — the cache stands"
        );
        assert_eq!(
            merged.extended_thinking,
            kept.get("p", "m").unwrap().extended_thinking
        );
        assert_eq!(
            merged.capabilities,
            Presence::Value(vec![]),
            "named, and empty — the refresh's"
        );
    }

    #[test]
    fn an_explicit_null_refresh_clears_a_field_a_blank_one_cannot() {
        // Null is authoritative (the provider states "not applicable");
        // Absent is silence (the cache stands) — the two never conflate.
        let mut catalog = ModelCatalog::new();
        catalog.merge_insert(ModelEntry {
            efforts: Presence::Value(vec![EffortLevel::High]),
            ..ModelEntry::new("p", "m")
        });
        catalog.merge_insert(ModelEntry {
            efforts: Presence::Null,
            ..ModelEntry::new("p", "m")
        });
        assert_eq!(catalog.get("p", "m").unwrap().efforts, Presence::Null);

        catalog.merge_insert(ModelEntry::new("p", "m"));
        // Absent refreshed again: still the authoritative Null of before.
        assert_eq!(catalog.get("p", "m").unwrap().efforts, Presence::Null);
    }

    // ---------------------------------------------------------- refresh

    /// A fake provider listing: every call returns one page of
    /// `per_page` rows and continues by cursor; `calls` counts calls.
    struct FakeListing {
        per_page: usize,
        total_rows: usize,
        calls: usize,
    }

    impl FakeListing {
        fn new(per_page: usize, total_rows: usize) -> FakeListing {
            FakeListing {
                per_page,
                total_rows,
                calls: 0,
            }
        }
        fn rows(&self, first: usize) -> Vec<ModelEntry> {
            (first..self.total_rows.min(first + self.per_page))
                .map(|n| entry("provider", &format!("model-{n}"), Presence::Value(vec![])))
                .collect()
        }
    }

    impl CatalogFetcher for FakeListing {
        fn fetch(&mut self, cursor: Option<&str>) -> Option<CatalogPage> {
            self.calls += 1;
            let first = cursor.map_or(0, |c| {
                c.split('-')
                    .nth(1)
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0)
            });
            let next_index = first + self.per_page;
            let next_cursor = if next_index < self.total_rows {
                Some(format!("page-{next_index}"))
            } else {
                None
            };
            Some(CatalogPage {
                entries: self.rows(first),
                next_cursor,
            })
        }
    }

    #[test]
    fn the_refresh_stops_at_the_scan_budget_and_hands_the_cursor_on() {
        let mut catalog = ModelCatalog::new();
        // A cached row the listing will not reach within the small
        // budget: it must still be there after the partial sweep.
        catalog.merge_insert(entry(
            "provider",
            "unlisted-model",
            Presence::Value(vec![EffortLevel::High]),
        ));

        let mut listing = FakeListing::new(10, 10_000);
        let report = refresh_catalog(
            &mut catalog,
            &mut listing,
            &ScanBudget {
                max_pages: 5,
                max_items: 20,
            },
            None,
        );
        // The item budget cuts the walk: the first page leaves 10 rows
        // (< 20), the second reaches 20 — the boundary — and the cycle
        // stops there, cursor handed to the next cycle.
        assert!(report.budget_reached);
        assert_eq!(report.pages_read, 2);
        assert_eq!(report.items_seen, 20);
        assert_eq!(report.next_cursor, Some("page-20".to_string()));
        assert!(!report.provider_failed);
        // And the entries the sweep never reached stay exactly as they
        // are — a partial sweep does not starve the rest of the cache.
        assert_eq!(
            catalog.get("provider", "unlisted-model").unwrap().efforts,
            Presence::Value(vec![EffortLevel::High])
        );
        assert!(catalog.get("provider", "model-0").is_some());
        assert_eq!(catalog.entries().count(), 1 + 20);
        // The next cycle resumes where this one stopped and reaches the
        // end of the same listing (rows 20..35 over two more pages).
        let mut resume_listing = FakeListing::new(10, 35);
        let resumed = refresh_catalog(
            &mut catalog,
            &mut resume_listing,
            &ScanBudget {
                max_pages: 8,
                max_items: 500,
            },
            report.next_cursor.as_deref(),
        );
        assert!(!resumed.budget_reached);
        assert_eq!(resumed.next_cursor, None, "the listing ended");
        assert_eq!(resumed.items_seen, 15);
    }

    #[test]
    fn a_failed_provider_call_leaves_the_cache_whole() {
        struct Broken;
        impl CatalogFetcher for Broken {
            fn fetch(&mut self, _cursor: Option<&str>) -> Option<CatalogPage> {
                None
            }
        }
        let mut catalog = ModelCatalog::new();
        catalog.merge_insert(entry("p", "m", Presence::Value(vec![EffortLevel::Low])));
        let before = catalog.clone();
        let report = refresh_catalog(&mut catalog, &mut Broken, &ScanBudget::bounded(), None);
        assert!(report.provider_failed);
        assert_eq!(report.pages_read, 0);
        assert_eq!(
            catalog, before,
            "an incomplete response never replaces the cache"
        );
        // Still readable: the failed refresh never blanked the state,
        // the next successful cycle could merge over it (issue #123).
        let cached = catalog.get("p", "m").expect("the cached entry survives");
        assert_eq!(cached.model, "m", "the last known good state stays usable");
    }

    #[test]
    fn a_zero_budget_reads_nothing_and_keeps_the_cursor() {
        let mut catalog = ModelCatalog::new();
        let mut listing = FakeListing::new(10, 100);
        let report = refresh_catalog(
            &mut catalog,
            &mut listing,
            &ScanBudget {
                max_pages: 0,
                max_items: 10,
            },
            Some("page-7"),
        );
        assert!(report.budget_reached);
        assert_eq!(listing.calls, 0, "no page was read");
        assert_eq!(report.next_cursor, Some("page-7".to_string()));
    }

    #[test]
    fn duplicate_rows_across_pages_merge_not_hide() {
        // The same (provider, model) row on two pages: one entry, merged
        // — the model stays visible, no duplicate, no disappearance.
        struct Doubled;
        impl CatalogFetcher for Doubled {
            fn fetch(&mut self, cursor: Option<&str>) -> Option<CatalogPage> {
                match cursor {
                    None => Some(CatalogPage {
                        entries: vec![entry(
                            "p",
                            "shared",
                            Presence::Value(vec![EffortLevel::Low]),
                        )],
                        next_cursor: Some("next".into()),
                    }),
                    Some(_) => Some(CatalogPage {
                        entries: vec![ModelEntry {
                            capabilities: Presence::Value(vec!["thinking-budget".into()]),
                            ..ModelEntry::new("p", "shared")
                        }],
                        next_cursor: None,
                    }),
                }
            }
        }
        let mut catalog = ModelCatalog::new();
        let report = refresh_catalog(&mut catalog, &mut Doubled, &ScanBudget::bounded(), None);
        assert!(!report.budget_reached);
        assert_eq!(catalog.len(), 1, "the duplicate rows are one entry");
        let shared = catalog.get("p", "shared").unwrap();
        assert_eq!(shared.efforts, Presence::Value(vec![EffortLevel::Low]));
        assert_eq!(
            shared.capabilities,
            Presence::Value(vec!["thinking-budget".into()])
        );
    }

    // --------------------------------------------------------- locking

    #[test]
    fn only_one_replica_performs_the_refresh() {
        // Two replicas and one provider: the first to take the lock
        // reads the listing; the second, having found the lock held,
        // makes no provider call at all (issue #105).
        #[derive(Default)]
        struct CountingFetcher {
            calls: usize,
        }
        impl CatalogFetcher for CountingFetcher {
            fn fetch(&mut self, _cursor: Option<&str>) -> Option<CatalogPage> {
                self.calls += 1;
                Some(CatalogPage {
                    entries: vec![],
                    next_cursor: None,
                })
            }
        }
        let mut lock = MemoryRefreshLock::default();
        let mut replica_one_fetcher = CountingFetcher::default();
        let mut replica_two_fetcher = CountingFetcher::default();

        let one = lock.try_acquire("replica-1");
        assert!(one.is_some(), "the first replica takes the lock");
        let two = lock.try_acquire("replica-2");
        assert!(two.is_none(), "the second finds it held");
        // Each replica's cycle takes the lock first and refreshes only
        // when it holds it — the shape `spiral_store::catalog`'s file
        // lock wraps. Replica two, having found the lock held, makes
        // no provider call at all (issue #105).
        let mut catalog_one = ModelCatalog::new();
        refresh_catalog(
            &mut catalog_one,
            &mut replica_one_fetcher,
            &ScanBudget::bounded(),
            None,
        );
        let mut catalog_two = ModelCatalog::new();
        let two_held = lock.try_acquire("replica-2").is_some();
        if two_held {
            refresh_catalog(
                &mut catalog_two,
                &mut replica_two_fetcher,
                &ScanBudget::bounded(),
                None,
            );
        }
        assert_eq!(replica_one_fetcher.calls, 1);
        assert_eq!(
            replica_two_fetcher.calls, 0,
            "no provider call for the skipped refresh"
        );

        // Releasing lets the next replica in; a foreign ticket does not.
        let mut lock_two = MemoryRefreshLock::default();
        let ticket = lock_two.try_acquire("replica-1").unwrap();
        lock_two.release(RefreshTicket {
            holder: "replica-9".into(),
        });
        assert_eq!(lock_two.holder(), Some("replica-1".to_string()));
        lock_two.release(ticket);
        assert_eq!(lock_two.holder(), None);
        assert!(lock_two.try_acquire("replica-2").is_some());
    }

    // --------------------------------------------------------- efforts

    #[test]
    fn a_supported_request_applies_and_an_unsupported_one_wins_the_downgrade() {
        let listed = ModelEntry {
            efforts: Presence::Value(vec![
                EffortLevel::Minimal,
                EffortLevel::Low,
                EffortLevel::Medium,
            ]),
            ..ModelEntry::new("p", "m")
        };
        // Supported: applied as named.
        assert_eq!(
            check_effort(
                Some(&listed),
                Some(EffortLevel::Medium),
                EffortPolicy::Downgrade
            ),
            EffortDecision::Applied {
                requested: Some(EffortLevel::Medium),
                applied: Some(EffortLevel::Medium),
            }
        );
        // Unsupported, lower levels listed: the greatest below, warned.
        let decision = check_effort(
            Some(&listed),
            Some(EffortLevel::High),
            EffortPolicy::Downgrade,
        );
        assert_eq!(decision.applied(), Some(EffortLevel::Medium));
        assert!(decision.is_downgraded());
        let warning = decision.warning().unwrap();
        assert!(
            warning.contains("high") && warning.contains("medium"),
            "{warning}"
        );
        // …and the strict policy rejects the same request.
        let rejected = check_effort(Some(&listed), Some(EffortLevel::High), EffortPolicy::Reject);
        assert_eq!(rejected.applied(), None);
        assert!(
            !rejected.is_downgraded(),
            "the check failed, not downgraded"
        );
        assert!(rejected.warning().unwrap().contains("does not list"));

        // Nothing at or below: the override is dropped, warned.
        let high_only = ModelEntry {
            efforts: Presence::Value(vec![EffortLevel::High]),
            ..ModelEntry::new("p", "m")
        };
        let dropped = check_effort(
            Some(&high_only),
            Some(EffortLevel::Minimal),
            EffortPolicy::Downgrade,
        );
        assert_eq!(dropped.applied(), None);
        assert!(dropped.is_downgraded());

        // No request: nothing asked, nothing rejected — every policy.
        assert_eq!(
            check_effort(None, None, EffortPolicy::Reject),
            EffortDecision::Applied {
                requested: None,
                applied: None
            }
        );
    }

    #[test]
    fn unknown_and_blank_models_never_send_a_level_but_reject_under_reject() {
        // An unknown model: the level is dropped (with the warning) under
        // Downgrade, and rejected (failed) under Reject.
        let unknown: Option<&ModelEntry> = None;
        let downgraded = check_effort(unknown, Some(EffortLevel::High), EffortPolicy::Downgrade);
        assert_eq!(
            downgraded.applied(),
            None,
            "an unknown model runs level-free"
        );
        assert!(downgraded.is_downgraded());
        assert!(downgraded.warning().unwrap().contains("cannot prove"));
        assert!(
            !check_effort(unknown, Some(EffortLevel::High), EffortPolicy::Reject).is_downgraded(),
            "the strict policy fails the check instead"
        );
        assert_eq!(
            check_effort(unknown, Some(EffortLevel::High), EffortPolicy::Reject).applied(),
            None
        );
        // Blank (null/absent) models read the same: nothing provable.
        let blank = ModelEntry::new("p", "m");
        assert_eq!(
            check_effort(
                Some(&blank),
                Some(EffortLevel::Low),
                EffortPolicy::Downgrade
            )
            .applied(),
            None
        );
        let null = ModelEntry {
            efforts: Presence::Null,
            ..ModelEntry::new("p", "m")
        };
        assert_eq!(
            check_effort(Some(&null), Some(EffortLevel::Low), EffortPolicy::Downgrade).applied(),
            None
        );
        // And with no request at all, a blank model is a no-op.
        assert_eq!(
            check_effort(Some(&null), None, EffortPolicy::Reject),
            EffortDecision::Applied {
                requested: None,
                applied: None
            }
        );
    }

    #[test]
    fn a_fallback_transition_rechecks_the_model_actually_used() {
        // The operator saved `high` for both models of the chain; the
        // catalog proves high for the first, medium for the second. The
        // execution-time walk re-checks per model (issue #105: the model
        // actually used differs from the one validated).
        let mut catalog = ModelCatalog::new();
        catalog.merge_insert(ModelEntry {
            efforts: Presence::Value(vec![EffortLevel::Medium, EffortLevel::High]),
            ..ModelEntry::new("p", "alpha")
        });
        catalog.merge_insert(ModelEntry {
            efforts: Presence::Value(vec![EffortLevel::Low, EffortLevel::Medium]),
            ..ModelEntry::new("p", "beta")
        });
        let mut saved = BTreeMap::new();
        saved.insert("p/alpha".to_string(), EffortLevel::High);
        saved.insert("p/beta".to_string(), EffortLevel::High);
        let chain: Vec<String> = vec!["p/alpha".into(), "p/beta".into()];
        let enforced = enforce_chain(Some(&catalog), &chain, &saved, EffortPolicy::Downgrade);
        assert_eq!(enforced.len(), 2);
        // Attempt 0: the validated request, applied as saved.
        assert_eq!(
            enforced[0].decision,
            EffortDecision::Applied {
                requested: Some(EffortLevel::High),
                applied: Some(EffortLevel::High),
            }
        );
        // The fallback: re-checked, downgraded to beta's own answer.
        assert!(enforced[1].decision.is_downgraded());
        assert_eq!(enforced[1].decision.applied(), Some(EffortLevel::Medium));
        assert!(enforced[1].decision.warning().unwrap().contains("medium"));
        // The empty chain entry (opencode's default) is unknown: level
        // dropped, and the walk survives it.
        let with_default: Vec<String> = vec!["p/alpha".into(), String::new()];
        let enforced = enforce_chain(
            Some(&catalog),
            &with_default,
            &saved,
            EffortPolicy::Downgrade,
        );
        assert_eq!(enforced[1].decision.applied(), None);
    }

    // --------------------------------------------------- saved settings

    #[test]
    fn saved_rows_survive_a_model_that_left_the_catalog_listing() {
        // The provider's current listing has moved on; the operator's
        // saved config for the departed model stays visible (issue #105:
        // never silently dropped).
        let mut saved = BTreeMap::new();
        saved.insert("p/gone".to_string(), "high".to_string());
        saved.insert("p/s".to_string(), "low".to_string());
        saved.insert("p/typo".to_string(), "sideways".to_string());
        let mut catalog = ModelCatalog::new();
        catalog.merge_insert(entry("p", "s", Presence::Value(vec![EffortLevel::Low])));
        let rows = saved_effort_rows(&saved, &catalog.model_refs());
        assert_eq!(rows.len(), 3, "every saved config is shown");
        let gone = &rows[0];
        assert_eq!(gone.model, "p/gone");
        assert_eq!(gone.effort_name, "high");
        assert!(
            !gone.listed,
            "its model is not in the listing — still shown"
        );
        assert!(rows[1].listed, "the listed model's row is marked listed");
        let typo = &rows[2];
        assert_eq!(
            typo.effort_name, "sideways",
            "an unparseable level stays as itself"
        );
        assert!(!typo.listed);
    }

    // ------------------------------------------------------------ refs

    #[test]
    fn model_refs_parse_the_chain_shape_and_reject_the_rest() {
        assert_eq!(
            parse_model_ref("ollama-cloud/glm-5.3-flash:cloud"),
            Some(("ollama-cloud", "glm-5.3-flash:cloud"))
        );
        assert_eq!(parse_model_ref("/model"), None);
        assert_eq!(parse_model_ref("provider/"), None);
        assert_eq!(parse_model_ref("bare"), None);
        assert_eq!(parse_model_ref(""), None);
        let mut catalog = ModelCatalog::new();
        catalog.merge_insert(entry("p", "m", Presence::Value(vec![])));
        assert!(catalog.get_ref("p/m").is_some());
        assert!(catalog.get_ref("").is_none());
        assert!(catalog.get_ref("p/other").is_none());
    }

    // --------------------------------------------------- source switch

    fn switch_catalog() -> ModelCatalog {
        let mut catalog = ModelCatalog::new();
        catalog.merge_insert(ModelEntry {
            efforts: Presence::Value(vec![EffortLevel::Low, EffortLevel::Medium]),
            ..ModelEntry::new("prov-b", "model-b")
        });
        catalog.merge_insert(ModelEntry {
            efforts: Presence::Value(vec![EffortLevel::Minimal]),
            default_effort: Presence::Value(EffortLevel::Minimal),
            ..ModelEntry::new("prov-c", "model-c")
        });
        catalog.merge_insert(entry(
            "prov-d",
            "model-d",
            Presence::Value(vec![EffortLevel::Minimal]),
        ));
        catalog
    }

    #[test]
    fn a_compatible_level_is_preserved_across_a_source_switch() {
        let catalog = switch_catalog();
        let plan = plan_source_switch(
            Some(&catalog),
            "prov-a/model-a",
            "prov-b/model-b",
            Some("low"),
        );
        assert_eq!(plan.from, "prov-a/model-a");
        assert_eq!(plan.to, "prov-b/model-b");
        assert_eq!(plan.preserved, Some(EffortLevel::Low));
        assert_eq!(plan.reset, None);
        assert_eq!(plan.note, "");
        assert!(!plan.is_changed(), "a preserved setting is not a change");
    }

    #[test]
    fn an_unsupported_level_resets_to_the_destination_default() {
        let catalog = switch_catalog();
        // model-c supports only `minimal` and proves `minimal` as its
        // default: the carried `high` resets to it (issue #258).
        let plan = plan_source_switch(
            Some(&catalog),
            "prov-a/model-a",
            "prov-c/model-c",
            Some("high"),
        );
        assert_eq!(plan.preserved, None);
        assert_eq!(plan.reset, Some(EffortLevel::Minimal));
        assert!(plan.is_changed());
        assert!(plan.note.contains("minimal"), "the note names the reset");
        assert!(plan.note.contains("prov-c/model-c"));
    }

    #[test]
    fn an_unsupported_level_without_a_provable_default_is_dropped() {
        let catalog = switch_catalog();
        let plan = plan_source_switch(
            Some(&catalog),
            "prov-a/model-a",
            "prov-d/model-d",
            Some("high"),
        );
        assert_eq!(plan.preserved, None, "carried, not proven — dropped");
        assert_eq!(plan.reset, None, "no default listed — nothing to reset to");
        assert!(plan.is_changed());
        assert!(plan.note.contains("dropped"));
    }

    #[test]
    fn a_level_no_catalog_can_prove_is_dropped_never_carried() {
        // The destination is not in the listing at all (issue #258):
        // an unvalidated carry would fail the run before it starts.
        let catalog = switch_catalog();
        let plan = plan_source_switch(
            Some(&catalog),
            "prov-a/model-a",
            "prov-x/model-x",
            Some("high"),
        );
        assert_eq!(plan.preserved, None);
        assert_eq!(plan.reset, None);
        assert!(plan.is_changed());
        // And the no-catalog case answers the same — never a carry.
        let plan = plan_source_switch(None, "prov-a/model-a", "prov-b/model-b", Some("high"));
        assert_eq!(plan.preserved, None);
        assert!(plan.is_changed());
    }

    #[test]
    fn a_null_or_absent_effort_list_proves_nothing_so_the_level_is_dropped() {
        let mut catalog = ModelCatalog::new();
        let null = ModelEntry {
            efforts: Presence::Null,
            ..ModelEntry::new("prov-n", "model-n")
        };
        catalog.merge_insert(null.clone());
        let plan = plan_source_switch(
            Some(&catalog),
            "prov-a/model-a",
            "prov-n/model-n",
            Some("low"),
        );
        assert_eq!(plan.preserved, None);
        assert!(plan.is_changed());
        // Absent is a third state, not null's twin (issue #105): the
        // same answer.
        catalog.merge_insert(ModelEntry {
            efforts: Presence::Absent,
            ..null
        });
        let plan = plan_source_switch(
            Some(&catalog),
            "prov-a/model-a",
            "prov-n/model-n",
            Some("low"),
        );
        assert_eq!(plan.preserved, None);
    }

    #[test]
    fn a_switch_with_no_saved_level_or_no_move_is_a_no_op() {
        let catalog = switch_catalog();
        // No level saved: nothing to validate, nothing changed.
        let plan = plan_source_switch(Some(&catalog), "prov-a/model-a", "prov-b/model-b", None);
        assert!(!plan.is_changed());
        assert_eq!(plan.preserved, None);
        // Unparseable saved name: not guessed about, unchanged.
        let plan = plan_source_switch(
            Some(&catalog),
            "prov-a/model-a",
            "prov-b/model-b",
            Some("sideways"),
        );
        assert!(!plan.is_changed());
        // Destination empty or the same source: not a switch at all.
        let plan = plan_source_switch(Some(&catalog), "prov-a/model-a", "", Some("high"));
        assert!(!plan.is_changed());
        let plan = plan_source_switch(
            Some(&catalog),
            "prov-a/model-a",
            "prov-a/model-a",
            Some("high"),
        );
        assert!(!plan.is_changed());
    }
}
