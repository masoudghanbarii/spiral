//! spiral_core::admission — the event-admission identity and the
//! ledger's record types (issue #249). Three pieces:
//!
//! * the *admission key* — [`admission_key`]: the event's
//!   delivery-independent identity with the webhook body fixed onto it
//!   ("source, event type, subject identifier and occurrence
//!   discriminator"). Two relays delivering one event derive one key,
//!   a redelivery derives the same key, and any genuinely new
//!   occurrence — a new comment, another label, an edit's new changes —
//!   derives a fresh one. The same derivation walks the queued job's
//!   payload ([`admission_key_from_job`]), so the ledger can note the
//!   run id at enqueue time without re-parsing a webhook frame;
//! * the *record* — one [`AdmissionRecord`], one JSONL line of the
//!   ledger under the store home (`intake/admissions.jsonl`,
//!   `spiral_store::intake_admissions` holds the file side): admitted once,
//!   disposition-updated by appends, never removed;
//! * the *fold* — [`fold_records`] reads the records back into
//!   [`LedgerEntry`]s: the first record for a key is the admission (and
//!   the identity), the later ones carry the run id and the
//!   disposition, and the newest write timestamp of a key is the
//!   recency the compaction's retention window reads (the entries that
//!   never meet the window may be compacted away, the rest never are).
//!
//! Pure: takes data and returns data. No file, no clock, no process
//! (ADR-0001 D2) — the file side and the wiring live at the edges.
//!
//! The disposition vocabulary ([`Disposition`]) is the ledger's whole
//! state machine: a failed acknowledgement updates the disposition and
//! keeps the entry — a consumed event is consumed whatever came of the
//! acknowledgement, and nothing re-admits it.

use crate::intake::{IntakeJob, WebhookEvent};
use crate::intake_registry::{event_key_parts, fnv1a_64};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The compaction's retention floor, in seconds (issue #249, pitfall
/// 3): fourteen days — the delivery-dedupe's full 7-day window plus a
/// week — so an admission record outlives the 7-day delivery ledger
/// cleanup and every per-item cooldown window with room to spare. The
/// intake compacts with the floor and the configured cooldown
/// (`admission_retention`); records younger than the retention are
/// never compacted away.
pub const ADMISSION_RETENTION: f64 = 14.0 * 24.0 * 3600.0;

/// The retention the intake compacts with: at least
/// [`ADMISSION_RETENTION`] and at least twice the configured cooldown —
/// twice, because a re-admitted event's cooldown is measured from the
/// *new* queueing, not the old one, and one full window of slack keeps
/// the ledger's judgement ahead of every gate that reads it.
pub fn admission_retention(cooldown_seconds: u64) -> f64 {
    ADMISSION_RETENTION.max(cooldown_seconds as f64 * 2.0)
}

/// The current disposition of an admitted event (issue #249). Written
/// as the record's `disposition` attribute; a disposition update
/// appends a record and never removes the entry, so a
/// [`Disposition::FailedAcknowledgement`] still guards the event
/// against re-admission forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    /// The event passed the gates and the ledger took its entry; the
    /// run id may or may not have landed yet.
    Admitted,
    /// The queued-ack comment landed for the event's run.
    Acknowledged,
    /// The queued-ack comment failed (or is still failing) for the
    /// event's run. The entry stays: the event is consumed.
    FailedAcknowledgement,
}

impl Disposition {
    /// The attribute spelling: `admitted`, `acknowledged`,
    /// `failed_acknowledgement`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Disposition::Admitted => "admitted",
            Disposition::Acknowledged => "acknowledged",
            Disposition::FailedAcknowledgement => "failed_acknowledgement",
        }
    }
}

