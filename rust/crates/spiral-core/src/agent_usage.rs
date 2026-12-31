//! spiral_core::agent_usage - token usage and estimated cost per agent
//! over a time range (issue #5127). Each model turn is bucketed by its
//! own time, so a session that crosses a bound is split, never counted
//! whole. A turn whose run names no agent goes to the unattributed row.
//!
//! Pure: takes data and returns data (ADR-0001 D2).

use crate::runner::ATTR_REQUESTED_MODEL;
use crate::scorecard::rfc3339_utc_to_epoch;
use crate::span::Span;
use crate::throughput::{turns_of_span, MODEL_TURNS_KIND};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

/// One model's rates, per million tokens. Reasoning is billed as output.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    /// Fresh input.
    pub input: f64,
    /// Cache reads.
    pub cache_read: f64,
    /// Cache writes.
    pub cache_write: f64,
    /// Output, reasoning included.
    pub output: f64,
}

/// The price table, by model name.
pub type Prices = BTreeMap<String, Price>;

/// The price table of a `prices.toml`: one `[models."<name>"]` table each.
pub fn parse_prices(text: &str) -> Result<Prices, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct File {
        #[serde(default)]
        models: Prices,
    }
    let prices = toml::from_str::<File>(text)
        .map_err(|e| e.to_string())?
        .models;
    for (model, price) in &prices {
        let rates = [
            price.input,
            price.cache_read,
            price.cache_write,
            price.output,
        ];
        if !rates.iter().all(|rate| rate.is_finite() && *rate >= 0.0) {
            return Err(format!("{model}: every rate must be a number of 0 or more"));
        }
    }
    Ok(prices)
}

/// One row of the report.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Row {
    /// The agent the runs were assigned to; `null` for unattributed use.
    pub agent: Option<String>,
    /// Fresh input tokens.
    pub input_tokens: u64,
    /// Cache read tokens.
    pub cache_read_tokens: u64,
    /// Cache write tokens.
    pub cache_write_tokens: u64,
    /// Output tokens, reasoning left out.
    pub output_tokens: u64,
    /// Reasoning tokens.
    pub reasoning_tokens: u64,
    /// Estimated cost of the priced turns.
    pub cost: f64,
    /// Tokens of turns whose model has no price: `cost` leaves them out.
    pub unpriced_tokens: u64,
}

/// The report: a row per agent, and what names none.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Report {
    /// Per agent, by name.
    pub agents: Vec<Row>,
    /// Usage no agent can be named for.
    pub unattributed: Row,
}

