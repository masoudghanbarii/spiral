//! spiral_core::model_fallback - the dispatch-time resolution of the
//! factory's model chain (issue #254). The chain `factory.toml` declares
//! (`factory.models.chain`) is the *declaration*; what a run actually
//! walks is its resolved dispatch plan, and until now nothing resolved
//! it: the runner walked the raw entries positionally, with no funding
//! route attached, no normalization of legacy bare model names, no
//! priority order beyond file order, and no named handling of an
//! explicit model selection.
//!
//! The planner is pure (ADR-0001 D2): take the declared chain, the
//! providers' funding-route table and the legacy alias table, return the
//! entries of the dispatch plan - each entry the canonical model text,
//! the funding route the attempt dispatches through
//! ([`Route`]) and how it entered the plan ([`Origin`]):
//!
//!   - priority order is the chain's order, with every resolved entry
//!     appearing once - a model reached twice by two spellings
//!     dispatches once, at its first (highest-priority) position;
//!   - an explicit selection ([`plan`]'s `explicit`) is the whole plan:
//!     one [`Origin::Explicit`] entry, the chain not walked at all - an
//!     operator's pinned model is never silently rerouted down the
//!     chain, and an explicit selection that resolves to nothing is one
//!     error, never a silent fallback;
//!   - the funding route of an entry comes from the providers' routes
//!     table (`factory.models.routes`, keyed by the `provider/model`
//!     ref's provider part); a provider the table does not name is
//!     hosted; the empty entry (the builder's default model) is the
//!     default route;
//!   - a legacy bare name (no `/`) resolves through the aliases table
//!     (`factory.models.aliases`), one hop at a time, cycles and dead
//!     ends named errors; a bare chain entry with no alias dispatches
//!     as written (hosted) - history is tolerated, an explicit
//!     selection is not.
//!
//! Every problem is an error the whole plan refuses: [`plan`] never
//! returns a partly-resolved plan, so config validation
//! (`factory::validate`) and the runner's wiring share one resolution
//! and one failure surface. The route is dispatch metadata: it names
//! the funding path the attempt rides (the subscription proxy, the
//! bring-your-own-key provider, the hosted API), and the `models plan`
//! command surfaces the resolved document for operators.

use crate::factory::Models;
use std::collections::{BTreeMap, HashSet};

// ------------------------------------------------------------- routes

/// The funding route one dispatch attempt rides (issue #254): the
/// provider's credential path, resolved from `factory.models.routes` at
/// dispatch time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// A member's subscription, through the credential proxy's lease
    /// (`spiral credproxy serve`).
    Subscription,
    /// The provider's hosted API, the ambient credential the runner
    /// carries - the default when the routes table does not name the
    /// provider.
    Hosted,
    /// Bring-your-own-key or local compute: the provider runs under a
    /// key or a machine the operator owns.
    Byok,
    /// The builder's default model (the empty chain entry): no
    /// provider, the agent's own default invocation.
    Default,
}

impl Route {
    /// The lowercase name the config table and the JSON plan spell the
    /// route with.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Route::Subscription => "subscription",
            Route::Hosted => "hosted",
            Route::Byok => "byok",
            Route::Default => "default",
        }
    }

    /// One `models.routes` value, case-insensitively; `None` names no
    /// route - a value the config validator refuses.
    #[must_use]
    pub fn parse(text: &str) -> Option<Route> {
        match text.to_ascii_lowercase().as_str() {
            "subscription" => Some(Route::Subscription),
            "hosted" => Some(Route::Hosted),
            "byok" => Some(Route::Byok),
            _ => None,
        }
    }
}

/// How one entry entered the dispatch plan (issue #254).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// The chain's first entry - the primary attempt.
    Primary,
    /// A later chain entry, walked when an earlier one failed.
    Fallback,
    /// The explicit selection: the whole plan, the chain not walked.
    Explicit,
}

impl Origin {
    /// The lowercase name the JSON plan spells the origin with.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Primary => "primary",
            Origin::Fallback => "fallback",
            Origin::Explicit => "explicit",
        }
    }
}

/// One resolved dispatch attempt: the model text the invocation carries
/// (empty = the builder's default model), the funding route and the
/// entry's origin. Priority is the plan's order; equal model texts
/// never appear twice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanEntry {
    /// The model text the attempt dispatches (a `provider/model` ref,
    /// a tolerated legacy name as written, or `""` - the default).
    pub model: String,
    /// The funding route the attempt rides.
    pub route: Route,
    /// How the entry entered the plan.
    pub origin: Origin,
}

