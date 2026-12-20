//! Schedule-edit form validation (issue #289).
//!
//! The schedule-edit form submits every field as a string. The classic
//! pitfall is letting a cleared or non-numeric field ride through: an empty
//! numeric field silently parsed as `0` rewrites the schedule to something
//! nobody asked for, and the user only finds out when the scheduler does
//! the wrong thing. This module is the guard: it takes the submitted form
//! strings, the field specs, and the *original* stored values, and returns
//! structured field-level errors plus the values to keep.
//!
//! The two rules the pitfalls taught:
//!
//! 1. Empty, whitespace-only, and non-numeric input on a numeric field is
//!    rejected with an error naming the field — never coerced to zero.
//! 2. A *cleared* field preserves its original value. The edit is not
//!    applied (errors are returned so the form shows them inline), and the
//!    stored value is never replaced by a zeroed-out parse.
//!
//! Pure domain data — takes data, returns data (ADR-0001 D2).

use std::collections::BTreeMap;
use std::fmt;

/// What a form field expects, so the validator knows what "invalid" means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    /// Free text: must be present and non-blank when required; stored
    /// trimmed.
    Text,
    /// A non-negative whole number. Parsed strictly: ASCII digits only —
    /// no signs, no decimal points, no separators, no whitespace inside.
    UnsignedInt,
}

/// One field of the schedule-edit form: its wire name, its kind, and
/// whether it may be left empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldSpec {
    /// The form field's wire name, e.g. `interval_secs`.
    pub name: &'static str,
    /// What valid input looks like for this field.
    pub kind: FieldKind,
    /// `true` when the field must carry a value (a cleared *optional*
    /// numeric field preserves its original; a cleared required field is
    /// an error).
    pub required: bool,
}

/// The schedule-edit form's fields, in render order. Kept here so the form
/// layer, the validator, and the tests never disagree about the shape.
pub const SCHEDULE_EDIT_FIELDS: &[FieldSpec] = &[
    FieldSpec {
        name: "command",
        kind: FieldKind::Text,
        required: true,
    },
    FieldSpec {
        name: "interval_secs",
        kind: FieldKind::UnsignedInt,
        required: true,
    },
    FieldSpec {
        name: "retry_limit",
        kind: FieldKind::UnsignedInt,
        required: false,
    },
    FieldSpec {
        name: "priority",
        kind: FieldKind::UnsignedInt,
        required: false,
    },
];

/// One rejected field: the field's wire name and a message fit to render
/// inline under the input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldError {
    /// The offending field's wire name, so the form can place the message
    /// under the right input.
    pub field: &'static str,
    /// The human-readable rejection reason.
    pub message: String,
}

impl fmt::Display for FieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

/// The outcome of validating a submitted schedule edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleEditResult {
    /// The values to keep after this submission: every field either holds
    /// the accepted (trimmed) submission or, when the submission was
    /// cleared, the *original* value — never a zero-coerced parse.
    pub values: BTreeMap<String, String>,
    /// Field-level errors, in field order. Non-empty means the edit must
    /// not be applied.
    pub errors: Vec<FieldError>,
}

impl ScheduleEditResult {
    /// Whether every field passed: the form applies [`values`](Self::values).
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }

    /// The errors for one field, so the form can render them inline under
    /// the matching input.
    pub fn errors_for(&self, field: &str) -> Vec<&FieldError> {
        self.errors.iter().filter(|e| e.field == field).collect()
    }
}

/// Validate a submitted schedule edit.
///
/// - `submitted` maps each form field's wire name to the string the form
///   sent; a field absent from the map (or sent as `None`) counts as
///   cleared.
/// - `original` holds the currently stored value per field — the value a
///   cleared field must preserve.
///
/// Rules:
///
/// - A required text field that is missing, empty, or whitespace-only is
///   rejected ("cannot be empty"); accepted text is stored trimmed.
/// - A numeric field that is non-numeric (signs, decimals, letters,
///   separators) is rejected; the original value is preserved.
/// - A numeric field that was *cleared* is rejected with "preserved the
///   original value" — the original is kept verbatim, never re-parsed to
///   zero. A cleared required numeric field gets the same treatment plus
///   the emptiness note.
/// - Unknown fields in `submitted` are ignored (the form and the spec list
///   are owned by the same layer and must agree).
pub fn validate_schedule_edit(
    submitted: &BTreeMap<String, Option<String>>,
    original: &BTreeMap<String, String>,
) -> ScheduleEditResult {
    let mut values = BTreeMap::new();
    let mut errors = Vec::new();

    for spec in SCHEDULE_EDIT_FIELDS {
        let field = spec.name;
        let cleared = match submitted.get(field) {
            None => true,
            Some(None) => true,
            Some(Some(v)) => v.trim().is_empty(),
        };
        let original_value = original.get(field).cloned().unwrap_or_default();

        if cleared {
            // Pitfall #1 (issue #289): a cleared field preserves the
            // original — it is never silently parsed as zero.
            if spec.required {
                errors.push(FieldError {
                    field,
                    message: "cannot be empty".into(),
                });
            } else {
                errors.push(FieldError {
                    field,
                    message: format!(
                        "left empty — the original value {original_value:?} was \
                                preserved, nothing was reset to zero"
                    ),
                });
            }
            values.insert(field.into(), original_value);
            continue;
        }

        let raw = submitted
            .get(field)
            .and_then(|v| v.as_deref())
            .unwrap_or_default();
        let trimmed = raw.trim();

        match spec.kind {
            FieldKind::Text => {
                values.insert(field.into(), trimmed.to_owned());
            }
            FieldKind::UnsignedInt => match parse_unsigned(trimmed) {
                Some(n) => {
                    values.insert(field.into(), n.to_string());
                }
                None => {
                    errors.push(FieldError {
                        field,
                        message: format!(
                            "{trimmed:?} is not a whole number — the original value \
                             {original_value:?} was preserved"
                        ),
                    });
                    values.insert(field.into(), original_value);
                }
            },
        }
    }

    ScheduleEditResult { values, errors }
}

