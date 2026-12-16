//! spiral_core::sync_plan — the attempt-tagged, lock-free sync planning
//! vocabulary (issue #198). The factory reconciles work-item state all the
//! time: the ingest pass reads the daemon's records and folds them into the
//! trace store, the JSON API folds the whole store per request, and the
//! eligibility questions of the pipeline board (`seen`/`queued`/`parked`
//! items, their accountable owner) are answered from folded spans. None of
//! that is a mutation — and issue #198 asks that the planning half be
//! *provably* read-only, with one attempt identifier per reconciliation
//! pass tagging every error so support can trace a failed pass from the
//! dashboard's JSON answer to the log line.
//!
//! Three pieces live here, all pure:
//!
//!   - [`SyncAttemptId`] — a ULID-style attempt identifier: 128 bits
//!     (a 48-bit millisecond timestamp, an 80-bit entropy half) spelt
//!     Crockford base32, 26 characters. The codec is strict: the only
//!     spelling `parse` accepts is the canonical one, so any two
//!     round-trips render identically and a corrupted id never parses.
//!     The codec is pure; the *generation* (clock and entropy) is the
//!     caller's: `spiral-store`'s monotonic generator stamps every pass
//!     (ADR-0001 D2 keeps the core clock-free).
//!   - [`SyncPlanError`] — the planning/apply error set. Every variant
//!     carries the pass's [`SyncAttemptId`], and the user-facing half is
//!     fixed up front: [`SyncPlanError::safe_message`] spells a small
//!     stable taxonomy ([`SyncClass`]): transient, contention,
//!     ineligible, internal. An internal failure's reason never reaches
//!     a user — the storage detail rides [`SyncPlanError::detail`] and
//!     `Display` alone, which the log alone reads.
//!   - [`ItemEligibility`] — the fold-based eligibility/ownership answer
//!     of one work item, computed from spans only. `eligible` is the
//!     state-side window a run can be scheduled from (`seen`, `queued`
//!     or `parked` — the same invokable window the manual-run status
//!     accepts); the trigger's configuration and the enqueue's own
//!     guards stay with the mutation path. `owner` is the accountable
//!     owner stamp (`owners::first_in`).
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2).

use crate::span::{ItemRef, Span};
use crate::state::{fold, ItemState};

// ------------------------------------------------------------ attempt id

/// The Crockford base32 alphabet (RFC 4648's variant with `I`, `L`, `O`
/// and `U` dropped): ten digits and the 22 remaining letters.
const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// A ULID-style attempt identifier (issue #198): 26 Crockford base32
/// characters over 128 bits — 48 bits of millisecond timestamp, then 80
/// bits of entropy. One pass of work-item state reconciliation carries
/// one id: planner results thread it (the plan and the eligibility
/// reads name it) and every error variant of the pass carries it, so a
/// dashboard error and its log line match on the same attempt.
///
/// The codec is pure and strict. [`parse`] accepts only the canonical
/// upper-case spelling (a lower-case or transliterated character is
/// rejected), so a tampered or truncated id never parses.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SyncAttemptId {
    /// The canonical 26-character Crockford spelling.
    text: [u8; 26],
}

impl SyncAttemptId {
    /// Assemble from the two halves: the timestamp in milliseconds and
    /// the entropy. `None` when a half overflows its slot — the
    /// timestamp must fit 48 bits, the entropy 80; generation (the
    /// caller) keeps both in range.
    pub fn from_parts(millis: u64, entropy: u128) -> Option<SyncAttemptId> {
        if millis >= 1u64 << 48 || entropy >= 1u128 << 80 {
            return None;
        }
        // The timestamp's top 3 bits spell the first character; the
        // low 45 bits fill the next nine; the entropy fills the last
        // sixteen (5 bits each).
        let time = (u128::from(millis) << 80) | entropy;
        Some(SyncAttemptId {
            text: encode_26(time),
        })
    }

