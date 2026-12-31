//! spiral_core::untrusted - cleaning of values that come from outside this
//! process (issue #5208). Terminal escapes, control characters and the
//! characters that reorder or split a displayed line are removed; printable
//! text, spaces and apostrophes included, passes unchanged.

use serde_json::{Map, Value};

/// The rule a cleaned span records, so a later reader can tell how.
pub const POLICY: &str = "control-v1";

/// The span attribute that names [`POLICY`]; set only when something was
/// removed.
pub const POLICY_ATTR: &str = "sanitize_policy";

/// The fields that name a place. One that is not clean is left out: a
/// repaired path or host would point somewhere nobody named.
const PLACE_KEYS: [&str; 2] = ["worktree", "host"];

/// `text` safe to draw: newlines and tabs stay.
#[must_use]
pub fn display_safe(text: &str) -> String {
    crate::credential_session::sanitize_untrusted_text(text)
        .chars()
        .filter(|c| {
            !matches!(
                c,
                '\u{061c}'
                    | '\u{200e}'
                    | '\u{200f}'
                    | '\u{2028}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}'
            )
        })
        .collect()
}

/// Clean every string and key of `attrs` in place; true when anything was
/// changed or left out.
pub fn clean_attrs(attrs: &mut Map<String, Value>) -> bool {
    let mut changed = false;
    for (key, mut value) in std::mem::take(attrs) {
        let clean_key = display_safe(&key);
        changed |= clean_key != key;
        if PLACE_KEYS.contains(&clean_key.as_str()) {
            if let Value::String(place) = &value {
                if display_safe(place) != *place || place.contains(['\n', '\t']) {
                    changed = true;
                    continue;
                }
            }
        }
        changed |= clean_value(&mut value);
        attrs.insert(clean_key, value);
    }
    changed
}

fn clean_value(value: &mut Value) -> bool {
    match value {
        Value::String(text) => {
            let clean = display_safe(text);
            let changed = clean != *text;
            *text = clean;
            changed
        }
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |changed, item| clean_value(item) | changed),
        Value::Object(map) => clean_attrs(map),
        _ => false,
    }
}
