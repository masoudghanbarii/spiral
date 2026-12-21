//! spiral_core::usage — provider-aware token accounting (issue #283).
//!
//! Provider usage reports mean different things, and naively summing
//! their figures double counts: the OpenAI family reports every input
//! token inside `prompt_tokens` *and again* inside `prompt_tokens_
//! details.cached_tokens`, and every output token inside `completion_
//! tokens` *and again* inside `completion_tokens_details.reasoning_
//! tokens` — adding the details to the totals inflates token counts
//! ~2x and, at the price mixes a fleet pays for reasoning, cost ~5x
//! more. The Anthropic family reports caches already disjoint from
//! `input_tokens`. The fix the issue names: normalize at the adapter
//! boundary into four disjoint buckets —
//!
//!   - `input`: uncached, non-reasoning input tokens,
//!   - `cached_input`: cache hits and cache writes,
//!   - `output`: non-reasoning output tokens,
//!   - `reasoning`: reasoning tokens reported as a subset of output.
//!
//! Buckets stay disjoint by construction (saturating subtraction for
//! the included-details spellings), so summing buckets across
//! requests, runs or workspaces is exact — no row is ever counted
//! twice, no total silently understates what the provider billed.
//! A provider whose usage body cannot be interpreted normalizes to
//! zeros: an unreported figure is a visible zero, never a guess (the
//! subscription blind spot of issue #283).
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The four disjoint token buckets one usage report normalizes into
/// (issue #283). Field order is the serialisation order — one JSON
/// object per usage row's `tokens` field and one per folded total.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenBuckets {
    /// Uncached, non-reasoning input tokens.
    pub input: u64,
    /// Cache hits plus cache writes, whatever spelling the provider
    /// reports them in.
    pub cached_input: u64,
    /// Non-reasoning output tokens.
    pub output: u64,
    /// Reasoning tokens — a subset of some providers' output totals,
    /// split out here so output stays what base output costs.
    pub reasoning: u64,
}

impl TokenBuckets {
    /// The total across the disjoint buckets — the figure that stays
    /// stable no matter which provider spelled the report.
    pub fn total(&self) -> u64 {
        self.input
            .saturating_add(self.cached_input)
            .saturating_add(self.output)
            .saturating_add(self.reasoning)
    }

    /// True when no bucket carries a figure — the honest shape for a
    /// provider that reported nothing usable.
    pub fn is_zero(&self) -> bool {
        self.input == 0 && self.cached_input == 0 && self.output == 0 && self.reasoning == 0
    }

    /// Fold another set of buckets into this one. The buckets are
    /// disjoint, so the fold is exact — this is the only addition
    /// token accounting allows on.
    pub fn fold(&mut self, other: &TokenBuckets) {
        self.input = self.input.saturating_add(other.input);
        self.cached_input = self.cached_input.saturating_add(other.cached_input);
        self.output = self.output.saturating_add(other.output);
        self.reasoning = self.reasoning.saturating_add(other.reasoning);
    }
}

/// `u64` out of an optional-path JSON figure: a missing path, a wrong
/// type, a negative or an overflow all fold to zero — usage bodies are
/// provider data, never trusted enough to panic on.
fn figure(value: &Value, path: &[&str]) -> u64 {
    let mut at = value;
    for step in path {
        at = at.get(*step).unwrap_or(&Value::Null);
    }
    let Some(number) = at.as_f64() else {
        return 0;
    };
    if !number.is_finite() || number < 0.0 {
        return 0;
    }
    let capped = if number >= u64::MAX as f64 {
        u64::MAX as f64
    } else {
        number
    };
    capped as u64
}

/// True when the provider spells the OpenAI family's included-details
/// semantics: `prompt_tokens` already contains
/// `prompt_tokens_details.cached_tokens`, `completion_tokens` already
/// contains `completion_tokens_details.reasoning_tokens`.
fn is_openai_family(provider: &str) -> bool {
    let name = provider.trim().to_ascii_lowercase();
    name == "openai" || name.starts_with("openai-")
}

/// True when the provider spells the Anthropic family's semantics:
/// `input_tokens` is uncached input, `cache_read_input_tokens` and
/// `cache_creation_input_tokens` are separate disjoint keys, and
/// output carries no separately reported reasoning figure.
fn is_anthropic_family(provider: &str) -> bool {
    let name = provider.trim().to_ascii_lowercase();
    name == "anthropic" || name.starts_with("anthropic")
}

/// Normalize one provider's raw usage report into the four disjoint
/// buckets (issue #283). The figures taken, per family:
///
/// - **OpenAI family** (`openai`, `openai-*`): `prompt_tokens` minus
///   `prompt_tokens_details.cached_tokens` → [`TokenBuckets::input`];
///   the cached figures → [`TokenBuckets::cached_input`];
///   `completion_tokens` minus `completion_tokens_details. reasoning_tokens`
///   → [`TokenBuckets::output`]; the reasoning figures →
///   [`TokenBuckets::reasoning`].
/// - **Anthropic family** (`anthropic`, `anthropic-*`):
///   `input_tokens` → input (the key is already uncached);
///   `cache_read_input_tokens` + `cache_creation_input_tokens` →
///   `cached_input` (already disjoint from the input key);
///   `output_tokens` → output; no usage-level reasoning figure exists,
///   so reasoning reads zero.
/// - **Anything else** (unknown spellings, subscription agents that
///   report no usage): zeros — an uninterpretable report is recorded
///   as the zero buckets with the provider's name kept beside them,
///   not guessed into numbers that would later be billed on.
pub fn normalize_usage(provider: &str, raw: &Value) -> TokenBuckets {
    if is_openai_family(provider) {
        let prompt = figure(raw, &["prompt_tokens"]);
        let cached = figure(raw, &["prompt_tokens_details", "cached_tokens"]);
        let completion = figure(raw, &["completion_tokens"]);
        let reasoning = figure(raw, &["completion_tokens_details", "reasoning_tokens"]);
        TokenBuckets {
            input: prompt.saturating_sub(cached),
            cached_input: cached,
            output: completion.saturating_sub(reasoning),
            reasoning,
        }
    } else if is_anthropic_family(provider) {
        TokenBuckets {
            input: figure(raw, &["input_tokens"]),
            cached_input: figure(raw, &["cache_read_input_tokens"])
                .saturating_add(figure(raw, &["cache_creation_input_tokens"])),
            output: figure(raw, &["output_tokens"]),
            reasoning: 0,
        }
    } else {
        TokenBuckets::default()
    }
}
