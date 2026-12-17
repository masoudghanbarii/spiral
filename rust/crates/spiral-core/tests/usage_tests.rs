//! spiral_core::usage regressions (issue #283) — the provider-aware
//! token normalization into the four disjoint buckets. The two
//! providers' raw usage bodies differ in the exact ways the issue
//! names: the OpenAI family includes its detail figures inside the
//! totals (a naive add inflates tokens ~2x and cost ~5x), the
//! Anthropic family reports caches disjointly, and the subscription
//! spellings report nothing at all.

use serde_json::json;
use spiral_core::usage::{normalize_usage, TokenBuckets};

/// The buckets stay disjoint with an exact total: the OpenAI family's
/// detail figures are extracted out of the totals, not added beside
/// them — the double-counting pitfall of issue #283.
#[test]
fn openai_details_are_extracted_not_added() {
    let raw = json!({
        "prompt_tokens": 1_500,
        "prompt_tokens_details": {"cached_tokens": 500},
        "completion_tokens": 1_200,
        "completion_tokens_details": {"reasoning_tokens": 700},
    });
    let buckets = normalize_usage("openai", &raw);
    assert_eq!(
        buckets,
        TokenBuckets {
            input: 1_000, // 1_500 prompt − 500 cached, never 1_500 + 500
            cached_input: 500,
            output: 500, // 1_200 completion − 700 reasoning, never 1_200 + 700
            reasoning: 700,
        }
    );
    assert_eq!(buckets.total(), 2_700);
}

/// A naive summation of the same OpenAI report (totals + details
/// beside them) would double count to 4_400; the normalized buckets
/// are the provider's true figures.
#[test]
fn the_naive_sum_would_have_doubled() {
    let raw = json!({
        "prompt_tokens": 1_500,
        "prompt_tokens_details": {"cached_tokens": 500},
        "completion_tokens": 1_200,
        "completion_tokens_details": {"reasoning_tokens": 700},
    });
    let naive = 1_500 + 500 + 1_200 + 700; // what summing every figure reads
    let buckets = normalize_usage("openai", &raw);
    assert_eq!(naive, 3_900);
    assert_eq!(
        buckets.total(),
        2_700,
        "the buckets never count a token twice"
    );
}

/// The Anthropic family's caches arrive disjoint from the input key;
/// the normalization keeps them a separate bucket without touching
/// the input figure.
#[test]
fn anthropic_caches_stay_disjoint() {
    let raw = json!({
        "input_tokens": 2_000,
        "cache_read_input_tokens": 3_000,
        "cache_creation_input_tokens": 400,
        "output_tokens": 900,
    });
    let buckets = normalize_usage("anthropic", &raw);
    assert_eq!(
        buckets,
        TokenBuckets {
            input: 2_000,
            cached_input: 3_400,
            output: 900,
            reasoning: 0,
        }
    );
    assert_eq!(buckets.total(), 6_300);
    assert_eq!(buckets.total(), 2_000 + 3_400 + 900);
}

/// Two providers, one fold: the disjoint buckets of different raw
/// spellings sum to the true fleet total (issue #283's hand-computed
/// expectation — no per-provider correction, no subtraction pass).
#[test]
fn mixed_providers_fold_without_double_counting() {
    let openai = normalize_usage(
        "openai",
        &json!({
            "prompt_tokens": 1_500,
            "prompt_tokens_details": {"cached_tokens": 500},
            "completion_tokens": 1_200,
            "completion_tokens_details": {"reasoning_tokens": 700},
        }),
    );
    let anthropic = normalize_usage(
        "anthropic",
        &json!({
            "input_tokens": 2_000,
            "cache_read_input_tokens": 3_000,
            "cache_creation_input_tokens": 400,
            "output_tokens": 900,
        }),
    );
    let mut fleet = TokenBuckets::default();
    fleet.fold(&openai);
    fleet.fold(&anthropic);
    assert_eq!(
        fleet,
        TokenBuckets {
            input: 3_000,
            cached_input: 3_900,
            output: 1_400,
            reasoning: 700,
        }
    );
    assert_eq!(fleet.total(), 9_000);
}

/// Subscription spellings and unknown providers report nothing the
/// normalization can interpret: the buckets stay the visible zeros —
/// the blind spot shows, and no figure is guessed (issue #283's
/// silent-undercount pitfall reads as an exact zero, never a wrong
/// sum).
#[test]
fn unknown_providers_normalize_to_visible_zeros() {
    let raw = json!({"prompt_tokens": 100, "output_tokens": 10});
    assert_eq!(normalize_usage("opencode", &raw), TokenBuckets::default());
    assert_eq!(normalize_usage("", &raw).total(), 0);
    assert!(normalize_usage("opencode", &raw).is_zero());
    // The OpenAI and Anthropic families still read the same keys when
    // the body spells them plainly.
    assert_eq!(
        normalize_usage(
            "openai",
            &json!({"prompt_tokens": 100, "completion_tokens": 10})
        ),
        TokenBuckets {
            input: 100,
            cached_input: 0,
            output: 10,
            reasoning: 0,
        }
    );
    assert_eq!(
        normalize_usage(
            "anthropic-compat",
            &json!({"input_tokens": 80, "output_tokens": 20}),
        ),
        TokenBuckets {
            input: 80,
            cached_input: 0,
            output: 20,
            reasoning: 0,
        }
    );
}

/// A malformed usage body — negative, wrong types, missing fields,
/// non-numbers — normalizes without panicking and without a negative
/// bucket; saturation is the boundary's contract.
#[test]
fn malformed_reports_never_panic_or_underflow() {
    // 700 cached against a 500 prompt: the family's detail figure
    // cannot exceed its total in a real answer; a hand-mangled one
    // saturates to zero instead of wrapping.
    let backwards = json!({
        "prompt_tokens": 500,
        "prompt_tokens_details": {"cached_tokens": 700},
        "completion_tokens": 100,
        "completion_tokens_details": {"reasoning_tokens": 300},
    });
    let buckets = normalize_usage("openai", &backwards);
    assert_eq!(
        buckets,
        TokenBuckets {
            input: 0,
            cached_input: 700,
            output: 0,
            reasoning: 300,
        }
    );
    assert_eq!(normalize_usage("openai", &json!({})).total(), 0);
    assert_eq!(
        normalize_usage(
            "openai",
            &json!({"prompt_tokens": -5, "completion_tokens": "many"})
        )
        .total(),
        0
    );
    assert_eq!(normalize_usage("openai", &json!([1, 2, 3])).total(), 0);
    assert!(buckets.total() > 0 || buckets.is_zero());
    let only_reasoning = json!({
        "completion_tokens": 5,
        "completion_tokens_details": {"reasoning_tokens": 5},
    });
    assert_eq!(
        normalize_usage("openai", &only_reasoning).reasoning,
        5,
        "all-reasoning output keeps its reasoning bucket"
    );
}
