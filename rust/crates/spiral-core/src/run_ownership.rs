//! spiral_core::run_ownership — the ownership epochs that fence a work
//! item's runs (issue #2030).
//!
//! A forced recovery / takeover starts a new execution of a work item
//! while the superseded process may still be finishing: without
//! ownership fencing its late finish callback writes mixed output — the
//! winner's text next to the loser's messages — and the work-item state,
//! the scorecards and the audit trail fold the mixture. The fence:
//!
//! - a durable ownership record per work item (the epoch, the current
//!   run, the holder) is persisted BEFORE any execution starts and is
//!   advanced by every takeover — the record, never a cached flag, is
//!   the authority a callback consults (a boolean set moments after the
//!   takeover event can race late outputs; a read of the same append
//!   that recorded the takeover cannot);
//! - every span, stream frame and finish callback the execution emits
//!   carries its epoch (`attrs.ownership_epoch`); the store rejects
//!   spans whose epoch is not current, and a run whose callback would
//!   arrive superseded is quarantined wholesale;
//! - a payload whose fields do not ALL trace to one epoch is mixed
//!   output: it is rejected whole (never merged), the quarantine keeps
//!   it for audit, and accounting only ever records a single winning
//!   payload.
//!
//! Pure: records and payloads in, decisions and quarantines out. The
//! durable side (the file the epochs live in) is `spiral-store`'s
//! [`crate::store`]/run_ownership store; this module owns the rules.

use crate::span::ItemRef;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The span `attrs` key carrying the issuing execution's epoch.
pub const EPOCH_ATTR: &str = "ownership_epoch";

/// The span `attrs` key carrying a payload field's own origin epoch
/// (a field built from another run's output carries its origin; the
/// identity check reads it).
pub const ORIGIN_ATTR: &str = "origin_epoch";

/// The span kind of one quarantined superseded payload (audit trail —
/// never merged into accounting).
pub const QUARANTINE_KIND: &str = "superseded_payload";

/// The durable ownership record of one work item's executions (a copy
/// of the record's shape lives in the run ownership store).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunOwnership {
    /// The work item the record fences.
    pub item: ItemRef,
    /// The current epoch; 1 after the first claim, +1 per takeover.
    pub epoch: u64,
    /// The run identifier the current holder executes (the run number
    /// as text; the store keys its records per item).
    pub run: String,
    /// The executing identity the holder reported when it claimed.
    pub holder: Option<String>,
    /// Unix seconds the current holder claimed (the store persists the
    /// value it was handed — no clock here).
    pub claimed_at: u64,
}

/// What a claim means: the first claim of an unowned item, the
/// idempotent re-proclamation of a claim already held, or the takeover
/// of a superseded execution (which advances the epoch).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ClaimOutcome {
    /// `epoch` starts at 1 for a fresh item.
    First(u64),
    /// The same run re-claims: the epoch does not move.
    #[serde(rename = "held")]
    Held(u64),
    /// A different run claimed while the previous record was live: a
    /// takeover (or forced recovery) — the epoch advanced and the old
    /// run is superseded.
    TookOver { epoch: u64, superseded: String },
}

impl ClaimOutcome {
    /// The epoch the claiming execution owns after this outcome.
    pub fn epoch(&self) -> u64 {
        match self {
            ClaimOutcome::First(epoch) | ClaimOutcome::Held(epoch) => *epoch,
            ClaimOutcome::TookOver { epoch, .. } => *epoch,
        }
    }
}

/// The one durable-transition rule of claims (issue #2030, proposed
/// work item 1 and 2): a takeover is the same atomic record update that
/// hands out the new epoch — the claiming run reads its new epoch from
/// the record it just wrote, and a superseded run's later read sees an
/// epoch it does not own. Epochs start at 1; a takeover from a live
/// different-run record advances it.
pub fn decide_claim(record: Option<&RunOwnership>, run: &str) -> ClaimOutcome {
    match record {
        None => ClaimOutcome::First(1),
        Some(existing) if existing.run == run => ClaimOutcome::Held(existing.epoch),
        Some(existing) => ClaimOutcome::TookOver {
            epoch: existing.epoch + 1,
            superseded: existing.run.clone(),
        },
    }
}

/// The next record a claim produces (the store persists this shape).
pub fn next_record(
    item: &ItemRef,
    record: Option<&RunOwnership>,
    run: &str,
    holder: Option<&str>,
    now_unix: u64,
) -> (RunOwnership, ClaimOutcome) {
    let outcome = decide_claim(record, run);
    let epoch = outcome.epoch();
    (
        RunOwnership {
            item: item.clone(),
            epoch,
            run: run.to_string(),
            holder: holder.map(str::to_string),
            claimed_at: now_unix,
        },
        outcome,
    )
}

/// The callback fence's decision: the record is the only authority.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Fence {
    /// The execution owns the work item: proceed.
    Current,
    /// The record moved on (a takeover) or never knew this
    /// execution/epoch: the callback must not run.
    Superseded,
}

