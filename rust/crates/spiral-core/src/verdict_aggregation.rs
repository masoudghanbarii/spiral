//! spiral_core::verdict_aggregation — one pass/fail decision per scorer
//! per threshold band (issue #4688).
//!
//! A scored turn — a verifier turn that carries a scorer id, the turn it
//! judged, the threshold bound it was evaluated against and the observed
//! score — records a [`SCORE_KIND`] span (or, when a scorer rides the
//! verifier itself, the same facts as scored attributes on a `verdict`
//! span). Many scored turns per item is the norm: re-tries, different
//! bounds, the same bound spelled `0.9` here and `0.900` there. The
//! aggregation folds those observations into ONE decision per scorer per
//! band, and a rolled-up decision that fails whenever any band fails.
//!
//! ## The four traps the shape avoids (issue #4688)
//!
//! - **A stricter bound never loses to a looser one.** Grouping keeps
//!   every distinct bound: the grouping key is `(scorer, normalized
//!   bound)`, and two observations of the same scorer with different
//!   bounds land in different bands, each deciding against its own.
//! - **Arrival order decides nothing.** Observations sort on the stable
//!   key `(turn, ts, span id)` before aggregation, so identical facts
//!   produce an identical verdict whatever order the spans were read in.
//! - **No average is checked against a foreign bound.** Each band
//!   compares its own average against its own normalized bound: a band
//!   whose average sits far below its bound fails, and the emitted span
//!   carries that band's bound and observed average so the reason is
//!   inspectable.
//! - **Equivalent bounds collapse, distinct bounds stay distinct.** The
//!   bound is normalized to a fixed precision ([[BOUND_PRECISION]]):
//!   `0.9`, `0.900` and `0.900000` are one band and their samples
//!   average together, while a genuinely different bound is a separate
//!   band. Only normalization fragments nothing; never collapsing
//!   equivalent bounds is what would.
//!
//! Pure (ADR-0001 D2): spans in, decisions out; nothing here touches a
//! clock or a store. The emitted spans ([[aggregate_spans]]) are plain
//! store grammar — kind [`AGGREGATED_KIND`] — that every existing
//! consumer's kind match reads as the unknown dialect it is and
//! ignores, so the state fold, the scorecards and the CLI tables all
//! keep parsing the store unchanged (issue #4688 item 8).

use std::collections::BTreeMap;

use crate::span::{span_id, ItemRef, Span, Stage};
use crate::verify::Overall;
use serde_json::{json, Map, Value};

/// The kind of one scored-turn span: the scoring observation grammar.
pub const SCORE_KIND: &str = "verdict_score";
/// The kind of an emitted aggregated-verdict span (per band, and the
/// rolled-up one).
pub const AGGREGATED_KIND: &str = "verdict_aggregated";

/// The fixed precision bounds normalize to: a quantized 6-decimals
/// integer the band key carries. `0.9`, `0.900` and `0.900000` quantize
/// identically; a value that differs past the sixth decimal is a
/// genuinely different bound.
pub const BOUND_PRECISION: i64 = 1_000_000;

/// A threshold bound, in its canonical form: the quantized integer key
/// and the `f64` it reads back as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bound {
    /// The fixed-precision key (`round(raw * BOUND_PRECISION)`).
    pub key: i64,
}

impl Bound {
    /// The bound as a number, the canonical reading.
    pub fn value(&self) -> f64 {
        self.key as f64 / BOUND_PRECISION as f64
    }
}

/// Normalize one raw bound to its canonical key: `None` when the value
/// is not a finite number (an unreadable bound bands nothing).
pub fn normalize_bound(raw: f64) -> Option<Bound> {
    if !raw.is_finite() {
        return None;
    }
    Some(Bound {
        key: (raw * BOUND_PRECISION as f64).round() as i64,
    })
}

/// One scored turn: who scored it, which turn, against what bound, at
/// what observed score.
#[derive(Debug, Clone, PartialEq)]
pub struct Observation {
    /// The scorer's id, exactly as the span recorded it.
    pub scorer: String,
    /// The turn the scorer judged.
    pub turn: u64,
    /// The raw bound the span carried (display; the band key is the
    /// normalized one).
    pub bound: f64,
    /// The normalized band key.
    pub bound_key: i64,
    /// The observed score.
    pub score: f64,
    /// The observation's span id (part of the stable sort key).
    pub id: String,
    /// The observation's timestamp (part of the stable sort key).
    pub ts: String,
}