// -------------------------------------------------------------- errors

/// Why a model chain cannot resolve into a dispatch plan. Every variant
/// names the offending text - the whole plan refuses, nothing is partly
/// resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    /// No explicit selection and an empty chain: the factory would
    /// dispatch no model.
    EmptyChain,
    /// A `models.routes` value that is none of `subscription`/`hosted`/
    /// `byok` (case-insensitive).
    UnknownRoute { provider: String, text: String },
    /// A chain entry that is neither the empty default, a
    /// `provider/model` ref with both parts, nor a resolvable legacy
    /// name - e.g. `"/x"` or `"a/"`.
    BadRef { text: String },
    /// A legacy name whose alias chain never terminates.
    AliasCycle { name: String },
    /// A `models.aliases` value that is empty.
    EmptyAlias { name: String },
    /// An explicit selection naming a bare legacy model with no alias -
    /// refused, never silently rerouted to the chain.
    ExplicitUnresolved { text: String },
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlanError::EmptyChain => {
                write!(f, "models.chain dispatches no model - the chain is empty")
            }
            PlanError::UnknownRoute { provider, text } => write!(
                f,
                "models.routes for {provider:?} is {text:?} - one of subscription/hosted/byok"
            ),
            PlanError::BadRef { text } => write!(
                f,
                "model entry {text:?} is not the empty default, a provider/model \
                 ref with both parts, or a resolvable legacy name"
            ),
            PlanError::AliasCycle { name } => {
                write!(f, "models.aliases for {name:?} cycles and never resolves")
            }
            PlanError::EmptyAlias { name } => {
                write!(f, "models.aliases for {name:?} is empty")
            }
            PlanError::ExplicitUnresolved { text } => write!(
                f,
                "explicit model selection {text:?} is a legacy name with no alias - \
                 name it as provider/model or give models.aliases an entry"
            ),
        }
    }
}

// --------------------------------------------------------------- plan

/// The dispatch plan of a factory's model configuration (issue #254):
/// the declared chain resolved - normalized, deduplicated in priority
/// order, every entry stamped with its funding route - or the explicit
/// selection standing alone. An empty chain is an error without an
/// explicit selection and irrelevant with one; a failed resolution
/// never returns a partial plan.
///
/// The providers' routes are the raw config table (`factory.models.
/// routes`: `provider → one of subscription/hosted/byok`, case-
/// insensitive); an unknown value is one error naming the provider.
/// The aliases are the raw config table (`factory.models.aliases`:
/// `legacy name → the canonical ref it is spelled as`).
pub fn plan(
    chain: &[String],
    explicit: Option<&str>,
    routes: &BTreeMap<String, String>,
    aliases: &BTreeMap<String, String>,
) -> Result<Vec<PlanEntry>, PlanError> {
    if let Some(text) = explicit {
        let entry = resolve_entry(text, routes, aliases, true)?;
        return Ok(vec![PlanEntry {
            origin: Origin::Explicit,
            ..entry
        }]);
    }
    if chain.is_empty() {
        return Err(PlanError::EmptyChain);
    }
    let mut plan: Vec<PlanEntry> = Vec::with_capacity(chain.len());
    for (i, text) in chain.iter().enumerate() {
        let mut entry = resolve_entry(text, routes, aliases, false)?;
        entry.origin = if i == 0 {
            Origin::Primary
        } else {
            Origin::Fallback
        };
        // Priority order with one entry per resolved model: a model two
        // spellings reach dispatches once, at its first position - a
        // failed model is never retried under a second spelling.
        if plan.iter().any(|seen| seen.model == entry.model) {
            continue;
        }
        plan.push(entry);
    }
    Ok(plan)
}

/// The dispatch plan of the factory's `[models]` table (issue #254):
/// [`plan`] over the declared chain and the raw routes/aliases tables.
/// The resolution the runner's wiring and the config validation share.
pub fn dispatch(models: &Models) -> Result<Vec<PlanEntry>, PlanError> {
    plan(
        &active_chain(&models.chain, &models.paused),
        None,
        &models.routes,
        &models.aliases,
    )
}

