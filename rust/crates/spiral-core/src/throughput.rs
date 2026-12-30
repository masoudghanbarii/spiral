//! spiral_core::throughput - token counts and decode speed of a run
//! (issue #5292), from what the agent's transcript reports per model turn:
//! the provider's token counts and the window from the first streamed
//! token, or the end of the reasoning when that is later, to the end of
//! the stream. Tools run after that window closes, so they never enter it.
//! Nothing is estimated from text.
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

/// One model turn as the transcript reported it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    /// Its token counts; `output` leaves reasoning out.
    #[serde(flatten)]
    pub usage: TokenBuckets,
    /// Unix milliseconds the output began: the first streamed token, or
    /// the end of the last reasoning part when later; absent when the
    /// agent reported no first token.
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
    /// Non-reasoning output tokens per second of those windows; `null`
    /// when there is too little to time.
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
                usage: TokenBuckets {
                    input: count("/input"),
                    cached_input: count("/cache/read").saturating_add(count("/cache/write")),
                    output: count("/output"),
                    reasoning: count("/reasoning"),
                },
                // Reasoning is not in the numerator, so its time is not
                // in the window.
                start_ms: message["time"]["firstToken"]
                    .as_u64()
                    .map(|first| reasoning_end(message).map_or(first, |end| first.max(end))),
                end_ms: message["time"]["streamed"].as_u64(),
            })
        })
        .collect()
}

/// When the last reasoning part of a message completed.
fn reasoning_end(message: &Value) -> Option<u64> {
    message["content"]
        .as_array()?
        .iter()
        .filter(|part| part["type"] == "reasoning")
        .filter_map(|part| part["time"]["completed"].as_u64())
        .max()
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
    let mut timed_output = 0_u64;
    let mut windows = Vec::new();
    for turn in turns {
        let usage = &mut total.usage;
        usage.input = usage.input.saturating_add(turn.usage.input);
        usage.cached_input = usage.cached_input.saturating_add(turn.usage.cached_input);
        usage.output = usage.output.saturating_add(turn.usage.output);
        usage.reasoning = usage.reasoning.saturating_add(turn.usage.reasoning);
        if let (Some(start), Some(end)) = (turn.start_ms, turn.end_ms) {
            if end.saturating_sub(start) >= MIN_WINDOW_MS {
                timed_output = timed_output.saturating_add(turn.usage.output);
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
        .then(|| timed_output as f64 / total.generation_s);
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn turn(output: u64, reasoning: u64, window: Option<(u64, u64)>) -> Turn {
        Turn {
            usage: TokenBuckets {
                output,
                reasoning,
                ..TokenBuckets::default()
            },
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
        // Neither the tool's time nor the reasoning tokens enter.
        assert_eq!(total.generation_s, 2.0);
        assert_eq!(total.tokens_per_second, Some(20.0));
    }

    #[test]
    fn the_window_opens_when_the_reasoning_ends() {
        let message = |reasoned: u64| {
            json!({"type": "assistant",
                "time": {"created": 0, "firstToken": 1_000, "streamed": 5_000},
                "content": [
                    {"type": "reasoning", "time": {"completed": 1_500}},
                    {"type": "reasoning", "time": {"completed": reasoned}},
                    {"type": "text", "text": "ok"}],
                "tokens": {"output": 60, "reasoning": 90}})
        };
        assert_eq!(rate(&turns_of(&[message(3_000)], 0)), Some(30.0));
        // Under the floor once the reasoning is out: no rate from it.
        let late = turns_of(&[message(4_950)], 0);
        assert_eq!(rollup(&late, false).map(|t| t.generation_s), Some(0.0));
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
