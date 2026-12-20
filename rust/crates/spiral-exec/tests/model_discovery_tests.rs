//! spiral-exec's model discovery integration tests (issue #352): the
//! probe layer, the discovery cache and the fallback ordering wired
//! together against a mock provider. No test touches the network —
//! every transport is a scripted [`FakeHttpTransport`], every clock a
//! `now_secs` parameter (ADR-0001 D2). The point of this file is the
//! seams: probe → cache → liveness ordering, including the event-driven
//! invalidation a connection change triggers.

use spiral_core::model_discovery::{
    liveness_of, ordered_models, ModelDiscoveryCache, Provider, ProviderAuth, ProviderKind,
};
use spiral_core::model_fallback::{models_of_plan, Origin, PlanEntry, Route};
use spiral_exec::model_discovery::probe;
use spiral_exec::sandbox_http::{FakeHttpTransport, HttpResponse};

/// A local (tags-dialect) provider at `url`.
fn local(name: &str, url: &str) -> Provider {
    Provider {
        name: name.to_string(),
        url: url.to_string(),
        kind: ProviderKind::Local,
        auth: ProviderAuth::None,
        probe_interval_secs: 300,
    }
}

/// A remote (models-dialect) provider at `url`.
fn remote(name: &str, url: &str) -> Provider {
    Provider {
        name: name.to_string(),
        url: url.to_string(),
        kind: ProviderKind::Remote,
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

/// The mock provider's tags answer: three identifiers, namespaced ones
/// included whole (issue #352's robustness rule).
const TAGS_BODY: &str = r#"{"models":[
  {"name":"llama3:70b-instruct-q4","parameter_size":"70B"},
  {"name":"vendor/namespace/model@2025","parameter_size":"8b"},
  {"name":"qwen4:32b","parameter_size":"32.5B"}
]}"#;

#[test]
fn a_probe_feeds_the_cache_and_the_fallback_ordering() {
    // The mock provider answers the tags dialect.
    let transport = FakeHttpTransport::new().with_script(vec![Ok(HttpResponse {
        status: 200,
        body: TAGS_BODY.to_string(),
        content_type: "application/json".to_string(),
    })]);
    let provider = local("llamacpp", "http://127.0.0.1:8080");

    let outcome = probe(&provider, &transport, 500);
    let listing = outcome.listing.expect("a listing");
    assert!(listing.reachable);
    assert_eq!(
        listing.ids(),
        vec![
            "llama3:70b-instruct-q4",
            "vendor/namespace/model@2025",
            "qwen4:32b"
        ]
    );

    // The cache stores it under the provider's name.
    let mut cache = ModelDiscoveryCache::new();
    cache.set(&provider, listing);
    let listings = cache.valid_listings(std::slice::from_ref(&provider));
    assert!(listings.contains_key("llamacpp"));

    // A plan entry the listing vouches for is live; one it does not
    // carry is deprioritized — never dropped.
    let plan = vec![
        entry("llamacpp/ghost-model"),
        entry("llamacpp/llama3:70b-instruct-q4"),
        entry("llamacpp/vendor/namespace/model@2025"),
    ];
    let live = plan
        .iter()
        .filter(|e| liveness_of(e, &listings) == spiral_core::model_discovery::Liveness::Live)
        .count();
    assert_eq!(live, 2);

    let ordered = ordered_models(&plan, &listings);
    assert_eq!(ordered.len(), 3);
    // The two vouched-for models lead, the unknown one trails.
    assert_eq!(ordered[0], "llamacpp/llama3:70b-instruct-q4");
    assert_eq!(ordered[2], "llamacpp/ghost-model");
    // Deprioritized, not dropped: the plan survives.
    assert!(ordered.contains(&"llamacpp/ghost-model".to_string()));
}

#[test]
fn a_dead_provider_deprioritizes_but_never_drops() {
    // The provider's endpoint is unreachable.
    let transport =
        FakeHttpTransport::new().with_script(vec![Err("connection refused".to_string())]);
    let provider = local("llamacpp", "http://127.0.0.1:8080");
    let outcome = probe(&provider, &transport, 100);
    let listing = outcome.listing.expect("a listing");
    assert!(!listing.reachable);

    let mut cache = ModelDiscoveryCache::new();
    cache.set(&provider, listing);
    let listings = cache.valid_listings(&[provider]);

    let plan = vec![entry("llamacpp/only-model")];
    // The entry stays in the plan; the liveness filter deprioritizes it.
    let ordered = ordered_models(&plan, &listings);
    assert_eq!(ordered, vec!["llamacpp/only-model".to_string()]);
}