/// The saved chain without its paused entries (issue #5115), in saved
/// order. Every dispatch resolves from the head of this list, so a paused
/// entry is back in its old place the moment it is unpaused.
#[must_use]
pub fn active_chain(chain: &[String], paused: &[String]) -> Vec<String> {
    chain
        .iter()
        .filter(|entry| !paused.contains(entry))
        .cloned()
        .collect()
}

/// The model texts of a plan, in priority order - the chain the runner
/// walks ([`spiral_core::runner::next_model`] semantics, attempt N on
/// entry N).
#[must_use]
pub fn models_of_plan(plan: &[PlanEntry]) -> Vec<String> {
    plan.iter().map(|entry| entry.model.clone()).collect()
}

/// One chain entry resolved: the canonical text and its funding route.
/// `explicit` is the posture: an unresolved legacy name is an error for
/// an explicit selection and tolerated for a declared chain entry (the
/// entry dispatches as written, hosted) - history is tolerated, an
/// operator's pick is not.
fn resolve_entry(
    text: &str,
    routes: &BTreeMap<String, String>,
    aliases: &BTreeMap<String, String>,
    explicit: bool,
) -> Result<PlanEntry, PlanError> {
    if text.is_empty() {
        return Ok(PlanEntry {
            model: String::new(),
            route: Route::Default,
            origin: Origin::Primary,
        });
    }
    if text.contains('/') {
        return resolve_ref(text, routes);
    }
    // A legacy bare name: resolve through the aliases, one hop at a
    // time, cycles bounded by a visited set; the terminal is a ref (its
    // provider routes it) or whatever bare name the chain never aliases
    // (dispatched as written, hosted).
    let mut name = text.to_owned();
    let mut visited: HashSet<String> = HashSet::new();
    for _ in 0..ALIAS_HOP_LIMIT {
        if name.contains('/') {
            return resolve_ref(&name, routes);
        }
        if !visited.insert(name.clone()) {
            return Err(PlanError::AliasCycle {
                name: text.to_owned(),
            });
        }
        let Some(next) = aliases.get(name.as_str()) else {
            if explicit {
                return Err(PlanError::ExplicitUnresolved {
                    text: text.to_owned(),
                });
            }
            // A bare chain entry nobody aliases: legacy, dispatched as
            // written, hosted.
            return Ok(PlanEntry {
                model: name,
                route: Route::Hosted,
                origin: Origin::Primary,
            });
        };
        if next.is_empty() {
            return Err(PlanError::EmptyAlias { name });
        }
        name = next.clone();
    }
    Err(PlanError::AliasCycle {
        name: text.to_owned(),
    })
}

/// A `provider/model` ref resolved to its entry: both parts non-empty
/// (a degenerate ref is one error), the provider's routes-table entry
/// its funding route (an unnamed provider is hosted, an unknown value
/// is one error naming the provider).
fn resolve_ref(text: &str, routes: &BTreeMap<String, String>) -> Result<PlanEntry, PlanError> {
    let Some((provider, model)) = crate::capabilities::parse_model_ref(text) else {
        return Err(PlanError::BadRef {
            text: text.to_owned(),
        });
    };
    let route = match routes.get(provider) {
        Some(text) => {
            let Some(route) = Route::parse(text) else {
                return Err(PlanError::UnknownRoute {
                    provider: provider.to_owned(),
                    text: text.clone(),
                });
            };
            route
        }
        None => Route::Hosted,
    };
    Ok(PlanEntry {
        model: format!("{provider}/{model}"),
        route,
        origin: Origin::Primary,
    })
}