/// One ledger line: an admission, a run-id note or a disposition
/// update — the key names the event, the rest of the fields say what
/// the line does. A record reads leniently on every field but
/// `event_key` and `at`, so an older schema's line (or a line a
/// half-written write left behind) still folds or is skipped by the
/// reader's malformed-line tolerance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdmissionRecord {
    /// The event's admission key ([`admission_key`]).
    pub event_key: String,
    /// The epoch the record was written at: the admission epoch on an
    /// admission line, the update epoch on the later ones.
    pub at: f64,
    /// The delivery GUID the lead line was admitted for
    /// (`None` on a note line — the key carries the identity).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
    /// The work item the event runs for (the canonical
    /// `owner/repo#issue` spelling), from the lead line only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    /// The run id the event's job took at enqueue (the id is assigned
    /// at enqueue time),
    /// noted the moment [`crate::intake::IntakeState::record_queued`]'s
    /// queue push answered it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<u64>,
    /// The disposition the line sets (`None` on a run-id note — the
    /// current disposition stands).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disposition: Option<Disposition>,
    /// RFC 3339 UTC of `at`, for the reader at a terminal.
    #[serde(default)]
    pub ts: String,
    /// The writer's per-attempt tag: unique per admission attempt, so
    /// of two racing writers of one key exactly one finds its own tag
    /// leading the key's records and answers "admitted" — the others
    /// answer "consumed" (the ledger's insert-or-check, issue #249
    /// pitfall 5).
    #[serde(default)]
    pub tag: String,
}

/// The folded truth of one admission key: the first record's identity,
/// the records' latest run id and disposition, the latest write's
/// recency.
#[derive(Debug, Clone, PartialEq)]
pub struct LedgerEntry {
    /// The event's admission key.
    pub key: String,
    /// The delivery GUID the admission named.
    pub delivery: Option<String>,
    /// The work item the event runs for.
    pub item: Option<String>,
    /// The run id noted for the event's job, `None` when no run id
    /// ever landed (an intake without a runner wiring, or a crash
    /// between the admission and the push — the reconcile names both).
    pub run: Option<u64>,
    /// The admission epoch: when the event was first admitted.
    pub admitted_at: f64,
    /// The current disposition.
    pub disposition: Disposition,
    /// The epoch of the key's newest record — the recency the
    /// compaction's retention window reads.
    pub recency: f64,
    /// RFC 3339 UTC of the admission (the lead record's `ts`).
    pub admitted_ts: String,
    /// The lead record's per-attempt tag — the writer the ledger's
    /// insert-or-check credits the admission to; the compaction
    /// re-emits it, so a compacted key keeps its admission's identity.
    pub tag: String,
}

/// Fold the ledger's records into current entries: for each key, the
/// first record supplies the identity (the admission), the later ones
/// override the run id and disposition, and the newest `at` is the
/// recency. Records arrive in file order; a key that appears first
/// keeps its place.
pub fn fold_records(records: &[AdmissionRecord]) -> Vec<LedgerEntry> {
    let mut order: Vec<String> = Vec::new();
    let mut folded: std::collections::BTreeMap<String, LedgerEntry> =
        std::collections::BTreeMap::new();
    for record in records {
        let entry = folded.entry(record.event_key.clone()).or_insert_with(|| {
            order.push(record.event_key.clone());
            LedgerEntry {
                key: record.event_key.clone(),
                delivery: record.delivery.clone(),
                item: record.item.clone(),
                run: None,
                admitted_at: record.at,
                disposition: Disposition::Admitted,
                recency: record.at,
                admitted_ts: record.ts.clone(),
                tag: record.tag.clone(),
            }
        });
        if entry.delivery.is_none() {
            entry.delivery = record.delivery.clone();
        }
        if entry.item.is_none() {
            entry.item = record.item.clone();
        }
        if let Some(run) = record.run {
            entry.run = Some(run);
        }
        if let Some(disposition) = record.disposition {
            entry.disposition = disposition;
        }
        if record.at > entry.recency {
            entry.recency = record.at;
        }
    }
    order
        .into_iter()
        .filter_map(|key| folded.remove(&key))
        .collect()
}