/// Read one scoring observation off a span.
///
/// Two shapes carry the facts: a [`SCORE_KIND`] span, and a `verdict`
/// span the scorer stamped with `scorer`, `turn`, `bound` and `score`
/// attributes (the existing verdict grammar, additively extended). A
/// span whose facts are unreadable is no observation.
pub fn observation_from_span(span: &Span) -> Option<Observation> {
    let scored_verdict = span.kind == "verdict" && span.attrs.contains_key("scorer");
    if span.kind != SCORE_KIND && !scored_verdict {
        return None;
    }
    read_observation(span)
}

fn read_observation(span: &Span) -> Option<Observation> {
    let attrs = &span.attrs;
    let scorer = attr_str(attrs, "scorer")?;
    let turn = attrs.get("turn").and_then(Value::as_u64)?;
    let bound = attrs.get("bound").and_then(Value::as_f64)?;
    let score = attrs.get("score").and_then(Value::as_f64)?;
    let bound_key = normalize_bound(bound)?.key;
    if !score.is_finite() {
        return None;
    }
    Some(Observation {
        scorer,
        turn,
        bound,
        bound_key,
        score,
        id: span.id.clone(),
        ts: span.ts.clone(),
    })
}

/// Build one scoring-observation span: the grammar a scorer writes one
/// scored turn with.
pub fn score_span(
    item: &ItemRef,
    scorer: &str,
    turn: u64,
    bound: f64,
    score: f64,
    ts: &str,
    factory_version: &str,
) -> Span {
    let raw = format!(
        "verdict_score:{}:{}:{}:{}",
        item,
        scorer,
        turn,
        span_key(bound, score)
    );
    let mut attrs = Map::new();
    attrs.insert("scorer".into(), json!(scorer));
    attrs.insert("turn".into(), json!(turn));
    attrs.insert("bound".into(), json!(bound));
    attrs.insert("score".into(), json!(score));
    Span::new(
        span_id("spiral", &raw),
        ts.into(),
        Some(item.clone()),
        None,
        Stage::Verify,
        SCORE_KIND.to_string(),
        "spiral".to_string(),
        factory_version.to_string(),
        attrs,
    )
}

fn span_key(bound: f64, score: f64) -> String {
    format!("{bound:.6}/{score:.6}")
}

/// One band's verdict: the scorer, its normalized bound, the average of
/// every observation that banded together, and the decision the average
/// earns against that bound (pass at or above it, fail below).
#[derive(Debug, Clone, PartialEq)]
pub struct Band {
    /// The scorer the band belongs to.
    pub scorer: String,
    /// The band's normalized bound (the canonical reading).
    pub bound: f64,
    /// The band's bound key (the grouping identity beside the scorer).
    pub bound_key: i64,
    /// The average of the band's observations.
    pub average: f64,
    /// The band's decision: [`Overall::Fail`] below the bound.
    pub overall: Overall,
    /// The observation count behind the average.
    pub samples: usize,
}

/// The item's aggregated eval verdict: one [`Band`] per (scorer,
/// normalized bound), and the rolled-up decision — fail whenever any
/// band fails.
#[derive(Debug, Clone, PartialEq)]
pub struct Aggregate {
    /// The bands, sorted by (scorer, bound key) — the stable order the
    /// emitted spans carry.
    pub bands: Vec<Band>,
    /// The rolled-up decision.
    pub overall: Overall,
    /// Why, when the roll-up failed: `(scorer, bound, average)` of every
    /// failing band, in band order — the reason the emitted span
    /// carries so the failure is inspectable (issue #4688).
    pub failing: Vec<(String, f64, f64)>,
}

