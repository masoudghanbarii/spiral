//! spiral_core::payload — the shared immutable-payload handle (issue #1809).
//!
//! A run log line, a folded span list, or an API payload is *encoded* once
//! and then read again and again: every 1s tick of the Run tab, every
//! `/api/workitems` poll. When a tick's input is unchanged from the last
//! one, re-running that encode is wasted work that grows with the payload.
//! This module gives the two encoders — the transcript fold
//! ([`crate::transcript::blocks`]) and the work-item fold
//! ([`crate::state::fold`]) — one cached representation they share:
//!
//!   - [`PayloadRef`] is an Arc-wrapped, immutable payload plus a handle
//!     over whatever each encoder derived from it. It is only ever built
//!     from owned data, so pointer equality *is* content equality:
//!     mutation happens by producing a new payload (copy-on-write at the
//!     boundary), never by writing through a shared handle.
//!   - [`same_payload`] is the fast path: [`Arc::ptr_eq`] first (O(1),
//!     no content walk), content comparison only when the handles differ.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2).

use std::sync::Arc;

/// One immutable payload (issue #1809): the raw source a viewer encodes —
/// for the Run tab, the tail lines as one string; for the JSON API, the
/// item's spans — paired with the cached `encoded` representation of that
/// source (the transcript blocks / the work-item view).
///
/// Two properties make the fast path safe:
///
///   - **Immutable.** The payload is built once from owned data and never
///     written afterwards. A "changed" payload is a *new* [`PayloadRef`]
///     with new data — copy-on-write at the mutation boundary — so a
///     mutated buffer can never masquerade as the old one.
///   - **Handle-equal ⇒ content-equal.** Clones share the same
///     allocation, and [`same_payload`] recognises them with
///     [`Arc::ptr_eq`] in constant time.
///
/// ```
/// use spiral_core::payload::{PayloadRef, same_payload};
///
/// let first = PayloadRef::new("a".repeat(5000), 7, 1u8);
/// let clone = first.clone();
/// // Same handle: the fast path says "unchanged" without comparing 5000
/// // bytes.
/// assert!(same_payload(Some(&first), &clone));
/// // Equal content but a fresh handle: still unchanged, found by the
/// // content comparison.
/// let rebuilt = PayloadRef::new("a".repeat(5000), 7, 1u8);
/// assert!(same_payload(Some(&first), &rebuilt));
/// // Different content: a new handle, a new encode.
/// let changed = PayloadRef::new("b".repeat(5000), 7, 1u8);
/// assert!(!same_payload(Some(&first), &changed));
/// ```
#[derive(Clone, Debug)]
pub struct PayloadRef<T: Clone + std::fmt::Debug> {
    /// The shared, immutable payload bytes.
    data: Arc<str>,
    /// The payload's kind/tag — e.g. the run number the tail belongs to —
    /// compared before any payload walk.
    tag: u64,
    /// The cached encoding of `data` (transcript blocks, work-item view…).
    /// Built once by the encoder, re-used while `data` is unchanged.
    encoded: T,
}

impl<T: Clone + std::fmt::Debug> PayloadRef<T> {
    /// Wrap freshly owned `data` with its cached `encoded` form. This is
    /// the only way to build a payload: callers that still hold a mutable
    /// buffer must hand ownership over here (copy-on-write), so no handle
    /// can ever alias a buffer someone else can write.
    pub fn new(data: impl AsRef<str>, tag: u64, encoded: T) -> Self {
        Self {
            data: Arc::from(data.as_ref()),
            tag,
            encoded,
        }
    }

    /// The immutable payload bytes.
    pub fn data(&self) -> &str {
        &self.data
    }

    /// The payload's kind/tag.
    pub fn tag(&self) -> u64 {
        self.tag
    }

    /// The cached encoding, built once for this payload.
    pub fn encoded(&self) -> &T {
        &self.encoded
    }

    /// The cached encoding, by value.
    pub fn into_encoded(self) -> T {
        self.encoded
    }
}