/// The ledger entries admitted but never queued, older than `grace`
/// (issue #249, pitfall 4): run-less, still `admitted`, and their
/// recency older than the grace window. One is either a claim that
/// consumed the event at another layer (never queued) or an intake
/// that died between the admission and the enqueue — consumed either
/// way (the ledger refuses the event forever); the reconcile names the
/// keys so the warning rides the startup instead of surfacing as a
/// surprise duplicate.
pub fn orphaned(entries: &[LedgerEntry], now: f64, grace: f64) -> Vec<String> {
    entries
        .iter()
        .filter(|entry| {
            entry.run.is_none()
                && entry.disposition == Disposition::Admitted
                && entry.recency <= now - grace
        })
        .map(|entry| entry.key.clone())
        .collect()
}

impl AdmissionRecord {
    /// The entry this record ADMITS when its append leads the key's
    /// lines (the CLI's fold of its own lead record, and the
    /// tests'): the record is the identity, the admission state is
    /// what it says.
    pub fn as_entry(&self) -> LedgerEntry {
        LedgerEntry {
            key: self.event_key.clone(),
            delivery: self.delivery.clone(),
            item: self.item.clone(),
            run: self.run,
            admitted_at: self.at,
            disposition: self.disposition.unwrap_or(Disposition::Admitted),
            recency: self.at,
            admitted_ts: self.ts.clone(),
            tag: self.tag.clone(),
        }
    }
}

/// The admission key of a webhook event (issue #249): the event-identity
/// of the registry (issue #127) with the webhook body's own occurrence
/// discriminator FNV-1a'd onto it — `…|<16 hex>`. The same body derives
/// the same key whatever relay carried it; a new comment, a new label
/// or an edit's new changes derive fresh bodies and fresh keys.
///
/// `None` when the payload names no work item (nothing is claimable):
/// the gates refuse it before the ledger is ever consulted.
pub fn admission_key(event: &WebhookEvent) -> Option<String> {
    let key = crate::intake_registry::intake_event_key(event)?;
    let body = event.body.as_ref()?;
    Some(format!(
        "{key}|{:016x}",
        fnv1a_64(body.to_string().as_bytes())
    ))
}