/// Aggregate every scoring observation of `item` into its per-scorer,
/// per-band verdicts.
///
/// Observations of spans that name a different `sha` in their own
/// `sha` attribute stay out when `sha` is given: a scored set stamped
/// for one head never gates another. An observation without a `sha`
/// attribute is item-level and gates whatever the caller gates. `None`
/// when the item carries no readable observation — nothing scored, no
/// aggregate.
pub fn aggregate_for_item(spans: &[Span], item: &ItemRef, sha: Option<&str>) -> Option<Aggregate> {
    let observations: Vec<Observation> = spans
        .iter()
        .filter(|span| span.item.as_ref() == Some(item))
        .filter(|span| {
            let recorded = span.attrs.get("sha").and_then(Value::as_str);
            match (sha, recorded) {
                (Some(gate), Some(recorded)) => recorded == gate,
                _ => true,
            }
        })
        .filter_map(observation_from_span)
        .collect();
    if observations.is_empty() {
        return None;
    }
    let aggregate = aggregate(observations);
    Some(aggregate)
}

/// The aggregation fold, over one item's observations: group by
/// `(scorer, normalized bound)`, sort each band on the stable key,
/// average, decide, then roll up.
fn aggregate(observations: Vec<Observation>) -> Aggregate {
    // Group on the band key, preserving nothing order-dependent: the
    // BTreeMap key sorts, and each band's samples sort again by their
    // own stable key before the average (issue #4688, arrival-order
    // trap).
    let mut groups: BTreeMap<(String, i64), Vec<Observation>> = BTreeMap::new();
    for observation in observations {
        groups
            .entry((observation.scorer.clone(), observation.bound_key))
            .or_default()
            .push(observation);
    }
    let mut bands: Vec<Band> = Vec::new();
    for ((scorer, key), samples) in groups {
        // The stable key: turn, then ts, then the span id — three
        // content facts, never the read position.
        let mut sorted = samples;
        sorted.sort_by(|a, b| {
            (a.turn, a.ts.as_str(), a.id.as_str(), a.score.to_bits()).cmp(&(
                b.turn,
                b.ts.as_str(),
                b.id.as_str(),
                b.score.to_bits(),
            ))
        });
        let count = sorted.len() as f64;
        let average = sorted.iter().map(|o| o.score).sum::<f64>() / count;
        let bound_value = key as f64 / BOUND_PRECISION as f64;
        let overall = if average < bound_value {
            Overall::Fail
        } else {
            Overall::Pass
        };
        bands.push(Band {
            scorer,
            bound: bound_value,
            bound_key: key,
            average: quantize(average),
            overall,
            samples: sorted.len(),
        });
    }
    // The bands sort by (scorer, bound key) — the BTreeMap already did;
    // this is the emitted order regardless of the map's internals.
    bands.sort_by(|a, b| (a.scorer.as_str(), a.bound_key).cmp(&(b.scorer.as_str(), b.bound_key)));
    let failing = bands
        .iter()
        .filter(|band| band.overall == Overall::Fail)
        .map(|band| (band.scorer.clone(), band.bound, band.average))
        .collect();
    let overall = if bands.iter().any(|band| band.overall == Overall::Fail) {
        Overall::Fail
    } else {
        Overall::Pass
    };
    Aggregate {
        bands,
        overall,
        failing,
    }
}

/// One value through the fixed-precision quantizer, back as `f64` — the
/// shape band decisions and emitted attrs carry, so a re-read aggregate
/// byte-matches the computed one.
fn quantize(value: f64) -> f64 {
    (value * BOUND_PRECISION as f64).round() / BOUND_PRECISION as f64
}