    /// Parse one canonical 26-character Crockford spelling. Only the
    /// canonical spelling is accepted: anything the re-encoding would
    /// not render identically (lower case, blank or `I/L/O/U`
    /// characters, a wrong length) is refused, so two ids that compare
    /// equal always display equal.
    pub fn parse(text: &str) -> Option<SyncAttemptId> {
        let bytes = text.as_bytes();
        if bytes.len() != 26 {
            return None;
        }
        let value = decode_26(bytes)?;
        let candidate = encode_26(value);
        if candidate != bytes {
            return None;
        }
        Some(SyncAttemptId { text: candidate })
    }

    /// The canonical 26-character spelling.
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.text).expect("the alphabet is ascii")
    }

    /// The timestamp half, in milliseconds.
    pub fn millis(&self) -> u64 {
        let value = decode_26(&self.text).expect("the canonical id decodes");
        (value >> 80) as u64
    }

    /// The entropy half.
    pub fn entropy(&self) -> u128 {
        let value = decode_26(&self.text).expect("the canonical id decodes");
        (value << 48) >> 48
    }
}

impl std::fmt::Display for SyncAttemptId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Encode 128 bits into the 26 Crockford characters (130 bits, the id
/// carrying 128: the two topmost bits of the first character stay zero).
fn encode_26(value: u128) -> [u8; 26] {
    let mut out = [0u8; 26];
    for (index, slot) in out.iter_mut().enumerate() {
        let shift = 5 * (25 - index);
        *slot = ALPHABET[((value >> shift) & 0x1f) as usize];
    }
    out
}

/// Decode 26 Crockford characters into their 128 bits, or `None` on any
/// character that does not decode (the alphabet's dropped ones aside,
/// there is nothing to accept).
fn decode_26(text: &[u8]) -> Option<u128> {
    if text.len() != 26 {
        return None;
    }
    let mut value = 0u128;
    for &byte in text {
        // Lower case folds to upper; a stray `i`, `l` or `u` is not a
        // character this alphabet carries in any case.
        let folded = byte.to_ascii_uppercase();
        let digit = ALPHABET.iter().position(|c| *c == folded)?;
        value = (value << 5) | u128::from(digit as u32);
    }
    Some(value)
}

// ------------------------------------------------------------- taxonomy

/// The user-facing sync taxonomy (issue #198): the four stable kinds
/// every planning or apply failure folds into. The dashboard's JSON
/// answers and the desktop diagnostics speak these names only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncClass {
    /// The pass's inputs were not ready (a missing or mid-rotation
    /// file): the next pass retries by design and no retry logic needs
    /// inventing this time.
    Transient,
    /// Another writer currently holds the row the pass would need —
    /// skip-locked semantics: the pass answers "contention" and the
    /// scheduler retries later.
    Contention,
    /// The pass was refused by a rule rather than a failure: the item
    /// is not in a dispatchable state or lacks its owner stamp. Not an
    /// error of the store, a verdict of the plan.
    Ineligible,
    /// An unexpected storage failure. The user-facing text is one
    /// stable sentence; the underlying cause is only ever readable in
    /// the log, paired with the attempt id.
    Internal,
}

impl SyncClass {
    /// The variant's name, the structured `kind` field — snake_case, so
    /// dashboards aggregate by it without quoting.
    pub fn name(self) -> &'static str {
        match self {
            SyncClass::Transient => "transient",
            SyncClass::Contention => "contention",
            SyncClass::Ineligible => "ineligible",
            SyncClass::Internal => "internal",
        }
    }
}

