//! The worker delivery's bounds (issue #175).

//! The payload a run delivers to its agent crosses two gates, both
//! reading the same ceiling: the intake refuses to queue a webhook
//! payload whose serialized bytes exceed the bound, and the runner
//! refuses to hand an agent a context envelope (the
//! `SPIRAL_AGENT_CONTEXT_FILE` file) whose serialized bytes do the same.
//! Neither gate truncates — the non-truncating rule: an over-bound
//! delivery either happens whole or not at all, never clipped. A line
//! whose deliveries fail in a row parks the item after the
//! configured count of consecutive refusals (the parked span, the
//! side exit the loop lets it rest in), and one run's span — the
//! `delivery_decode_failure` kind — records every refusal with the
//! size it measured and the bound it crossed.
//!
//! Pure: the module holds the table, the resolution and the span
//! builder — no I/O, no store (ADR-0001 D2).

use crate::factory::Factory;
use crate::span::{ItemRef, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// The default bound, in bytes: 1 MiB — the serialized payload's
/// ceiling the intake and the runner both judge. Real issue payloads
/// land far under it; a hostile one the bound catches before it costs
/// an agent a dispatch.
pub const MAX_PAYLOAD_BYTES_DEFAULT: usize = 1_048_576;

/// The default refusal count: 3 consecutive delivery failures an
/// item's line parks behind.
pub const DECODE_FAILURE_THRESHOLD_DEFAULT: u32 = 3;

/// The `delivery_decode_failure` span's kind (issue #175): the run's
/// own record of a delivery the worker refused.
pub const DELIVERY_DECODE_FAILURE: &str = "delivery_decode_failure";

/// The stable reason the oversize bound refuses with: the attempt's
/// context envelope serialized over the ceiling. One code, on every
/// span a refusal produces, so a repeated refusal carries one
/// signature.
pub const CONTEXT_OVERSIZE_REASON: &str = "context_oversize";

/// The factory's `[delivery_limits]` table (issue #175): the worker
/// delivery's bounds. `max_payload_bytes` is the serialized payload's
/// ceiling — the same bytes the intake's admission gate and the
/// runner's context-delivery gate both measure, `0` disabling the
/// bound; `decode_failure_threshold` is the consecutive-failure count
/// a run's item parks behind, a threshold under 1 parking at the
/// first refusal. Absent is the module default: 1 MiB and 3 — an
/// existing factory needs no edit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryLimitsTable {
    /// The serialized payload's ceiling, in bytes; `0` disables the
    /// bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_payload_bytes: Option<usize>,
    /// The consecutive delivery-failure count the item parks behind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_failure_threshold: Option<u32>,
}

impl DeliveryLimitsTable {
    /// The table no key named.
    pub fn is_absent(&self) -> bool {
        self.max_payload_bytes.is_none() && self.decode_failure_threshold.is_none()
    }
}

/// The factory's `[delivery_limits]` table as the gates' data
/// (`spiral-core`'s admission judge and `spiral-exec`'s delivery gate
/// both carry one): the effective ceiling and the effective
/// consecutive-failure threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryLimits {
    /// The serialized payload's ceiling; `0` disables the bound.
    pub max_payload_bytes: usize,
    /// The consecutive delivery-failure count the item parks behind.
    pub decode_failure_threshold: u32,
}

impl Default for DeliveryLimits {
    /// The module default (issue #175): 1 MiB, three refusals. Zero
    /// configuration, exactly the pre-#175 factory's stance.
    fn default() -> Self {
        DeliveryLimits {
            max_payload_bytes: MAX_PAYLOAD_BYTES_DEFAULT,
            decode_failure_threshold: DECODE_FAILURE_THRESHOLD_DEFAULT,
        }
    }
}

impl DeliveryLimits {
    /// The factory's `[delivery_limits]` table as the gates' config:
    /// the table's ceiling and threshold when it named them, the
    /// module defaults when it did not.
    pub fn from_factory(factory: &Factory) -> DeliveryLimits {
        let table = &factory.delivery_limits;
        DeliveryLimits {
            max_payload_bytes: table.max_payload_bytes.unwrap_or(MAX_PAYLOAD_BYTES_DEFAULT),
            decode_failure_threshold: table
                .decode_failure_threshold
                .unwrap_or(DECODE_FAILURE_THRESHOLD_DEFAULT),
        }
    }

    /// A payload's serialized size, in bytes (issue #175): the exact
    /// measure both gates read. A body that serializes not (the
    /// envelope's `None` read, a value the writer refused) measures
    /// zero — nothing to exceed.
    pub fn payload_bytes(payload: Option<&serde_json::Value>) -> u64 {
        payload
            .and_then(|payload| serde_json::to_vec(payload).ok())
            .map_or(0, |bytes| bytes.len() as u64)
    }

    /// The bound's word on one measured size (issue #175): `true` when
    /// the gate is armed (`0` disables it) and the size crosses it.
    pub fn payload_exceeds(&self, bytes: u64) -> bool {
        self.max_payload_bytes > 0 && bytes > self.max_payload_bytes as u64
    }

    /// The consecutive-refusal count a line parks behind, floored at
    /// one (a threshold under 1 parks at the first refusal).
    pub fn effective_threshold(&self) -> u32 {
        self.decode_failure_threshold.max(1)
    }
}