/// The same key, from the queued job the event became: the job carries
/// the event type, the action and the webhook body as its payload, so
/// the ledger's run-id note and disposition updates key the same
/// identity without a re-parse. `None` when the job carries no body (a
/// payload-less job cannot fix an occurrence).
pub fn admission_key_from_job(job: &IntakeJob) -> Option<String> {
    let payload = job.payload.as_ref()?;
    let comment = payload.get("comment");
    let comment_id = comment.and_then(|c| c.get("id")).and_then(Value::as_u64);
    let comment_body = comment.and_then(|c| c.get("body")).and_then(Value::as_str);
    let key = event_key_parts(&job.item, &job.event, &job.action, comment_id, comment_body)?;
    Some(format!(
        "{key}|{:016x}",
        fnv1a_64(payload.to_string().as_bytes())
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_webhook_and_job_paths_derive_one_key() {
        let event = crate::intake::WebhookEvent::parse(&crate::intake::SseEvent {
            event: "issues".into(),
            delivery: "del-1".into(),
            signature: None,
            data: r#"{"action": "opened", "repository": {"full_name": "o/r"},
                      "issue": {"number": 7}, "sender": {"login": "me"}}"#
                .into(),
        });
        let key = admission_key(&event).unwrap();
        let job = IntakeJob {
            item: event.item().unwrap(),
            event: "issues".into(),
            action: "opened".into(),
            delivery: "del-1".into(),
            queued_epoch: 0.0,
            payload: event.body.clone(),
            owner: None,
            runner: None,
            model: None,
            force_start: false,
            stage: String::new(),
            step: String::new(),
        };
        assert_eq!(admission_key_from_job(&job).as_deref(), Some(key.as_str()));
    }

    #[test]
    fn a_payload_less_job_derives_no_key() {
        let job = IntakeJob {
            item: crate::span::ItemRef::parse("o/r#7").unwrap(),
            event: "issues".into(),
            action: "opened".into(),
            delivery: "del-1".into(),
            queued_epoch: 0.0,
            payload: None,
            owner: None,
            runner: None,
            model: None,
            force_start: false,
            stage: String::new(),
            step: String::new(),
        };
        assert_eq!(admission_key_from_job(&job), None);
    }

    #[test]
    fn the_retention_floor_beats_the_cooldown() {
        assert_eq!(admission_retention(420), ADMISSION_RETENTION);
        let long_cooldown: u64 = 30 * 24 * 3600;
        assert!(admission_retention(long_cooldown) > ADMISSION_RETENTION);
    }

    /// The in-module fold test keeps the record/fold contract beside the
    /// record type; the store and the integration suites grow it too.
    #[test]
    fn the_fold_keeps_identity_and_the_late_records_override() {
        let base = r#"o/r#7:issues:labeled|1111111111111111"#;
        let records = vec![
            AdmissionRecord {
                event_key: base.into(),
                at: 10.0,
                delivery: Some("del-a".into()),
                item: Some("o/r#7".into()),
                run: None,
                disposition: Some(Disposition::Admitted),
                ts: "t".into(),
                tag: "del-a:0".into(),
            },
            AdmissionRecord {
                event_key: base.into(),
                at: 11.0,
                delivery: None,
                item: None,
                run: Some(5),
                disposition: None,
                ts: "t".into(),
                tag: String::new(),
            },
            AdmissionRecord {
                event_key: base.into(),
                at: 12.0,
                delivery: None,
                item: None,
                run: None,
                disposition: Some(Disposition::FailedAcknowledgement),
                ts: "t".into(),
                tag: String::new(),
            },
        ];
        let entries = fold_records(&records);
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.key, base);
        assert_eq!(entry.delivery.as_deref(), Some("del-a"));
        assert_eq!(entry.item.as_deref(), Some("o/r#7"));
        assert_eq!(entry.run, Some(5));
        assert_eq!(entry.disposition, Disposition::FailedAcknowledgement);
        assert_eq!(entry.admitted_at, 10.0);
        assert_eq!(entry.recency, 12.0);
    }

    /// Pitfall 4: the run-less, still-admitted, stale entries are the
    /// orphans — and nothing else is. A run-noted entry ran; a
    /// failed-acknowledgement's intake is elsewhere; a fresh entry may
    /// still be in-flight between the admission and the push.
    #[test]
    fn the_reconcile_names_only_the_run_less_and_stale() {
        let now = 4000.0;
        let grace = 3600.0;
        let make =
            |key: &str, run: Option<u64>, disposition: Disposition, recency: f64| LedgerEntry {
                key: key.to_string(),
                delivery: Some("del".into()),
                item: Some("o/r#7".into()),
                run,
                admitted_at: recency,
                disposition,
                recency,
                admitted_ts: "t".into(),
                tag: "t".into(),
            };
        let entries = vec![
            // The orphan: admitted, never queued, recency past the
            // grace — an intake died between its ledger append and its
            // queue push. Consumed either way; the reconcile names it.
            make(
                "o/r#7:issues:opened:1111111111111111",
                None,
                Disposition::Admitted,
                10.0,
            ),
            // A fresh admission inside the grace: may still be in
            // flight, not an orphan.
            make(
                "o/r#7:issues:opened:2222222222222222",
                None,
                Disposition::Admitted,
                3999.5,
            ),
            // A run-noted entry: the job ran — never an orphan.
            make(
                "o/r#7:issues:opened:3333333333333333",
                Some(9),
                Disposition::Admitted,
                10.0,
            ),
            // A failed acknowledgement: the intake lives elsewhere —
            // never an orphan either.
            make(
                "o/r#7:issues:opened:4444444444444444",
                None,
                Disposition::FailedAcknowledgement,
                10.0,
            ),
        ];
        assert_eq!(
            orphaned(&entries, now, grace),
            vec!["o/r#7:issues:opened:1111111111111111".to_string()],
            "exactly the run-less, admitted, stale entry is named"
        );
    }
}