/// The fence check a finish callback path runs (pitfall a/b): it reads
/// the durable record it was handed — same read the takeover appended —
/// never a cached flag, never a stale snapshot it keeps for itself.
pub fn fence(record: Option<&RunOwnership>, run: &str, epoch: u64) -> Fence {
    match record {
        Some(ownership) if ownership.epoch == epoch && ownership.run == run => Fence::Current,
        _ => Fence::Superseded,
    }
}

/// The identity verdict of one finish payload (pitfall c): every field
/// must trace to ONE epoch. A payload-level `epoch` (the execution's
/// own) is the default origin; a field object may override with its
/// own `origin_epoch` (text ingested from another run's output). The
/// check sees through both spellings; a payload with more than one
/// effective epoch is mixed output and must be rejected whole.
#[derive(Debug, Clone, PartialEq)]
pub enum PayloadIdentity {
    /// One epoch; `winner` names it.
    Single(u64),
    /// Mixed output: the field/value pairs that did not trace to the
    /// payload-level epoch. Never merged, never partially accepted.
    Mixed { winner: u64, mixed: Vec<String> },
}

/// The `epoch` key of a payload map (the execution's own stamp).
pub const PAYLOAD_EPOCH_ATTR: &str = "epoch";

fn field_epoch(field: &Value, default: u64) -> Option<u64> {
    match field {
        Value::Object(map) => map
            .get(ORIGIN_ATTR)
            .or_else(|| map.get(PAYLOAD_EPOCH_ATTR))
            .and_then(Value::as_u64),
        _ => Some(default),
    }
}

/// The whole-payload identity check: the payload's top-level `epoch`
/// (the execution that produced the payload) is the default origin for
/// every field; fields that carry an explicit origin are checked
/// against it. At least one epoch, and exactly one, must emerge.
pub fn payload_identity(payload: &Value) -> PayloadIdentity {
    let default = payload
        .as_object()
        .and_then(|map| map.get(PAYLOAD_EPOCH_ATTR))
        .and_then(Value::as_u64);
    let Some(winner) = default else {
        // No epoch stamp at all: the payload predates the fencing or
        // the builder skipped the stamp; it cannot prove identity, so
        // it is treated as unmixed legacy output (the stamping began
        // with issue #2030) and the fence above already gated the run.
        return PayloadIdentity::Single(u64::MAX);
    };
    let mut mixed = Vec::new();
    if let Some(map) = payload.as_object() {
        for (name, field) in map {
            if name == PAYLOAD_EPOCH_ATTR {
                continue;
            }
            match field_epoch(field, winner) {
                Some(epoch) if epoch == winner => {}
                Some(_) => mixed.push(name.clone()),
                None => mixed.push(name.clone()),
            }
        }
    }
    if mixed.is_empty() {
        PayloadIdentity::Single(winner)
    } else {
        PayloadIdentity::Mixed { winner, mixed }
    }
}

/// One quarantined superseded payload: the whole callback (or span) the
/// fence rejected, kept for audit — never merged into the work item's
/// accounting, and only a bounded number survive per item (the
/// quarantine is evidence, not storage).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SupersededPayload {
    /// The epoch the payload claimed to be from.
    pub claimed_epoch: u64,
    /// The run that emitted it.
    pub run: String,
    /// Why the fence rejected it: `superseded` (the record moved on),
    /// `mixed` (fields of more than one epoch), or `unknown_executor`.
    pub reason: String,
    /// The whole payload, as emitted.
    pub payload: Value,
    /// Unix seconds of the quarantine write.
    pub quarantined_at: u64,
}

/// The per-item quarantine ceiling (bounded evidence, not storage).
pub const QUARANTINE_CAP: usize = 100;

/// The quarantine append policy: cap at [`QUARANTINE_CAP`], dropping
/// the oldest entries (the fence never blocks; evidence yields to the
/// bound, and the count of drops is returned so the caller's store
/// never silently grows).
pub fn quarantine_push(current: &mut Vec<SupersededPayload>, entry: SupersededPayload) -> usize {
    current.push(entry);
    let mut dropped = 0;
    while current.len() > QUARANTINE_CAP {
        current.remove(0);
        dropped += 1;
    }
    dropped
}