/// The `delivery_decode_failure` span (issue #175): the run's own
/// record of one refused delivery — the size the attempt measured and
/// the bound it crossed, on the failing run's item trail. The
/// signatures' failure class signs it on its `reason` alone (the same
/// refusal always carries the same signature).
#[allow(clippy::too_many_arguments)]
pub fn delivery_decode_failure_span(
    item: &ItemRef,
    run: u64,
    attempts: usize,
    payload_bytes: u64,
    limit: u64,
    reason: &str,
    ts: &str,
    factory: &str,
) -> Span {
    let mut attrs = serde_json::Map::new();
    attrs.insert("attempts".into(), json!(attempts));
    attrs.insert("payload_bytes".into(), json!(payload_bytes));
    attrs.insert("decoder_limit".into(), json!(limit));
    attrs.insert("reason".into(), json!(reason));
    attrs.insert("run".into(), json!(run));
    Span::new(
        crate::span::span_id(
            "spiral",
            &format!("{DELIVERY_DECODE_FAILURE}|{item}|{run}|{attempts}"),
        ),
        ts.to_string(),
        Some(item.clone()),
        Some(run),
        Stage::Build,
        DELIVERY_DECODE_FAILURE,
        "spiral",
        factory,
        attrs,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal valid factory body (the same shape the factory
    /// tests' fixtures keep) with the `[delivery_limits]` table the
    /// text names (or not, when the line is absent).
    fn factory_with(table: &str) -> Factory {
        let mut text = "schema = 1\ntrusted_authors = [\"a\"]\n[modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\nimprove = \"shadow\"\nintake = \"off\"\n[promotion]\nafter = 5\n[budgets]\nretries_per_item = 3\nscript_seconds = 30\nscript_operations = 200\nrun_minutes = 60\nruns_per_hour = 10\ncooldown_seconds = 420\nmax_pending = 10\n[models]\nchain = [\"m1\"]\n[release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n[improve]\nmax_open = 3\ntrial_items = 10\n[frozen]\npaths = []\n"
            .to_string();
        if !table.is_empty() {
            text.push_str(&format!("[delivery_limits]\n{table}"));
        }
        Factory::parse(&text).expect("the factory parses")
    }

    #[test]
    fn the_absent_table_resolves_the_module_default() {
        let limits = DeliveryLimits::from_factory(&factory_with(""));
        assert_eq!(limits.max_payload_bytes, MAX_PAYLOAD_BYTES_DEFAULT);
        assert_eq!(
            limits.decode_failure_threshold,
            DECODE_FAILURE_THRESHOLD_DEFAULT
        );
        assert_eq!(limits, DeliveryLimits::default());
    }

    #[test]
    fn the_table_speaks_the_effective_bounds() {
        let limits = DeliveryLimits::from_factory(&factory_with(
            "max_payload_bytes = 4096\ndecode_failure_threshold = 2",
        ));
        assert_eq!(limits.max_payload_bytes, 4096);
        assert_eq!(limits.decode_failure_threshold, 2);
        assert_eq!(limits.effective_threshold(), 2);
    }

    #[test]
    fn unknown_keys_in_the_table_refuse() {
        // deny_unknown_fields: a key nothing reads unwires the
        // factory check, never silently ignored.
        let parsed =
            toml::from_str::<DeliveryLimitsTable>("max_payload_bytes = 4096\ndecoder_limit = 99");
        assert!(parsed.is_err());
    }

    #[test]
    fn the_bound_floors_the_threshold_at_one() {
        let limits = DeliveryLimits::from_factory(&factory_with("decode_failure_threshold = 0"));
        assert_eq!(limits.effective_threshold(), 1);
    }

    #[test]
    fn zero_bytes_disables_the_bound() {
        let limits = DeliveryLimits {
            max_payload_bytes: 0,
            ..DeliveryLimits::default()
        };
        assert!(!limits.payload_exceeds(u64::MAX));
        assert!(limits.effective_threshold() == DECODE_FAILURE_THRESHOLD_DEFAULT);
    }

    #[test]
    fn a_size_over_the_bound_is_refused() {
        let limits = DeliveryLimits {
            max_payload_bytes: 16,
            ..DeliveryLimits::default()
        };
        assert!(limits.payload_exceeds(17));
        assert!(!limits.payload_exceeds(16));
        assert!(!limits.payload_exceeds(15));
    }

    #[test]
    fn the_size_counts_the_serialized_bytes() {
        let payload = serde_json::json!({"issue": {"body": "x"}});
        let raw = serde_json::to_vec(&payload).expect("it serializes");
        assert_eq!(
            DeliveryLimits::payload_bytes(Some(&payload)),
            raw.len() as u64
        );
        assert_eq!(DeliveryLimits::payload_bytes(None), 0);
    }

    #[test]
    fn the_refusal_span_names_the_size_it_measured_and_the_bound() {
        let item = ItemRef::parse("octo/spiral#41").expect("a work item");
        let span = delivery_decode_failure_span(
            &item,
            7,
            1,
            1234,
            1024,
            CONTEXT_OVERSIZE_REASON,
            "2026-12-16T00:00:00Z",
            "test-factory",
        );
        assert_eq!(span.kind, DELIVERY_DECODE_FAILURE);
        assert_eq!(span.stage, Stage::Build);
        assert_eq!(span.item.as_ref(), Some(&item));
        assert_eq!(span.run, Some(7));
        assert_eq!(span.attrs["payload_bytes"], serde_json::json!(1234));
        assert_eq!(span.attrs["decoder_limit"], serde_json::json!(1024));
        assert_eq!(
            span.attrs["reason"],
            serde_json::json!(CONTEXT_OVERSIZE_REASON)
        );
        assert_eq!(span.attrs["attempts"], serde_json::json!(1));
        assert_eq!(span.attrs["run"], serde_json::json!(7));
    }
}