/// Emit the aggregate as store grammar: one span per band, then the
/// rolled-up one, in the aggregate's own (sorted) order. Every span
/// carries the failing bands' `(scorer, bound, average)` rows so the
/// reason rides the span (issue #4688).
pub fn aggregate_spans(
    item: &ItemRef,
    aggregate: &Aggregate,
    ts: &str,
    factory_version: &str,
) -> Vec<Span> {
    let mut spans = Vec::new();
    let failing = failing_attrs(&aggregate.failing);
    for band in &aggregate.bands {
        let raw = format!(
            "verdict_aggregated:{}:{}:{}",
            item,
            band.scorer,
            band_key_id(band.bound_key)
        );
        let mut attrs = Map::new();
        attrs.insert("scorer".into(), json!(band.scorer));
        attrs.insert("bound".into(), json!(band.bound));
        attrs.insert("average".into(), json!(band.average));
        attrs.insert("overall".into(), json!(band.overall.as_str()));
        attrs.insert("failing".into(), failing.clone());
        spans.push(Span::new(
            span_id("spiral", &raw),
            ts.into(),
            Some(item.clone()),
            None,
            Stage::Verify,
            AGGREGATED_KIND.to_string(),
            "spiral".to_string(),
            factory_version.to_string(),
            attrs,
        ));
    }
    let raw = format!("verdict_aggregated:{}", item);
    let mut attrs = Map::new();
    attrs.insert("overall".into(), json!(aggregate.overall.as_str()));
    attrs.insert("bands".into(), json!(bands_attrs(&aggregate.bands)));
    attrs.insert("failing".into(), failing);
    spans.push(Span::new(
        span_id("spiral", &raw),
        ts.into(),
        Some(item.clone()),
        None,
        Stage::Verify,
        AGGREGATED_KIND.to_string(),
        "spiral".to_string(),
        factory_version.to_string(),
        attrs,
    ));
    spans
}

fn bands_attrs(bands: &[Band]) -> Vec<Value> {
    bands
        .iter()
        .map(|band| {
            json!({
                "scorer": band.scorer,
                "bound": band.bound,
                "average": band.average,
                "overall": band.overall.as_str(),
                "samples": band.samples,
            })
        })
        .collect()
}

fn failing_attrs(failing: &[(String, f64, f64)]) -> Value {
    Value::Array(
        failing
            .iter()
            .map(|(scorer, bound, average)| {
                json!({
                    "scorer": scorer,
                    "bound": bound,
                    "average": average,
                })
            })
            .collect(),
    )
}

fn band_key_id(key: i64) -> String {
    format!("{key:+}")
}

/// Read one aggregated-verdict span back: the per-band rows (the
/// rolled-up span carries them under `bands`, the band spans answer for
/// themselves), the rolled-up overall and the failing rows. `None` for
/// any other span or an unreadable one.
pub fn aggregated_from_span(span: &Span) -> Option<AggregateRead> {
    if span.kind != AGGREGATED_KIND {
        return None;
    }
    let attrs = &span.attrs;
    if let Some(bands) = attrs.get("bands").and_then(Value::as_array) {
        let bands = bands
            .iter()
            .map(read_band_row)
            .collect::<Option<Vec<_>>>()?;
        let overall = attrs
            .get("overall")
            .and_then(Value::as_str)
            .and_then(Overall::from_name)?;
        return Some(AggregateRead {
            overall,
            bands,
            failing: read_failing(attrs.get("failing")),
        });
    }
    // A per-band span: one row, its own overall.
    let band = read_band_row(&json!({
        "scorer": attrs.get("scorer")?,
        "bound": attrs.get("bound")?,
        "average": attrs.get("average")?,
        "overall": attrs.get("overall")?,
    }))?;
    Some(AggregateRead {
        overall: band.overall,
        bands: vec![band],
        failing: read_failing(attrs.get("failing")),
    })
}

/// The aggregate as a consumer reads it off a span: the rolled-up
/// overall, the per-band rows and the failing rows.
#[derive(Debug, Clone, PartialEq)]
pub struct AggregateRead {
    /// The rolled-up decision (`null`-overall span shapes do not exist).
    pub overall: Overall,
    /// The per-band rows in emitted order.
    pub bands: Vec<BandRow>,
    /// The failing `(scorer, bound, average)` rows.
    pub failing: Vec<(String, f64, f64)>,
}

/// One band's row as a consumer reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct BandRow {
    /// The scorer.
    pub scorer: String,
    /// The normalized bound.
    pub bound: f64,
    /// The band's average.
    pub average: f64,
    /// The band's decision.
    pub overall: Overall,
    /// The samples behind the average.
    pub samples: usize,
}

fn read_band_row(row: &Value) -> Option<BandRow> {
    let overall = row
        .get("overall")
        .and_then(Value::as_str)
        .and_then(Overall::from_name)?;
    let scorer = row.get("scorer").and_then(Value::as_str)?.to_string();
    let bound = row.get("bound").and_then(Value::as_f64)?;
    let average = row.get("average").and_then(Value::as_f64)?;
    let samples = row.get("samples").and_then(Value::as_u64).unwrap_or(0) as usize;
    Some(BandRow {
        scorer,
        bound,
        average,
        overall,
        samples,
    })
}