#[test]
fn a_config_change_invalidates_the_cached_listing_immediately() {
    let transport = FakeHttpTransport::new().with_script(vec![Ok(HttpResponse {
        status: 200,
        body: TAGS_BODY.to_string(),
        content_type: "application/json".to_string(),
    })]);
    let provider = local("llamacpp", "http://127.0.0.1:8080");
    let listing = probe(&provider, &transport, 500)
        .listing
        .expect("a listing");

    let mut cache = ModelDiscoveryCache::new();
    cache.set(&provider, listing);
    assert!(cache.get(&provider).is_some());

    // The provider's URL moves: the stored listing's config hash no
    // longer matches, so the read refuses the stale answer at once —
    // no TTL wait (issue #352's event-driven invalidation).
    let moved = local("llamacpp", "http://127.0.0.1:9090");
    assert!(cache.get(&moved).is_none());
    // The same name under the old URL still reads (the entry is keyed
    // by name; the old spelling still matches its hash).
    assert!(cache.get(&provider).is_some());
}

#[test]
fn a_connection_event_drops_the_listing_at_once() {
    let transport = FakeHttpTransport::new().with_script(vec![Ok(HttpResponse {
        status: 200,
        body: TAGS_BODY.to_string(),
        content_type: "application/json".to_string(),
    })]);
    let provider = local("llamacpp", "http://127.0.0.1:8080");
    let listing = probe(&provider, &transport, 500)
        .listing
        .expect("a listing");

    let mut cache = ModelDiscoveryCache::new();
    cache.set(&provider, listing);
    assert_eq!(cache.len(), 1);

    // The connection lifecycle's invalidation hook: the entry is gone
    // before the next read, and the generation moved on (a re-stamped
    // survivor would carry the new generation).
    cache.invalidate_provider("llamacpp");
    assert!(cache.get(&provider).is_none());
    assert_eq!(cache.len(), 0);
}

#[test]
fn two_providers_order_one_plan_together() {
    // Two providers, two dialects, one plan: the remote listing vouches
    // for its models, the local one is down.
    let remote_transport = FakeHttpTransport::new().with_script(vec![Ok(HttpResponse {
        status: 200,
        body: r#"{"data":[{"id":"gpt-4o"},{"id":"gpt-4o-mini"}]}"#.to_string(),
        content_type: "application/json".to_string(),
    })]);
    let dead_transport =
        FakeHttpTransport::new().with_script(vec![Err("connection refused".to_string())]);

    let openai = remote("openai", "https://api.openai.com");
    let llamacpp = local("llamacpp", "http://127.0.0.1:8080");

    let mut cache = ModelDiscoveryCache::new();
    cache.set(
        &openai,
        probe(&openai, &remote_transport, 500)
            .listing
            .expect("a listing"),
    );
    cache.set(
        &llamacpp,
        probe(&llamacpp, &dead_transport, 500)
            .listing
            .expect("a listing"),
    );
    let listings = cache.valid_listings(&[openai.clone(), llamacpp.clone()]);
    assert_eq!(listings.len(), 2);

    let plan = vec![
        entry("openai/gpt-4o"),
        entry("llamacpp/llama3"),
        entry("openai/gpt-4o-mini"),
    ];
    let ordered = ordered_models(&plan, &listings);
    assert_eq!(ordered.len(), 3);
    // Both openai models (live) lead; the dead provider's trails.
    assert_eq!(ordered[0], "openai/gpt-4o");
    assert_eq!(ordered[1], "openai/gpt-4o-mini");
    assert_eq!(ordered[2], "llamacpp/llama3");
}

#[test]
fn an_explicit_selection_is_never_reordered() {
    let transport = FakeHttpTransport::new().with_script(vec![Ok(HttpResponse {
        status: 200,
        body: r#"{"data":[{"id":"gpt-4o"}]}"#.to_string(),
        content_type: "application/json".to_string(),
    })]);
    let openai = remote("openai", "https://api.openai.com");
    let mut cache = ModelDiscoveryCache::new();
    cache.set(
        &openai,
        probe(&openai, &transport, 500).listing.expect("a listing"),
    );
    let listings = cache.valid_listings(std::slice::from_ref(&openai));

    // An explicit plan (origin Explicit) is returned unchanged even when
    // its models are unknown to discovery.
    let plan = vec![PlanEntry {
        model: "openai/unknown-model".to_string(),
        route: Route::Default,
        origin: Origin::Explicit,
    }];
    assert_eq!(
        models_of_plan(&spiral_core::model_discovery::order_plan_by_liveness(
            &plan, &listings
        )),
        vec!["openai/unknown-model".to_string()]
    );
}