/// How many alias hops one bare name may take before the resolution
/// names it a cycle (deeper chains read like loops, not spellings).
const ALIAS_HOP_LIMIT: usize = 8;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::Models;

    /// A raw config table out of `(&key, &value)` pairs.
    fn table(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    /// A chain entry resolved in tests: the texts in priority order.
    fn resolved_texts(plan: &[PlanEntry]) -> Vec<String> {
        plan.iter().map(|entry| entry.model.clone()).collect()
    }

    #[test]
    fn the_chain_resolves_in_priority_order_with_routes() {
        // The chain's order is the priority order; the first entry
        // dispatches as the primary attempt, the rest as fallbacks;
        // every entry carries its provider's route, the empty entry
        // the builder default's.
        let chain = vec![
            "ollama-cloud/glm-5.3-flash:cloud".to_owned(),
            "b/y".to_owned(),
            String::new(),
        ];
        let entries = match plan(
            &chain,
            None,
            &table(&[("ollama-cloud", "subscription")]),
            &table(&[]),
        ) {
            Ok(entries) => entries,
            Err(e) => panic!("the chain resolves: {e}"),
        };
        assert_eq!(
            resolved_texts(&entries)[0],
            "ollama-cloud/glm-5.3-flash:cloud"
        );
        assert_eq!(entries[0].route, Route::Subscription);
        assert_eq!(entries[0].origin, Origin::Primary);
        assert_eq!(entries[1].model, "b/y");
        assert_eq!(
            entries[1].route,
            Route::Hosted,
            "an unnamed provider is hosted"
        );
        assert_eq!(entries[1].origin, Origin::Fallback);
        assert_eq!(entries[2].model, "");
        assert_eq!(entries[2].route, Route::Default);
    }

    #[test]
    fn a_model_two_spellings_reach_never_dispatches_twice() {
        // A legacy alias resolving to the primary's ref collapses onto
        // it: one dispatch, at the primary's position.
        let chain = vec!["a/x".to_owned(), "q".to_owned()];
        let aliases = table(&[("q", "a/x")]);
        let entries = match plan(&chain, None, &BTreeMap::new(), &aliases) {
            Ok(entries) => entries,
            Err(e) => panic!("the chain resolves: {e}"),
        };
        assert_eq!(resolved_texts(&entries), vec!["a/x".to_owned()]);
        assert_eq!(entries[0].origin, Origin::Primary);
    }

    #[test]
    fn the_explicit_selection_stands_without_the_chain() {
        // An explicit selection is the whole plan: one entry, the chain
        // not walked; its provider's route rides it, and an empty chain
        // with an explicit selection resolves.
        let entries = match plan(
            &[],
            Some("llamacpp/qwen4"),
            &table(&[("llamacpp", "byok")]),
            &table(&[]),
        ) {
            Ok(entries) => entries,
            Err(e) => panic!("the selection resolves: {e}"),
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].model, "llamacpp/qwen4");
        assert_eq!(entries[0].route, Route::Byok);
        assert_eq!(entries[0].origin, Origin::Explicit);

        // The empty text is the builder default, chosen explicitly.
        let entries = match plan(
            &["a/x".to_owned()],
            Some(""),
            &BTreeMap::new(),
            &BTreeMap::new(),
        ) {
            Ok(entries) => entries,
            Err(e) => panic!("the selection resolves: {e}"),
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].model, "");
        assert_eq!(entries[0].route, Route::Default);
    }

    #[test]
    fn an_explicit_legacy_name_resolves_through_the_alias_or_refuses() {
        // Aliased: the canonical ref the alias names.
        let aliases = table(&[("qwen4", "llamacpp/qwen4")]);
        let entries = match plan(&[], Some("qwen4"), &BTreeMap::new(), &aliases) {
            Ok(entries) => entries,
            Err(e) => panic!("the aliased selection resolves: {e}"),
        };
        assert_eq!(resolved_texts(&entries), vec!["llamacpp/qwen4".to_owned()]);

        // Unaliased: refused, never silently rerouted down the chain.
        assert_eq!(
            plan(
                &["a/x".to_owned()],
                Some("qwen5"),
                &BTreeMap::new(),
                &BTreeMap::new()
            ),
            Err(PlanError::ExplicitUnresolved {
                text: "qwen5".to_owned()
            })
        );

        // The same bare name inside a declared chain is tolerated
        // (history): dispatched as written, hosted.
        let entries = match plan(
            &["qwen5".to_owned()],
            None,
            &BTreeMap::new(),
            &BTreeMap::new(),
        ) {
            Ok(entries) => entries,
            Err(e) => panic!("the legacy entry passes through: {e}"),
        };
        assert_eq!(entries[0].model, "qwen5");
        assert_eq!(entries[0].route, Route::Hosted);
    }

    #[test]
    fn every_resolution_problem_is_named() {
        // An unknown route value names the provider and the text.
        assert_eq!(
            plan(
                &["a/x".to_owned()],
                None,
                &table(&[("a", "byo-key")]),
                &BTreeMap::new()
            ),
            Err(PlanError::UnknownRoute {
                provider: "a".to_owned(),
                text: "byo-key".to_owned()
            })
        );
        // A degenerate ref (either part empty) is not usable.
        assert_eq!(
            plan(&["a/".to_owned()], None, &BTreeMap::new(), &BTreeMap::new()),
            Err(PlanError::BadRef {
                text: "a/".to_owned()
            })
        );
        // An alias cycle never resolves, named from the entry text.
        let aliases = table(&[("q", "r"), ("r", "q")]);
        assert_eq!(
            plan(&["q".to_owned()], None, &BTreeMap::new(), &aliases),
            Err(PlanError::AliasCycle {
                name: "q".to_owned()
            })
        );
        // An empty alias value is refused before the resolution.
        assert_eq!(
            plan(
                &["q".to_owned()],
                None,
                &BTreeMap::new(),
                &table(&[("q", "")])
            ),
            Err(PlanError::EmptyAlias {
                name: "q".to_owned()
            })
        );
        // An empty chain without an explicit selection dispatches
        // nothing.
        assert_eq!(
            plan(&[], None, &BTreeMap::new(), &BTreeMap::new()),
            Err(PlanError::EmptyChain)
        );
    }

    #[test]
    fn the_route_names_parse_case_insensitively() {
        assert_eq!(Route::parse("subscription"), Some(Route::Subscription));
        assert_eq!(Route::parse("Hosted"), Some(Route::Hosted));
        assert_eq!(Route::parse("BYOK"), Some(Route::Byok));
        assert!(
            Route::parse("subscription ").is_none(),
            "trailing space is no route"
        );
        assert!(
            Route::parse("default").is_none(),
            "a route table never names the default"
        );
        assert_eq!(Route::Subscription.as_str(), "subscription");
        assert_eq!(Origin::Explicit.as_str(), "explicit");
    }

    #[test]
    fn the_messages_carry_the_text_they_name() {
        let error = PlanError::UnknownRoute {
            provider: "a".to_owned(),
            text: "nope".to_owned(),
        };
        let text = error.to_string();
        assert!(text.contains('a') && text.contains("nope"), "{text:?}");
        assert!(
            PlanError::ExplicitUnresolved {
                text: "qwen5".to_owned()
            }
            .to_string()
            .contains("models.aliases"),
            "the message names the fix"
        );
    }

    #[test]
    fn the_dispatch_helpers_read_the_models_table() {
        // The whole `[models]` table resolves in one call: the chain
        // the runner walks is the texts of the plan, in priority
        // order.
        let models = Models {
            paused: Vec::new(),
            verify: Vec::new(),
            chain: vec![
                "ollama-cloud/glm-5.3-flash:cloud".to_owned(),
                "llamacpp/qwen4".to_owned(),
            ],
            efforts: BTreeMap::new(),
            effort: None,
            advisor: None,
            advisors: BTreeMap::new(),
            routes: table(&[("ollama-cloud", "Subscription"), ("llamacpp", "byok")]),
            aliases: BTreeMap::new(),
        };
        let entries = match dispatch(&models) {
            Ok(entries) => entries,
            Err(e) => panic!("the table dispatches: {e}"),
        };
        assert_eq!(entries[0].route, Route::Subscription);
        assert_eq!(
            models_of_plan(&entries),
            vec![
                "ollama-cloud/glm-5.3-flash:cloud".to_owned(),
                "llamacpp/qwen4".to_owned()
            ]
        );
    }

    #[test]
    fn a_paused_entry_keeps_its_place_and_dispatch_starts_at_the_head() {
        let mut models = Models {
            chain: vec!["a/x".into(), "b/y".into(), "c/z".into()],
            paused: vec!["a/x".into()],
            verify: Vec::new(),
            efforts: BTreeMap::new(),
            effort: None,
            advisor: None,
            advisors: BTreeMap::new(),
            routes: BTreeMap::new(),
            aliases: BTreeMap::new(),
        };
        let walk = |models: &Models| dispatch(models).map(|p| models_of_plan(&p));
        assert_eq!(walk(&models), Ok(vec!["b/y".into(), "c/z".into()]));
        // Reordering the saved list changes what goes first.
        models.chain.swap(1, 2);
        assert_eq!(walk(&models), Ok(vec!["c/z".into(), "b/y".into()]));
        // Unpaused, it is back at the head with no reorder.
        models.paused.clear();
        assert_eq!(
            walk(&models),
            Ok(vec!["a/x".into(), "c/z".into(), "b/y".into()])
        );
        models.paused = models.chain.clone();
        assert_eq!(walk(&models), Err(PlanError::EmptyChain));
    }
}