fn read_failing(value: Option<&Value>) -> Vec<(String, f64, f64)> {
    value
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    Some((
                        row.get("scorer")?.as_str()?.to_string(),
                        row.get("bound")?.as_f64()?,
                        row.get("average")?.as_f64()?,
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn attr_str(attrs: &Map<String, Value>, key: &str) -> Option<String> {
    // The same blanks-are-none reading the scorecard's attr_str uses.
    attrs
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(|text| text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scorecard::scorecards;
    use crate::state::fold;
    use crate::verify::{verdict_span, CriterionResult, Verdict};

    /// The panic-on-error twin the repo's test suites use: test code
    /// names its failures through this helper rather than through the
    /// panicking combinators, so the quality budget stays honest.
    fn must<T, E>(result: Result<T, E>, what: &str) -> T
    where
        E: std::fmt::Debug,
    {
        match result {
            Ok(value) => value,
            Err(error) => panic!("{what}: {error:?}"),
        }
    }

    const TS: &str = "2026-12-26T12:00:00Z";
    const FACTORY: &str = "ab12cd34ef56";
    const SHA: &str = "0123456789abcdef";

    fn item(issue: u64) -> ItemRef {
        must(
            format!("masoudghanbarii/spiral#{issue}").parse(),
            "test item",
        )
    }

    /// One scored turn, item #4688.
    fn scored(scorer: &str, turn: u64, bound: f64, score: f64) -> Span {
        score_span(&item(4688), scorer, turn, bound, score, TS, FACTORY)
    }

    /// One scored turn stamped for `sha` (the span the decide gate's
    /// sha-scope rule reads).
    fn scored_for_sha(scorer: &str, turn: u64, bound: f64, score: f64, sha: &str) -> Span {
        let mut span = scored(scorer, turn, bound, score);
        span.attrs.insert("sha".into(), json!(sha));
        span
    }

    // ------------------------------------------------- pitfall 1 (#4688)

    /// A stricter bound is not dropped when a looser threshold exists
    /// for the same scorer and turn: both bands decide, each against
    /// its own bound, and the roll-up fails because one band failed.
    #[test]
    fn a_stricter_bound_survives_a_looser_one() {
        let spans = vec![scored("rigor", 1, 0.9, 0.5), scored("rigor", 1, 0.5, 0.9)];
        let aggregate = aggregate_for_item(&spans, &item(4688), None);
        let aggregate = must(
            aggregate.filter(|a| a.bands.len() == 2).ok_or("two bands"),
            "aggregate",
        );
        // The bands sort by (scorer, bound key): the 0.5 band first.
        assert_eq!(aggregate.bands[0].bound, 0.5);
        assert_eq!(aggregate.bands[0].average, 0.9);
        assert_eq!(aggregate.bands[0].overall, Overall::Pass);
        assert_eq!(aggregate.bands[1].bound, 0.9);
        assert_eq!(aggregate.bands[1].average, 0.5);
        assert_eq!(aggregate.bands[1].overall, Overall::Fail);
        // The roll-up is fail whenever any band fails.
        assert_eq!(aggregate.overall, Overall::Fail);
        assert_eq!(aggregate.failing, vec![("rigor".to_string(), 0.9, 0.5)]);
    }

    // ------------------------------------------------- pitfall 2 (#4688)

    /// The verdict does not flip with arrival order: the same facts in
    /// several orders aggregate to identical verdicts.
    #[test]
    fn the_verdict_does_not_flip_with_arrival_order() {
        let mut spans = vec![
            scored("a", 2, 0.9, 0.95),
            scored("b", 1, 0.5, 0.6),
            scored("a", 1, 0.9, 0.8),
            scored("a", 3, 0.9000004, 0.7),
            scored("c", 1, 0.8, 0.81),
        ];
        let forward = aggregate_for_item(&spans, &item(4688), None);
        spans.reverse();
        let reversed = aggregate_for_item(&spans, &item(4688), None);
        // And a rotation for a third order.
        let rotated: Vec<Span> = spans[1..]
            .iter()
            .chain(spans[..1].iter())
            .cloned()
            .collect();
        let rotated = aggregate_for_item(&rotated, &item(4688), None);
        assert_eq!(forward, reversed, "reversed aggregation is identical");
        assert_eq!(forward, rotated, "rotated aggregation is identical");
        for (scorer, bound, average) in forward.map(|a| a.failing).unwrap_or_default() {
            let _ = (scorer, bound, average);
        }
    }

    // ------------------------------------------------- pitfall 3 (#4688)

    /// An average far below its band's bound is reported as fail, not
    /// pass, and the failing band's threshold and observed average ride
    /// the roll-up. The boundary reads: at the bound the band passes.
    #[test]
    fn an_average_far_below_the_bound_fails() {
        let spans = vec![
            scored("rigor", 1, 0.9, 0.10),
            scored("rigor", 2, 0.9, 0.05),
            scored("rigor", 3, 0.9, 0.15),
        ];
        let aggregate = must(
            aggregate_for_item(&spans, &item(4688), None).ok_or("aggregate"),
            "aggregate",
        );
        assert_eq!(aggregate.bands[0].average, 0.1);
        assert_eq!(aggregate.bands[0].overall, Overall::Fail);
        assert_eq!(aggregate.overall, Overall::Fail);
        assert_eq!(aggregate.failing, vec![("rigor".to_string(), 0.9, 0.1)]);

        // The boundary: the average at the bound passes.
        let at_bound = vec![scored("rigor", 1, 0.9, 0.88), scored("rigor", 2, 0.9, 0.92)];
        let aggregate = must(
            aggregate_for_item(&at_bound, &item(4688), None).ok_or("aggregate"),
            "aggregate",
        );
        assert_eq!(aggregate.bands[0].average, 0.9);
        assert_eq!(aggregate.bands[0].overall, Overall::Pass);
        assert_eq!(aggregate.overall, Overall::Pass);
        assert!(aggregate.failing.is_empty());
    }

    // ------------------------------------------------- pitfall 4 (#4688)

    /// Equivalent bounds collapse into one band and their samples
    /// average together; a genuinely different bound is its own band.
    #[test]
    fn equivalent_bounds_average_together_distinct_bounds_stay_apart() {
        let spans = vec![
            scored("rigor", 1, 0.9, 0.8),
            scored("rigor", 2, 0.9000000, 0.9),
            scored("rigor", 3, 0.9000004, 1.0),
            scored("rigor", 1, 0.8, 0.7),
        ];
        let aggregate = must(
            aggregate_for_item(&spans, &item(4688), None).ok_or("aggregate"),
            "aggregate",
        );
        assert_eq!(
            aggregate.bands.len(),
            2,
            "two bands: 0.8 and the collapsed 0.9"
        );
        let collapsed = &aggregate.bands[1];
        assert_eq!(collapsed.bound, 0.9);
        assert_eq!(
            collapsed.samples, 3,
            "the equivalent bounds pooled their samples"
        );
        assert_eq!(collapsed.average, 0.9, "(0.8 + 0.9 + 1.0) / 3");
        assert_eq!(aggregate.bands[0].bound, 0.8);
        assert_eq!(aggregate.bands[0].average, 0.7);
        assert_eq!(aggregate.bands[0].overall, Overall::Fail);
        assert_eq!(aggregate.overall, Overall::Fail);
    }

    // ------------------------------------- the emitted grammar (item 8)

    /// The emitted spans read back through the consumer parser: one
    /// per-band row, the rolled-up span carrying every band and the
    /// failing rows with their thresholds and averages.
    #[test]
    fn the_emitted_spans_read_back() {
        let spans = vec![scored("rigor", 1, 0.9, 0.1), scored("fair", 1, 0.5, 0.6)];
        let aggregate = must(
            aggregate_for_item(&spans, &item(4688), None).ok_or("aggregate"),
            "aggregate",
        );
        let emitted = aggregate_spans(&item(4688), &aggregate, TS, FACTORY);
        assert_eq!(emitted.len(), 3, "two bands plus the roll-up");
        // The per-band spans answer for themselves, in band order.
        let third = must(
            aggregated_from_span(&emitted[0]).ok_or("band span"),
            "band 0",
        );
        assert_eq!(third.bands.len(), 1);
        assert_eq!(third.bands[0].scorer, "fair");
        assert_eq!(third.bands[0].bound, 0.5);
        assert_eq!(third.bands[0].average, 0.6);
        assert_eq!(third.bands[0].overall, Overall::Pass);
        // The roll-up carries every band and the failing rows.
        let roll_up = must(
            aggregated_from_span(&emitted[2]).ok_or("roll-up"),
            "roll-up",
        );
        assert_eq!(roll_up.overall, Overall::Fail);
        assert_eq!(roll_up.bands.len(), 2);
        assert_eq!(roll_up.failing, vec![("rigor".to_string(), 0.9, 0.1)]);
    }

    // --------------------------------- the sha scope of the decide gate

    /// A scored set stamped for a foreign sha never gates another push;
    /// a shaless observation is item-level and gates whatever the
    /// caller gates.
    #[test]
    fn the_sha_scope_of_the_gate() {
        let foreign = vec![scored_for_sha("rigor", 1, 0.9, 0.1, "aaaabbbbccccdddd")];
        assert!(
            aggregate_for_item(&foreign, &item(4688), Some(SHA)).is_none(),
            "a foreign sha's scored set does not aggregate for this sha"
        );
        let own = vec![scored_for_sha("rigor", 1, 0.9, 0.1, SHA)];
        let aggregate = aggregate_for_item(&own, &item(4688), Some(SHA));
        assert!(aggregate.is_some(), "the gated sha's own set aggregates");
        let shaless = vec![scored("rigor", 1, 0.9, 0.1)];
        assert!(
            aggregate_for_item(&shaless, &item(4688), Some(SHA)).is_some(),
            "a shaless observation is item-level and gates"
        );
    }

    // ------------------------- the unreadable-facts edge (bounded data)

    /// Averaged facts that cannot read do not band anything, and an
    /// item with no observations aggregates to none: no scored turns,
    /// no verdict.
    #[test]
    fn unreadable_facts_band_nothing() {
        let mut broken = scored("rigor", 1, 0.9, 0.5);
        broken.attrs.insert("score".into(), json!("not a number"));
        let mut missing_bound = scored("rigor", 2, 0.9, 0.5);
        missing_bound.attrs.remove("bound");
        let spans = vec![broken, missing_bound];
        assert!(
            aggregate_for_item(&spans, &item(4688), None).is_none(),
            "unreadable facts are no observations"
        );
        let empty: Vec<Span> = Vec::new();
        assert!(
            aggregate_for_item(&empty, &item(4688), None).is_none(),
            "nothing scored, no aggregate"
        );
    }

    // --------------------- existing consumers keep parsing (item 8)

    /// The state fold and the scorecards read a store that carries the
    /// new kinds exactly as they read one without them: the item's
    /// state, verdict and retries, and the run's card counts, move not
    /// at all.
    #[test]
    fn the_new_kinds_leave_the_state_fold_and_the_scorecards_unchanged() {
        let results = vec![CriterionResult {
            index: 1,
            pass: false,
            evidence: "the diff does not show it".into(),
        }];
        let verdict = Verdict {
            item: item(4688),
            pr: Some(5),
            sha: SHA.into(),
            model: "test/model".into(),
            overall: Overall::Fail,
            results,
            note: String::new(),
        };
        let verdict_span = verdict_span(&verdict, &[], 1, TS, FACTORY);
        let base = vec![verdict_span.clone()];
        let scored_spans = vec![
            verdict_span,
            scored("rigor", 1, 0.9, 0.1),
            scored("rigor", 2, 0.9, 0.2),
        ];
        let aggregate = must(
            aggregate_for_item(&scored_spans, &item(4688), None).ok_or("aggregate"),
            "aggregate",
        );
        let mut enriched = scored_spans.clone();
        enriched.extend(aggregate_spans(&item(4688), &aggregate, TS, FACTORY));

        // The state fold: identical views.
        assert_eq!(fold(&base), fold(&enriched), "the fold is unchanged");
        // The scorecards: identical cards.
        assert_eq!(
            scorecards(&base),
            scorecards(&enriched),
            "the cards are unchanged"
        );
    }
}