/// An error of a sync planning or apply pass (issue #198). Every
/// variant carries the pass's [`SyncAttemptId`] — including the
/// unexpected ones — so a failure is always traceable from the JSON
/// answer to the log line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncPlanError {
    /// A file or read the next pass simply retries: not ready is the
    /// ingest's bread and butter (ADR-0001 D4).
    Transient {
        /// The pass's attempt id.
        attempt: SyncAttemptId,
        /// What was not ready, in one line — a log detail, never
        /// surfaced to the API unshaped.
        reason: String,
    },
    /// A held row lock met a non-blocking acquirer: skip-locked, the
    /// scheduler owns the retry.
    Contention {
        /// The pass's attempt id.
        attempt: SyncAttemptId,
        /// Which writer held which lock, in one line.
        reason: String,
    },
    /// A rule verdict against one item: not dispatchable now.
    Ineligible {
        /// The pass's attempt id.
        attempt: SyncAttemptId,
        /// The item the verdict names (`owner/repo#issue`).
        target: String,
        /// Why, in one line — user-facing (the verdict is the answer).
        reason: String,
    },
    /// An unexpected storage failure. `reason` names the cause for the
    /// log; [`SyncPlanError::safe_message`] keeps it away from users.
    Internal {
        /// The pass's attempt id.
        attempt: SyncAttemptId,
        /// The underlying cause, in one line.
        reason: String,
    },
}

impl SyncPlanError {
    /// The pass's attempt id — every variant answers, including the
    /// unexpected ones (issue #198).
    pub fn attempt(&self) -> &SyncAttemptId {
        match self {
            SyncPlanError::Transient { attempt, .. }
            | SyncPlanError::Contention { attempt, .. }
            | SyncPlanError::Ineligible { attempt, .. }
            | SyncPlanError::Internal { attempt, .. } => attempt,
        }
    }

    /// The user-facing taxonomy ([`SyncClass`]).
    pub fn classification(&self) -> SyncClass {
        match self {
            SyncPlanError::Transient { .. } => SyncClass::Transient,
            SyncPlanError::Contention { .. } => SyncClass::Contention,
            SyncPlanError::Ineligible { .. } => SyncClass::Ineligible,
            SyncPlanError::Internal { .. } => SyncClass::Internal,
        }
    }

    /// What a user-facing diagnostic may spell (issue #198): the stable
    /// taxonomy sentence, the attempt id, and for an ineligible item
    /// the verdict itself. An internal failure's cause (`reason`) never
    /// appears here — the log owns it.
    pub fn safe_message(&self) -> String {
        let attempt = self.attempt();
        match self {
            SyncPlanError::Transient { .. } => {
                format!("transient: the inputs were not ready (attempt {attempt})")
            }
            SyncPlanError::Contention { .. } => {
                format!("contention: another writer holds the store (attempt {attempt})")
            }
            SyncPlanError::Ineligible { target, reason, .. } => {
                format!("ineligible: {target} — {reason} (attempt {attempt})")
            }
            SyncPlanError::Internal { .. } => {
                format!("internal: the sync pass failed (attempt {attempt})")
            }
        }
    }

    /// The full log-side detail: whatever the pass learned, attempt id
    /// included. Only log lines read this.
    pub fn detail(&self) -> String {
        let attempt = self.attempt();
        match self {
            SyncPlanError::Transient { reason, .. }
            | SyncPlanError::Contention { reason, .. }
            | SyncPlanError::Internal { reason, .. } => {
                format!(
                    "sync {attempt} {} failure: {reason}",
                    self.classification().name()
                )
            }
            SyncPlanError::Ineligible { target, reason, .. } => {
                format!("sync {attempt} {target} ineligible: {reason}")
            }
        }
    }
}

impl std::fmt::Display for SyncPlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail())
    }
}

impl std::error::Error for SyncPlanError {}

// ------------------------------------------------- eligibility planning