/// Fold the turns at or after `from` and before `until` (Unix seconds).
/// A turn's time is the end of its stream, else its start, else the
/// record's time.
pub fn report(spans: &[Span], from: f64, until: f64, prices: &Prices) -> Report {
    let text = |span: &Span, key: &str| {
        span.attrs
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let assigned: HashMap<_, _> = spans
        .iter()
        .filter(|span| span.kind == "run_started")
        .filter_map(|span| Some(((span.item.as_ref()?, span.run?), text(span, "agent")?)))
        .collect();
    let mut agents: BTreeMap<String, Row> = BTreeMap::new();
    let mut out = Report::default();
    for span in spans.iter().filter(|span| span.kind == MODEL_TURNS_KIND) {
        let agent = span
            .item
            .as_ref()
            .zip(span.run)
            .and_then(|key| assigned.get(&key));
        // A turn whose own model has no price takes the span's, and
        // then the requested name's (issue #4935).
        let priced = |key| text(span, key).and_then(|model| prices.get(&model));
        let fallback = priced("model").or_else(|| priced(ATTR_REQUESTED_MODEL));
        for turn in turns_of_span(span) {
            let at = turn
                .end_ms
                .or(turn.start_ms)
                .map(|ms| ms as f64 / 1000.0)
                .or_else(|| rfc3339_utc_to_epoch(&span.ts));
            if !at.is_some_and(|at| at >= from && at < until) {
                continue;
            }
            let row = match agent {
                Some(name) => agents.entry(name.clone()).or_insert_with(|| Row {
                    agent: Some(name.clone()),
                    ..Row::default()
                }),
                None => &mut out.unattributed,
            };
            let usage = turn.usage;
            let written = turn.cache_write.min(usage.cached_input);
            let read = usage.cached_input - written;
            row.input_tokens = row.input_tokens.saturating_add(usage.input);
            row.cache_read_tokens = row.cache_read_tokens.saturating_add(read);
            row.cache_write_tokens = row.cache_write_tokens.saturating_add(written);
            row.output_tokens = row.output_tokens.saturating_add(usage.output);
            row.reasoning_tokens = row.reasoning_tokens.saturating_add(usage.reasoning);
            let own = turn.model.as_ref().and_then(|model| prices.get(model));
            match own.or(fallback) {
                Some(price) => {
                    row.cost += (usage.input as f64 * price.input
                        + read as f64 * price.cache_read
                        + written as f64 * price.cache_write
                        + usage.output.saturating_add(usage.reasoning) as f64 * price.output)
                        / 1e6;
                }
                None => row.unpriced_tokens = row.unpriced_tokens.saturating_add(usage.total()),
            }
        }
    }
    out.agents = agents.into_values().collect();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{attribute_model, model_turns_span, run_started_span};
    use crate::span::ItemRef;
    use crate::throughput::Turn;
    use crate::usage::TokenBuckets;

    const DAY: f64 = 86_400.0;

    fn started(item: &ItemRef, run: u64, agent: Option<&str>) -> Span {
        run_started_span(
            item,
            run,
            "issues",
            "opened",
            &[],
            "a.log",
            "1970-01-01T00:00:00Z",
            "v1",
            agent,
            None,
            None,
            None,
            None,
        )
    }

    /// One turn a day apart from the next, each of the four categories
    /// a different count.
    fn turns(item: &ItemRef, run: u64, model: &str, days: &[u64]) -> Span {
        let turns: Vec<Turn> = days
            .iter()
            .map(|day| Turn {
                model: None,
                usage: TokenBuckets {
                    input: 1_000_000,
                    cached_input: 5_000_000,
                    output: 4_000_000,
                    reasoning: 0,
                },
                cache_write: 3_000_000,
                start_ms: None,
                end_ms: Some(day * 86_400_000 + 1),
            })
            .collect();
        model_turns_span(item, run, 0, model, &turns, "1970-01-09T00:00:00Z", "v1")
    }

    fn prices() -> Prices {
        parse_prices("[models.m]\ninput=1\ncache_read=10\ncache_write=100\noutput=1000\n")
            .unwrap_or_default()
    }

    #[test]
    fn a_session_is_split_by_date_and_agents_stay_apart() -> Result<(), String> {
        let item = ItemRef::parse("o/r#1").map_err(|e| e.to_string())?;
        let spans = [
            started(&item, 1, Some("ada")),
            turns(&item, 1, "m", &[1, 2, 3]),
            started(&item, 2, Some("bo")),
            turns(&item, 2, "m", &[2]),
            started(&item, 3, None),
            turns(&item, 3, "other", &[2]),
        ];
        let out = report(&spans, 2.0 * DAY, 3.0 * DAY, &prices());
        let [ada, bo] = out.agents.as_slice() else {
            return Err(format!("{:?}", out.agents));
        };
        for row in [ada, bo] {
            assert_eq!(
                (
                    row.input_tokens,
                    row.cache_read_tokens,
                    row.cache_write_tokens,
                    row.output_tokens
                ),
                (1_000_000, 2_000_000, 3_000_000, 4_000_000)
            );
            assert_eq!(row.cost, 1.0 + 20.0 + 300.0 + 4000.0);
        }
        assert_eq!(
            (ada.agent.as_deref(), bo.agent.as_deref()),
            (Some("ada"), Some("bo"))
        );
        let rest = &out.unattributed;
        assert_eq!(
            (rest.agent.as_deref(), rest.input_tokens),
            (None, 1_000_000)
        );
        assert_eq!((rest.cost, rest.unpriced_tokens), (0.0, 10_000_000));
        Ok(())
    }

    #[test]
    fn a_rate_that_is_not_a_finite_non_negative_number_is_refused() {
        let table = |rates: [&str; 4]| {
            let [input, read, write, output] = rates;
            parse_prices(&format!(
                "[models.m]\ninput={input}\ncache_read={read}\ncache_write={write}\noutput={output}\n"
            ))
        };
        assert!(table(["0", "0", "0", "0"]).is_ok());
        for bad in ["nan", "inf", "-inf", "-1"] {
            for at in 0..4 {
                let mut rates = ["1"; 4];
                rates[at] = bad;
                assert!(table(rates).is_err(), "{rates:?}");
            }
        }
    }

    #[test]
    fn an_unknown_price_key_is_refused() {
        assert!(parse_prices("[models.m]\ninput=1\ncached=1\n").is_err());
    }

    /// One turn per model named, asked for `requested`; the newest
    /// named one is the span's model, as the runner attributes it.
    fn answered(item: &ItemRef, requested: &str, models: &[Option<&str>]) -> Span {
        let turns: Vec<Turn> = models
            .iter()
            .map(|model| Turn {
                model: model.map(str::to_string),
                usage: TokenBuckets {
                    input: 1_000_000,
                    ..TokenBuckets::default()
                },
                cache_write: 0,
                start_ms: None,
                end_ms: Some(1),
            })
            .collect();
        let span = model_turns_span(item, 1, 0, requested, &turns, "1970-01-01T00:00:00Z", "v1");
        attribute_model(span, crate::throughput::answering_model(&turns))
    }

    #[test]
    fn each_turn_is_priced_by_its_own_model_then_the_span_then_the_request() -> Result<(), String> {
        let item = ItemRef::parse("o/r#1").map_err(|e| e.to_string())?;
        let rate = |input| Price {
            input,
            cache_read: 0.0,
            cache_write: 0.0,
            output: 0.0,
        };
        let prices: Prices = [("a", 1.0), ("b", 10.0), ("asked", 100.0)]
            .map(|(model, input)| (model.to_string(), rate(input)))
            .into();
        let cost = |span: Span| {
            let row = report(&[span], 0.0, DAY, &prices).unattributed;
            (row.cost, row.unpriced_tokens)
        };
        // Each turn its own; the unpriced and unnamed ones the span's.
        let span = answered(&item, "asked", &[Some("a"), Some("x"), None, Some("b")]);
        assert_eq!(cost(span), (1.0 + 10.0 + 10.0 + 10.0, 0));
        // The answering model has no key: the requested name's price.
        let span = answered(&item, "asked", &[Some("a"), Some("x")]);
        assert_eq!(cost(span), (1.0 + 100.0, 0));
        let span = answered(&item, "unlisted", &[Some("x")]);
        assert_eq!(cost(span), (0.0, 1_000_000));
        Ok(())
    }
}
