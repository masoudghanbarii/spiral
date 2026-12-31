//! spiral_core::throughput - token counts and decode speed of a run
//! (issue #5292), from what the agent's transcript reports per model turn:
//! the provider's token counts and the window between the first streamed
//! token and the end of the stream. The speed is of generated tokens,
//! thinking included, since the window holds both. Tools run after the
//! window closes, so they never enter it. Nothing is estimated from text.
//!
//! The scorecard is the one reader of these figures; every surface paints
//! the scorecard's.
//!
//! Pure: takes data and returns data (ADR-0001 D2).

use crate::span::Span;
use crate::usage::TokenBuckets;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Span kind for one attempt's model turns, `attrs.turns`.
pub const MODEL_TURNS_KIND: &str = "model_turns";

/// A turn streamed in less than this arrived in one buffered piece: its
/// window times the delivery, not the generation.
const MIN_WINDOW_MS: u64 = 100;
/// Less timed generation than this in a whole run gives no stable rate.
const MIN_GENERATION_MS: u64 = 1_000;

fn is_zero(count: &u64) -> bool {
    *count == 0
}

/// One model turn as the transcript reported it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    /// `provider/model` the transcript records for the turn (issue
    /// #4935); absent when it names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Its token counts; `output` leaves reasoning out.
    #[serde(flatten)]
    pub usage: TokenBuckets,
    /// The part of `usage.cached_input` that was written to the cache,
    /// not read from it (issue #5127).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_write: u64,
    /// Unix milliseconds of the first streamed token; absent when the
    /// agent reported none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_ms: Option<u64>,
    /// Unix milliseconds the stream ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_ms: Option<u64>,
}

/// A run's tokens and speed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Throughput {
    /// The run's token counts.
    #[serde(flatten)]
    pub usage: TokenBuckets,
    /// Seconds the model streamed, overlaps counted once; only the
    /// windows the rate is read from.
    pub generation_s: f64,
    /// Generated tokens (output and reasoning) per second of those
    /// windows; `null` when there is too little to time.
    pub tokens_per_second: Option<f64>,
}

/// The model turns among a transcript's messages created at or after
/// `since_ms` (a resumed session also holds earlier runs' turns).
pub fn turns_of(messages: &[Value], since_ms: u64) -> Vec<Turn> {
    messages
        .iter()
        .filter(|message| message["type"] == "assistant")
        .filter(|message| {
            message["time"]["created"]
                .as_u64()
                .is_some_and(|at| at >= since_ms)
        })
        .filter_map(|message| {
            let tokens = message.get("tokens")?;
            let count = |at: &str| tokens.pointer(at).and_then(Value::as_u64).unwrap_or(0);
            Some(Turn {
                model: model_of(&message["model"]),
                usage: TokenBuckets {
                    input: count("/input"),
                    cached_input: count("/cache/read").saturating_add(count("/cache/write")),
                    output: count("/output"),
                    reasoning: count("/reasoning"),
                },
                cache_write: count("/cache/write"),
                start_ms: message["time"]["firstToken"].as_u64(),
                end_ms: message["time"]["streamed"].as_u64(),
            })
        })
        .collect()
}

fn model_of(model: &Value) -> Option<String> {
    let id = model["id"].as_str().filter(|id| !id.is_empty())?;
    Some(match model["providerID"].as_str() {
        Some(provider) if !provider.is_empty() => format!("{provider}/{id}"),
        _ => id.to_string(),
    })
}

/// The model that answered an attempt: the newest turn that names one.
pub fn answering_model(turns: &[Turn]) -> Option<&str> {
    turns.iter().rev().find_map(|turn| turn.model.as_deref())
}

/// The turns a [`MODEL_TURNS_KIND`] span carries; none when unreadable.
pub fn turns_of_span(span: &Span) -> Vec<Turn> {
    span.attrs
        .get("turns")
        .and_then(|turns| Vec::deserialize(turns).ok())
        .unwrap_or_default()
}