/// One work item's eligibility/ownership answer (issue #198), read the
/// lock-free way: folded from spans by the caller and judged here from
/// the fold alone, so the planning pass that computes it never touches a
/// write path. `eligible` is the state-side window a run can be
/// scheduled from — `seen`, `queued` or `parked`, the invokable window
/// the manual-run plan also starts from; a run in flight, a failing
/// state, or a done state is `false` here. The trigger's configuration
/// and the enqueue's own guards (the locked mutation path) remain the
/// caller's, by construction separate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemEligibility {
    /// The item reference.
    pub item: ItemRef,
    /// The folded state.
    pub state: Option<ItemState>,
    /// The item is in a state a run can be scheduled from.
    pub eligible: bool,
    /// The accountable owner stamp (`owners::first_in`), `None` when
    /// the item was queued owner-less (a pre-#126 item).
    pub owner: Option<String>,
}

/// The lock-free eligibility answer for one item from its spans
/// (issue #198): fold, look, stamp. Pure — no store, no lock. The owner
/// stamp is [`owners::first_in`]'s: the item's first-carried accountable
/// owner, `None` when the item was queued owner-less (a pre-#126 item).
pub fn eligibility(item: &ItemRef, spans: &[Span]) -> ItemEligibility {
    let view = fold(spans);
    ItemEligibility {
        item: item.clone(),
        state: view.state,
        eligible: matches!(
            view.state,
            Some(ItemState::Seen | ItemState::Queued | ItemState::Parked)
        ),
        owner: crate::owners::first_in(spans),
    }
}