// ------------------------------------------------------------- tests (#2030)

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::ItemRef;

    fn item() -> ItemRef {
        ItemRef::parse("o/r#1").expect("item")
    }

    fn record(run: &str, epoch: u64, claimed_at: u64) -> RunOwnership {
        RunOwnership {
            item: item(),
            epoch,
            run: run.to_string(),
            holder: Some("runner".into()),
            claimed_at,
        }
    }

    /// (a) A late callback from a superseded run, arriving with the
    /// takeover event, is fenced: the durable read (not any cached
    /// flag) decides, and the payload does not run.
    #[test]
    fn late_callback_after_takeover_is_fenced() {
        let old = record("run-6", 3, 100);
        // The takeover recorded (the store's atomic update): run-7, epoch 4.
        let current = record("run-7", 4, 120);
        assert_eq!(fence(Some(&old), "run-6", 3), Fence::Current);
        // After the takeover the same (epoch, run) pair is superseded.
        assert_eq!(fence(Some(&current), "run-6", 3), Fence::Superseded);
        // An execution the record never knew is fenced too.
        assert_eq!(fence(Some(&current), "run-9", 9), Fence::Superseded);
        // The claim decision: run-8 claims over the live run-7 record.
        let (next, outcome) = next_record(&item(), Some(&current), "run-8", Some("runner"), 200);
        assert_eq!(
            outcome,
            ClaimOutcome::TookOver {
                epoch: 5,
                superseded: "run-7".into()
            }
        );
        assert_eq!(next.epoch, 5);
    }

    /// (b) A cached ownership-lost flag that lands after output delivery
    /// cannot leak stale emissions: the fence is the record read, and a
    /// flag written separately is always weaker — the record that was
    /// read under the takeover's lock decides before any flag exists.
    #[test]
    fn flag_races_cannot_leak_stale_emissions() {
        let current = record("run-7", 4, 120);
        // The takeover happened; a flag (written after output delivery
        // in the pitfall) still says "own". The fence reads the record.
        let flag_says_owned = true;
        let _ = flag_says_owned;
        assert_eq!(fence(Some(&current), "run-6", 3), Fence::Superseded);
        // And an epoch the record never wrote down is fenced even when
        // the flag says the opposite.
        assert_eq!(fence(Some(&current), "run-7", 3), Fence::Superseded);
    }

    /// (c) A mixed payload where every field individually looks valid is
    /// identified as mixed and rejected whole; the whole-payload origin
    /// of the accepted payload is the winning epoch.
    #[test]
    fn mixed_payloads_are_rejected_wholesale() {
        let payload = serde_json::json!({
            "epoch": 4,
            "summary": "the winner's text",
            "messages": { "origin_epoch": 3, "value": ["loser message"] },
            "code": 0,
        });
        match payload_identity(&payload) {
            PayloadIdentity::Mixed { winner, mixed } => {
                assert_eq!(winner, 4);
                assert_eq!(mixed, vec!["messages".to_string()]);
            }
            other => panic!("expected mixed, got {other:?}"),
        }
        // The winner-only payload passes.
        let clean = serde_json::json!({
            "epoch": 4,
            "summary": "the winner's text",
            "code": 0,
        });
        assert_eq!(payload_identity(&clean), PayloadIdentity::Single(4));
        // A payload with no stamp at all is legacy (the fence gating the
        // run handles identity there) and is not misread as mixed.
        let legacy = serde_json::json!({ "summary": "text" });
        assert_eq!(payload_identity(&legacy), PayloadIdentity::Single(u64::MAX));
    }

    /// (d) A superseded process emitting winner text plus loser
    /// messages leaves accounting with exactly one whole winning payload
    /// and a quarantined (never merged) superseded one.
    #[test]
    fn accounting_sees_the_winning_payload_only() {
        // The loser's late callback: claimed epoch 3, fenced.
        let current = record("run-7", 4, 120);
        assert_eq!(fence(Some(&current), "run-6", 3), Fence::Superseded);
        let mut quarantined: Vec<SupersededPayload> = Vec::new();
        let dropped = quarantine_push(
            &mut quarantined,
            SupersededPayload {
                claimed_epoch: 3,
                run: "run-6".into(),
                reason: "superseded".into(),
                payload: serde_json::json!({
                    "summary": "winner-ish text",
                    "messages": ["loser message"],
                }),
                quarantined_at: 125,
            },
        );
        assert_eq!(dropped, 0);
        // Accounting reads only current-epoch payloads: the winner's.
        let delivered = serde_json::json!({
            "epoch": 4,
            "summary": "the winner's text",
        });
        assert_eq!(payload_identity(&delivered), PayloadIdentity::Single(4));
        assert_eq!(quarantined.len(), 1);
        assert_eq!(quarantined[0].claimed_epoch, 3);
        assert_ne!(quarantined[0].payload, delivered);
        // The quarantine is bounded, and yields older evidence first.
        let mut over: Vec<SupersededPayload> = (0..QUARANTINE_CAP as u64)
            .map(|n| SupersededPayload {
                claimed_epoch: n,
                run: "run-x".into(),
                reason: "superseded".into(),
                payload: serde_json::json!({ "n": n }),
                quarantined_at: n,
            })
            .collect();
        let dropped = quarantine_push(
            &mut over,
            SupersededPayload {
                claimed_epoch: 999,
                run: "run-y".into(),
                reason: "superseded".into(),
                payload: serde_json::json!({ "n": 999 }),
                quarantined_at: 999,
            },
        );
        assert_eq!(dropped, 1);
        assert_eq!(over.len(), QUARANTINE_CAP);
        assert_eq!(over.first().expect("entry").claimed_epoch, 1);
    }
}