impl<T: Clone + std::fmt::Debug> PartialEq for PayloadRef<T> {
    /// Tag and content equality — never pointer equality, so two
    /// independently built payloads with the same content compare equal.
    fn eq(&self, other: &Self) -> bool {
        self.tag == other.tag && self.data == other.data
    }
}

impl<T: Clone + std::fmt::Debug> Eq for PayloadRef<T> {}

/// The fast path (issue #1809): is `next` the same payload the encoders
/// already saw?
///
/// [`Arc::ptr_eq`] answers in constant time when both handles name the
/// same allocation — the case every incremental tick lands in, because
/// the unchanged tail re-delivers the same bytes and the caller keeps the
/// previous handle. Only when the pointers differ does this fall back to
/// a content comparison, so correctness never rides on the fast path.
///
/// `prev` is `None` on the first update: nothing is cached yet, so the
/// payload must be encoded.
pub fn same_payload<T: Clone + std::fmt::Debug>(
    prev: Option<&PayloadRef<T>>,
    next: &PayloadRef<T>,
) -> bool {
    match prev {
        None => false,
        Some(prev) => {
            if prev.tag == next.tag && Arc::ptr_eq(&prev.data, &next.data) {
                return true;
            }
            prev == next
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(s: &str, tag: u64, encoded: u8) -> PayloadRef<u8> {
        PayloadRef::new(s, tag, encoded)
    }

    #[test]
    fn first_payload_is_never_cached() {
        let first = payload("hello", 1, 42);
        assert!(!same_payload(None, &first));
        assert_eq!(first.encoded(), &42);
        assert_eq!(first.data(), "hello");
        assert_eq!(first.tag(), 1);
    }

    #[test]
    fn same_handle_is_equal_without_walking_content() {
        // A big payload cloned and re-delivered: the pointer fast path
        // must carry this in O(1). The content is 64 KiB so a content
        // walk would be visible in the cost, but correctness does not
        // depend on that — only speed does.
        let big = "x".repeat(64 * 1024);
        let first = payload(&big, 7, 1);
        let redelivered = first.clone();
        assert!(same_payload(Some(&first), &redelivered));
    }

    #[test]
    fn equal_content_different_handle_is_still_equal() {
        let first = payload("same bytes", 3, 1);
        let rebuilt = payload("same bytes", 3, 2);
        assert!(same_payload(Some(&first), &rebuilt));
    }

    #[test]
    fn different_content_is_never_equal() {
        let first = payload("same bytes", 3, 1);
        let changed = payload("other bytes", 3, 2);
        assert!(!same_payload(Some(&first), &changed));
    }

    #[test]
    fn different_tag_is_never_equal() {
        let run11 = payload("same bytes", 11, 1);
        let run12 = payload("same bytes", 12, 2);
        // Same content, different run: different payload, must re-encode.
        assert!(!same_payload(Some(&run11), &run12));
    }

    #[test]
    fn mutation_produces_a_new_handle_not_an_identity_hit() {
        // Copy-on-write at the boundary: the "mutated buffer" scenario.
        // Editing the source and handing it to `PayloadRef::new` builds a
        // fresh allocation, so the old handle can never alias it and the
        // fast path cannot produce a false identity hit.
        let mut owned = "first version".to_string();
        let before = PayloadRef::new(&owned, 1, 1);
        owned.push_str(" — appended");
        let after = PayloadRef::new(owned, 1, 2);
        assert!(!same_payload(Some(&before), &after));
        // The old handle still sees its own bytes: nothing wrote through.
        assert_eq!(before.data(), "first version");
    }

    #[test]
    fn clones_of_the_cached_payload_share_one_encoding() {
        // The cached representation travels with the handle: clones see
        // the same encoded value without re-deriving it.
        let first = PayloadRef::new(String::from("bytes"), 1, vec![1, 2, 3]);
        let clone = first.clone();
        assert_eq!(clone.encoded(), &vec![1, 2, 3]);
    }
}