/// Strict non-negative-integer parse: ASCII digits only, at least one.
/// Rejects `+5`, `-1`, `1.5`, `1_000`, ` 5 ` (callers trim first), and
/// anything with non-ASCII digit characters.
fn parse_unsigned(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn original() -> BTreeMap<String, String> {
        let mut m = BTreeMap::new();
        m.insert("command".into(), "make test".into());
        m.insert("interval_secs".into(), "3600".into());
        m.insert("retry_limit".into(), "3".into());
        m.insert("priority".into(), "5".into());
        m
    }

    fn submitted(pairs: &[(&str, &str)]) -> BTreeMap<String, Option<String>> {
        let mut m = BTreeMap::new();
        for (k, v) in pairs {
            m.insert((*k).into(), Some((*v).into()));
        }
        m
    }

    /// Regression test for pitfall #1: a cleared numeric field must
    /// preserve the original value and surface an error — never coerce to
    /// zero. Fails against any implementation that parses "" as 0.
    #[test]
    fn cleared_numeric_field_preserves_original_never_zero() {
        let sub = submitted(&[
            ("command", "make test"),
            ("interval_secs", ""),
            ("retry_limit", "3"),
            ("priority", "5"),
        ]);
        let result = validate_schedule_edit(&sub, &original());
        assert!(
            !result.is_ok(),
            "a cleared required field must be rejected, got {:?}",
            result.errors
        );
        assert_eq!(
            result.values.get("interval_secs").map(String::as_str),
            Some("3600"),
            "the cleared field must keep the original 3600, not 0"
        );
        assert!(result
            .errors_for("interval_secs")
            .iter()
            .any(|e| e.message.contains("cannot be empty")));
    }

    /// A cleared *optional* numeric field also preserves its original and
    /// reports why (so the form can show it inline), rather than dropping
    /// the stored value.
    #[test]
    fn cleared_optional_field_preserves_original_with_explanation() {
        let sub = submitted(&[
            ("command", "make test"),
            ("interval_secs", "3600"),
            ("retry_limit", "   "),
            ("priority", "5"),
        ]);
        let result = validate_schedule_edit(&sub, &original());
        assert!(!result.is_ok());
        assert_eq!(
            result.values.get("retry_limit").map(String::as_str),
            Some("3"),
            "the cleared optional field keeps the original 3"
        );
        let errs = result.errors_for("retry_limit");
        assert_eq!(errs.len(), 1);
        assert!(errs[0].message.contains("preserved"));
    }

    /// Regression test: non-numeric input on a numeric field is rejected
    /// with a field-level error naming the field, and the original is
    /// preserved. Fails against an implementation that accepts anything
    /// `parse` tolerates or silently zeroes.
    #[test]
    fn non_numeric_input_is_rejected_per_field() {
        for bad in ["abc", "1.5", "-4", "+7", "12x", "1_000", "٣٦٠٠"] {
            let sub = submitted(&[
                ("command", "make test"),
                ("interval_secs", bad),
                ("retry_limit", "3"),
                ("priority", "5"),
            ]);
            let result = validate_schedule_edit(&sub, &original());
            assert!(!result.is_ok(), "{bad:?} must be rejected as non-numeric");
            assert!(
                result.errors_for("interval_secs").len() == 1,
                "{bad:?} must produce exactly one error on interval_secs"
            );
            assert_eq!(
                result.values.get("interval_secs").map(String::as_str),
                Some("3600"),
                "{bad:?} must not overwrite the stored value"
            );
        }
    }

    /// A required text field that is empty or whitespace-only is rejected;
    /// accepted text is trimmed.
    #[test]
    fn blank_text_field_is_rejected_valid_text_is_trimmed() {
        for blank in ["", " ", "\t\n"] {
            let sub = submitted(&[
                ("command", blank),
                ("interval_secs", "3600"),
                ("retry_limit", "3"),
                ("priority", "5"),
            ]);
            let result = validate_schedule_edit(&sub, &original());
            assert!(!result.is_ok(), "{blank:?} must be rejected");
            assert_eq!(result.errors_for("command").len(), 1);
        }
        let sub = submitted(&[
            ("command", "  make test  "),
            ("interval_secs", " 7200 "),
            ("retry_limit", "3"),
            ("priority", "5"),
        ]);
        let result = validate_schedule_edit(&sub, &original());
        assert!(result.is_ok(), "valid edits must pass: {:?}", result.errors);
        assert_eq!(
            result.values.get("command").map(String::as_str),
            Some("make test")
        );
        assert_eq!(
            result.values.get("interval_secs").map(String::as_str),
            Some("7200")
        );
    }

    /// A missing field in the submission counts as cleared — the original
    /// is preserved and the field is flagged, so a form that drops a field
    /// entirely cannot reset it.
    #[test]
    fn missing_field_counts_as_cleared() {
        let mut sub = submitted(&[("command", "make test"), ("interval_secs", "3600")]);
        sub.remove("retry_limit");
        sub.remove("priority");
        let result = validate_schedule_edit(&sub, &original());
        assert!(!result.is_ok());
        assert_eq!(
            result.values.get("retry_limit").map(String::as_str),
            Some("3")
        );
        assert_eq!(result.values.get("priority").map(String::as_str), Some("5"));
    }
}
