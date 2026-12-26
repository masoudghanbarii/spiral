//! spiral-core::plural — plural-aware count formatting (issue #1462).
//!
//! A shared helper for rendering counts inside status lines, labels and
//! toasts. Implements English plural rules with three forms:
//!
//! - **zero**: used when count == 0 (e.g. "0 sessions", "no sessions")
//! - **one**: used when count == 1 (e.g. "1 session")
//! - **other**: used for all other counts (e.g. "2 sessions")
//!
//! This module is pure domain logic — no I/O, no dependencies beyond
//! the standard library. It enforces the plural rules at the framework
//! level so that new features (session search, run views, command
//! palette feedback) cannot regress to "1 sessions" bugs.

/// English plural rules: zero, one, other.
///
/// Returns the plural form to use for a given count:
/// - `count == 0` → `"zero"`
/// - `count == 1` → `"one"`
/// - otherwise → `"other"`
pub fn plural_form(count: usize) -> &'static str {
    match count {
        0 => "zero",
        1 => "one",
        _ => "other",
    }
}

/// Format a count with a singular and plural noun.
///
/// # Examples
///
/// ```
/// use spiral_core::plural::count_phrase;
///
/// assert_eq!(count_phrase(0, "session", "sessions"), "0 sessions");
/// assert_eq!(count_phrase(1, "session", "sessions"), "1 session");
/// assert_eq!(count_phrase(2, "session", "sessions"), "2 sessions");
/// assert_eq!(count_phrase(5, "item", "items"), "5 items");
/// assert_eq!(count_phrase(100, "run", "runs"), "100 runs");
/// ```
pub fn count_phrase(count: usize, singular: &str, plural: &str) -> String {
    match plural_form(count) {
        "one" => format!("{} {}", count, singular),
        _ => format!("{} {}", count, plural),
    }
}

/// Format a count with zero, one, and other forms.
///
/// The `zero` form is used when count == 0, allowing you to specify
/// a different phrase for the zero case (e.g. "no sessions" instead
/// of "0 sessions").
///
/// # Examples
///
/// ```
/// use spiral_core::plural::count_phrase_zero;
///
/// assert_eq!(count_phrase_zero(0, "session", "sessions", "no sessions"), "no sessions");
/// assert_eq!(count_phrase_zero(1, "session", "sessions", "no sessions"), "1 session");
/// assert_eq!(count_phrase_zero(2, "session", "sessions", "no sessions"), "2 sessions");
/// ```
pub fn count_phrase_zero(count: usize, singular: &str, plural: &str, zero: &str) -> String {
    match plural_form(count) {
        "zero" => zero.to_string(),
        "one" => format!("{} {}", count, singular),
        _ => format!("{} {}", count, plural),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plural_form_zero() {
        assert_eq!(plural_form(0), "zero");
    }

    #[test]
    fn plural_form_one() {
        assert_eq!(plural_form(1), "one");
    }

    #[test]
    fn plural_form_other() {
        assert_eq!(plural_form(2), "other");
        assert_eq!(plural_form(5), "other");
        assert_eq!(plural_form(100), "other");
    }

    #[test]
    fn count_phrase_basic() {
        // Count=0: uses plural form
        assert_eq!(count_phrase(0, "session", "sessions"), "0 sessions");

        // Count=1: uses singular
        assert_eq!(count_phrase(1, "session", "sessions"), "1 session");

        // Count=2: uses plural
        assert_eq!(count_phrase(2, "session", "sessions"), "2 sessions");

        // Count=5: uses plural
        assert_eq!(count_phrase(5, "item", "items"), "5 items");

        // Count=100: uses plural
        assert_eq!(count_phrase(100, "run", "runs"), "100 runs");
    }

    #[test]
    fn count_phrase_zero_special() {
        // Count=0 with custom zero phrase
        assert_eq!(
            count_phrase_zero(0, "session", "sessions", "no sessions"),
            "no sessions"
        );

        // Count=1 still uses singular
        assert_eq!(
            count_phrase_zero(1, "session", "sessions", "no sessions"),
            "1 session"
        );

        // Count=2 still uses plural
        assert_eq!(
            count_phrase_zero(2, "session", "sessions", "no sessions"),
            "2 sessions"
        );
    }

    #[test]
    fn regression_no_one_sessions() {
        // The bug: count=1 must never render "1 sessions"
        assert_eq!(count_phrase(1, "session", "sessions"), "1 session");
        assert!(!count_phrase(1, "session", "sessions").contains("sessions"));
    }

    #[test]
    fn regression_zero_handling() {
        // Count=0 must be handled explicitly
        assert_eq!(count_phrase(0, "item", "items"), "0 items");
        assert_eq!(
            count_phrase_zero(0, "item", "items", "no items"),
            "no items"
        );
    }
}