/// Sum the turns. `None` without any turn. `rolled_back` keeps the counts
/// and gives no rate.
pub fn rollup(turns: &[Turn], rolled_back: bool) -> Option<Throughput> {
    if turns.is_empty() {
        return None;
    }
    let mut total = Throughput::default();
    let mut timed_tokens = 0_u64;
    let mut windows = Vec::new();
    for turn in turns {
        let usage = &mut total.usage;
        usage.input = usage.input.saturating_add(turn.usage.input);
        usage.cached_input = usage.cached_input.saturating_add(turn.usage.cached_input);
        usage.output = usage.output.saturating_add(turn.usage.output);
        usage.reasoning = usage.reasoning.saturating_add(turn.usage.reasoning);
        if let (Some(start), Some(end)) = (turn.start_ms, turn.end_ms) {
            if end.saturating_sub(start) >= MIN_WINDOW_MS {
                timed_tokens = timed_tokens
                    .saturating_add(turn.usage.output)
                    .saturating_add(turn.usage.reasoning);
                windows.push((start, end));
            }
        }
    }
    windows.sort_unstable();
    let mut generation_ms = 0;
    let mut covered = 0;
    for (start, end) in windows {
        generation_ms += end.saturating_sub(start.max(covered));
        covered = covered.max(end);
    }
    total.generation_s = generation_ms as f64 / 1000.0;
    total.tokens_per_second = (!rolled_back && generation_ms >= MIN_GENERATION_MS)
        .then(|| timed_tokens as f64 / total.generation_s);
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn turn(output: u64, reasoning: u64, window: Option<(u64, u64)>) -> Turn {
        Turn {
            model: None,
            usage: TokenBuckets {
                output,
                reasoning,
                ..TokenBuckets::default()
            },
            cache_write: 0,
            start_ms: window.map(|w| w.0),
            end_ms: window.map(|w| w.1),
        }
    }

    fn rate(turns: &[Turn]) -> Option<f64> {
        rollup(turns, false).and_then(|t| t.tokens_per_second)
    }

    #[test]
    fn a_transcript_gives_counts_and_the_streaming_window() {
        // opencode 2.7's message shape: `completed` follows the tools.
        let messages = [
            json!({"type": "user", "time": {"created": 2_000}}),
            json!({"type": "assistant",
                "time": {"created": 2_000, "firstToken": 3_000, "streamed": 5_000,
                         "completed": 90_000},
                "content": [{"type": "text", "text": "漢字漢字漢字漢字"}],
                "tokens": {"input": 211, "output": 40, "reasoning": 53,
                           "cache": {"read": 5_120, "write": 8}}}),
            // An earlier run's turn of a resumed session.
            json!({"type": "assistant", "time": {"created": 1_000},
                "tokens": {"input": 1, "output": 1}}),
        ];
        let turns = turns_of(&messages, 2_000);
        assert_eq!(turns.len(), 1);
        let total = rollup(&turns, false).unwrap_or_default();
        assert_eq!(
            total.usage,
            TokenBuckets {
                input: 211,
                cached_input: 5_128,
                // The provider's count, whatever script the text is in.
                output: 40,
                reasoning: 53,
            }
        );
        // The tool's time does not enter; the thinking tokens do.
        assert_eq!(total.generation_s, 2.0);
        assert_eq!(total.tokens_per_second, Some(46.5));
    }

    #[test]
    fn the_answering_model_is_the_newest_one_named() {
        let said = |model: Value| {
            json!({"type": "assistant", "time": {"created": 1}, "model": model,
                "tokens": {"input": 1, "output": 1}})
        };
        let messages = [
            said(json!({"providerID": "p", "id": "first"})),
            said(json!({"providerID": "p", "id": "second:cloud", "variant": "high"})),
            said(Value::Null),
        ];
        assert_eq!(
            answering_model(&turns_of(&messages, 0)),
            Some("p/second:cloud")
        );
        assert_eq!(answering_model(&turns_of(&messages[2..], 0)), None);
    }

    #[test]
    fn overlapping_windows_count_once() {
        let turns = [
            turn(100, 0, Some((0, 2_000))),
            turn(100, 0, Some((1_000, 3_000))),
            turn(0, 0, Some((1_200, 1_500))),
            turn(100, 0, Some((10_000, 11_000))),
        ];
        let total = rollup(&turns, false).unwrap_or_default();
        assert_eq!(total.generation_s, 4.0);
        assert_eq!(total.tokens_per_second, Some(75.0));
    }

    #[test]
    fn what_cannot_be_timed_gives_no_rate() {
        assert_eq!(rollup(&[], false), None);
        assert_eq!(rate(&[turn(50, 0, None)]), None);
        assert_eq!(rate(&[turn(50, 0, Some((0, 999)))]), None);
        // A buffered turn is counted and left out of the rate.
        let turns = [turn(900, 0, Some((0, 20))), turn(30, 0, Some((50, 2_050)))];
        assert_eq!(rate(&turns), Some(15.0));
        assert_eq!(rollup(&turns, false).map(|t| t.usage.output), Some(930));
        let undone = rollup(&turns, true);
        assert_eq!(undone.and_then(|t| t.tokens_per_second), None);
    }
}