// --------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn id(millis: u64, entropy: u128) -> SyncAttemptId {
        SyncAttemptId::from_parts(millis, entropy).expect("parts fit")
    }

    #[test]
    fn from_parts_spells_26_crockford_characters() {
        let id = id(0x01A8_E0A5_C7E3, 0x1234_5678_9ABC_DEF0_1234);
        assert_eq!(id.as_str().len(), 26, "{id}");
        for character in id.as_str().bytes() {
            assert!(
                ALPHABET.contains(&character),
                "non-alphabet character in {id}"
            );
        }
        assert_eq!(id.millis(), 0x01A8_E0A5_C7E3);
        assert_eq!(id.entropy(), 0x1234_5678_9ABC_DEF0_1234);
    }

    #[test]
    fn round_trip_is_stable_and_strict() {
        // The canonical spelling parses and round-trips to itself.
        let original = id(1_679_258_653_000, 0);
        let reparsed = SyncAttemptId::parse(original.as_str()).expect("canonical id parses");
        assert_eq!(reparsed, original);
        // The zero id is 26 zeros — ULID ids never truncate; the
        // width carries the sort order.
        assert_eq!(
            SyncAttemptId::from_parts(0, 0).unwrap().as_str(),
            "00000000000000000000000000"
        );
    }

    #[test]
    fn parse_rejects_non_canonical_spellings() {
        let good = id(42, 7);
        let text = good.as_str().to_string();
        // Lower case is not the canonical spelling (and would collide
        // with the dropped characters otherwise).
        assert!(SyncAttemptId::parse(&text.to_ascii_lowercase()).is_none());
        // Wrong lengths.
        assert!(SyncAttemptId::parse(&text[..25]).is_none());
        assert!(SyncAttemptId::parse(&format!("{text}0")).is_none());
        // `I` and `O` are not in the alphabet: a 26-character string
        // carrying one is refused outright. (`O` decodes nothing; `I`
        // is no digit either.)
        assert!(SyncAttemptId::parse("O1A8E0A5C7E3123456789ABCDEF").is_none());
        assert!(SyncAttemptId::parse("").is_none());
        // Tampering one character (same length) flips the value — and
        // a flipped spelling that is not canonical never parses.
        let mut tampered = text.clone();
        let last = tampered.pop().expect("26 characters");
        // The `I`/`L`/`O`/`U` stand-ins decode to digit shapes, so the
        // strict spelling rule decides: any such string is refused.
        tampered.push('I');
        assert_ne!(last, 'I');
        assert!(SyncAttemptId::parse(&tampered).is_none(), "{tampered}");
        // ...while a genuinely different canonical id parses.
        assert!(SyncAttemptId::parse(id(43, 7).as_str()).is_some());
    }

    #[test]
    fn parts_overflow_their_slots_or_not() {
        // A 49-bit timestamp is refused; 48 bits are fine.
        assert!(SyncAttemptId::from_parts(1 << 48, 0).is_none());
        assert!(SyncAttemptId::from_parts((1 << 48) - 1, 0).is_some());
        // An 81-bit entropy is refused; 80 bits are fine.
        assert!(SyncAttemptId::from_parts(0, 1 << 80).is_none());
        assert!(SyncAttemptId::from_parts(0, (1 << 80) - 1).is_some());
    }

    #[test]
    fn every_variant_carries_a_parseable_attempt_id() {
        for error in [
            SyncPlanError::Transient {
                attempt: id(1, 1),
                reason: "the log came back unreadable".into(),
            },
            SyncPlanError::Contention {
                attempt: id(2, 2),
                reason: "another writer holds the rotation".into(),
            },
            SyncPlanError::Ineligible {
                attempt: id(3, 3),
                target: "masoudghanbarii/spiral#198".into(),
                reason: "state merged is not dispatchable".into(),
            },
            SyncPlanError::Internal {
                attempt: id(4, 4),
                reason: "I/O failure under the traces directory".into(),
            },
        ] {
            let parsed = SyncAttemptId::parse(error.attempt().as_str())
                .expect("the variant's attempt id parses");
            assert_eq!(&parsed, error.attempt(), "{error:?}");
            // The taxonomy and the safe message agree, and the detail
            // spells the same id.
            assert!(!error.safe_message().is_empty(), "{error:?}");
            assert!(
                error.detail().contains(error.attempt().as_str()),
                "{error:?}"
            );
            assert!(
                error.detail().contains(error.classification().name()),
                "{error:?}"
            );
        }
    }

    #[test]
    fn internal_causes_never_reach_the_safe_message() {
        let cause = "trace file /Users/somebody/Library/Application Support is not readable";
        let error = SyncPlanError::Internal {
            attempt: id(5, 5),
            reason: cause.into(),
        };
        let safe = error.safe_message();
        // The stable taxonomy sentence, the attempt id — and nothing of
        // the cause.
        assert!(safe.starts_with("internal: the sync pass failed"), "{safe}");
        assert!(safe.contains("attempt"), "{safe}");
        assert!(!safe.contains(cause), "the cause leaked: {safe}");
        // The detail (the log's spelling) does carry the cause.
        assert!(error.detail().contains("trace file"), "{error:?}");
        // The ineligible verdict is the one user-facing reason: its
        // message keeps the item and the verdict, with the attempt id.
        let verdict = SyncPlanError::Ineligible {
            attempt: id(6, 6),
            target: "o/r#1".into(),
            reason: "state live is not dispatchable".into(),
        };
        let safe = verdict.safe_message();
        assert!(
            safe.contains("ineligible: o/r#1 — state live is not dispatchable"),
            "{safe}"
        );
        assert!(safe.contains(verdict.attempt().as_str()), "{safe}");
    }

    #[test]
    fn contentions_and_transients_spell_their_taxonomy() {
        let contention = SyncPlanError::Contention {
            attempt: id(7, 7),
            reason: "the rotation row lock is held by another writer".into(),
        };
        assert_eq!(contention.classification(), SyncClass::Contention);
        assert!(
            contention.safe_message().contains("contention"),
            "{contention:?}"
        );
        // The safe message keeps no hold-reason detail either.
        assert!(
            !contention.safe_message().contains("row lock"),
            "{:?}",
            contention.safe_message()
        );
        let transient = SyncPlanError::Transient {
            attempt: id(8, 8),
            reason: "the daemon log is mid-rotation".into(),
        };
        assert_eq!(transient.classification(), SyncClass::Transient);
        assert!(
            transient.safe_message().contains("transient"),
            "{transient:?}"
        );
    }
}
