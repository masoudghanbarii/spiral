//! spiral_script::value — the JavaScript value the interpreter moves
//! (issue #201). One enum for null, undefined, booleans, doubles,
//! strings, arrays and objects, with the exact conversions to and
//! from `serde_json::Value` (the SDK operations speak JSON, the
//! interpreter speaks scripts) and the coercions the dialect's
//! operators apply.

use serde_json::{Map, Number as JsonNumber, Value as Json};
use std::cmp::Ordering;

/// One JavaScript value.
#[derive(Debug, Clone, PartialEq)]
pub enum JsValue {
    /// `undefined` — a missing property's answer.
    Undefined,
    /// `null`.
    Null,
    /// A boolean.
    Bool(bool),
    /// A number (IEEE double).
    Num(f64),
    /// A string.
    Str(String),
    /// An array.
    Arr(Vec<JsValue>),
    /// An object (keys in insertion order; the dialect keeps every
    /// object small, so a Vec of pairs is plenty and preserves the
    /// order the script wrote; a repeated key's latest write wins
    /// every read).
    Obj(Vec<(String, JsValue)>),
    /// A host object: the SDK's `spiral`, the `Math` and `JSON`
    /// helpers, the conversion builtins. Not data — never JSON, and
    /// a script cannot write through one.
    Host(HostRef),
}

/// Which host object a [`JsValue::Host`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostRef {
    /// The `spiral` object: the SDK's operations.
    Spiral,
    /// The `Math` numeric helpers.
    Math,
    /// The `JSON` stringify/parse helpers.
    Json,
    /// The conversion builtins' marker (`Number`, `String`,
    /// `Boolean`).
    Builtin,
}

impl JsValue {
    /// The truthiness the dialect's `if` and `&&`/`||` apply.
    pub fn truthy(&self) -> bool {
        match self {
            JsValue::Undefined | JsValue::Null | JsValue::Bool(false) => false,
            JsValue::Bool(true) => true,
            JsValue::Num(n) => *n != 0.0 && !n.is_nan(),
            JsValue::Str(s) => !s.is_empty(),
            JsValue::Arr(v) => !v.is_empty(),
            JsValue::Obj(_) | JsValue::Host(_) => true,
        }
    }

    /// The loose equality the dialect's `==` applies: numbers to
    /// numbers, strings to strings, booleans to booleans; null equals
    /// only null and undefined (and vice versa); everything else by
    /// identity of shape.
    pub fn loosely_eq(&self, other: &JsValue) -> bool {
        match (self, other) {
            (JsValue::Null, JsValue::Undefined) | (JsValue::Undefined, JsValue::Null) => true,
            (JsValue::Undefined, JsValue::Undefined) | (JsValue::Null, JsValue::Null) => true,
            (JsValue::Bool(a), JsValue::Bool(b)) => a == b,
            (JsValue::Num(a), JsValue::Num(b)) => a == b,
            (JsValue::Str(a), JsValue::Str(b)) => a == b,
            _ => false,
        }
    }

    /// The strict equality the dialect's `===` applies: same kind,
    /// same value; `NaN !== NaN` holds; host objects are identity.
    pub fn strictly_eq(&self, other: &JsValue) -> bool {
        match (self, other) {
            (JsValue::Undefined, JsValue::Undefined) => true,
            (JsValue::Null, JsValue::Null) => true,
            (JsValue::Bool(a), JsValue::Bool(b)) => a == b,
            (JsValue::Num(a), JsValue::Num(b)) => a == b && !(a.is_nan() && b.is_nan()),
            (JsValue::Str(a), JsValue::Str(b)) => a == b,
            (JsValue::Arr(a), JsValue::Arr(b)) => std::ptr::eq(a, b),
            (JsValue::Obj(a), JsValue::Obj(b)) => std::ptr::eq(a, b),
            (a, b) if a.same_host(b) => true,
            _ => false,
        }
    }

    /// The relational compare the dialect's `<`/`<=`/`>`/`>=` apply:
    /// numbers numerically, strings lexically; `undefined` cannot
    /// order (the expression errors, as `undefined < 1` errors in
    /// JavaScript).
    pub fn compare(&self, other: &JsValue) -> Result<Ordering, String> {
        match (self, other) {
            (JsValue::Num(a), JsValue::Num(b)) => Ok(a.partial_cmp(b).unwrap_or(Ordering::Equal)),
            (JsValue::Str(a), JsValue::Str(b)) => Ok(a.cmp(b)),
            _ => Err(
                "a relational comparison needs two numbers or two strings; undefined and \
                 null cannot order"
                    .into(),
            ),
        }
    }

    /// Whether two values are the same host object (the strict
    /// equality's rule for non-data values: identical references).
    pub fn same_host(&self, other: &JsValue) -> bool {
        matches!(
            (self, other),
            (JsValue::Host(a), JsValue::Host(b)) if a == b
        )
    }

    /// The property read: `.length` on strings and arrays, or the
    /// object's key; `undefined` elsewhere.
    pub fn property(&self, name: &str) -> JsValue {
        match self {
            JsValue::Arr(v) => {
                if name == "length" {
                    JsValue::Num(v.len() as f64)
                } else {
                    JsValue::Undefined
                }
            }
            JsValue::Str(s) => {
                if name == "length" {
                    JsValue::Num(s.chars().count() as f64)
                } else {
                    JsValue::Undefined
                }
            }
            JsValue::Obj(pairs) => pairs
                .iter()
                .rev()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
                .unwrap_or(JsValue::Undefined),
            _ => JsValue::Undefined,
        }
    }

    /// The index read (strings, arrays and objects; anywhere else —
    /// and any read off the end — the dialect reads `undefined`, the
    /// way a JavaScript read surfaces nothing).
    pub fn index(&self, index: &JsValue) -> JsValue {
        match (self, index) {
            (JsValue::Arr(v), JsValue::Num(n)) => {
                let i = *n;
                if i < 0.0 || i != i.floor() {
                    return JsValue::Undefined;
                }
                v.get(i as usize).cloned().unwrap_or(JsValue::Undefined)
            }
            (JsValue::Str(s), JsValue::Num(n)) => {
                let i = *n;
                if i < 0.0 || i != i.floor() {
                    return JsValue::Undefined;
                }
                s.chars()
                    .nth(i as usize)
                    .map(|c| JsValue::Str(c.to_string()))
                    .unwrap_or(JsValue::Undefined)
            }
            (JsValue::Obj(pairs), JsValue::Str(key)) => pairs
                .iter()
                .rev()
                .find(|(k, _)| k == key)
                .map(|(_, value)| value.clone())
                .unwrap_or(JsValue::Undefined),
            _ => JsValue::Undefined,
        }
    }

    /// The `String(value)` coercion (the dialect's builtin): the
    /// spelling JavaScript prints, minus the exotic corners the
    /// dialect never produces (symbols, host objects).
    pub fn to_string_spelling(&self) -> String {
        match self {
            JsValue::Undefined => "undefined".into(),
            JsValue::Null => "null".into(),
            JsValue::Bool(b) => b.to_string(),
            JsValue::Num(n) => spelling(*n),
            JsValue::Str(s) => s.clone(),
            JsValue::Arr(v) => {
                let items: Vec<String> = v
                    .iter()
                    .map(|item| match item {
                        JsValue::Undefined | JsValue::Null => String::new(),
                        other => other.to_string_spelling(),
                    })
                    .collect();
                items.join(",")
            }
            JsValue::Obj(_) => "[object Object]".into(),
            // A host object stringify's the same (scripts should
            // never read one, and the spelling is only ever seen by
            // the operator's error messages).
            JsValue::Host(_) => "[object Object]".into(),
        }
    }

    /// The `to_number` coercion. Strings through the numeric
    /// spelling (empty → 0, whitespace-only → 0, junk → NaN, exactly
    /// like `Number("…")`); booleans to 1/0; null to 0; undefined to
    /// NaN.
    pub fn to_number(&self) -> f64 {
        match self {
            JsValue::Undefined => f64::NAN,
            JsValue::Null => 0.0,
            JsValue::Bool(b) => {
                if *b {
                    1.0
                } else {
                    0.0
                }
            }
            JsValue::Num(n) => *n,
            JsValue::Str(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return 0.0;
                }
                trimmed.parse::<f64>().unwrap_or(f64::NAN)
            }
            JsValue::Arr(v) => {
                if v.len() == 1 {
                    v[0].to_number()
                } else if v.is_empty() {
                    0.0
                } else {
                    f64::NAN
                }
            }
            JsValue::Obj(_) | JsValue::Host(_) => f64::NAN,
        }
    }

    /// The mutable slot one named property reads, without creating
    /// anything (objects only).
    pub fn property_slot(&mut self, name: &str) -> Option<&mut JsValue> {
        match self {
            JsValue::Obj(pairs) => pairs
                .iter_mut()
                .rev()
                .find(|(key, _)| key == name)
                .map(|(_, slot)| slot),
            _ => None,
        }
    }

    /// Write a property in place: objects only (arrays, strings,
    /// numbers, booleans and host objects are not writable through
    /// named properties — the dialect's error says so).
    pub fn write_property(&mut self, name: &str, value: JsValue) -> Result<(), String> {
        match self {
            JsValue::Obj(pairs) => {
                if let Some(slot) = pairs.iter_mut().rev().find(|(key, _)| key == name) {
                    slot.1 = value;
                } else {
                    pairs.push((name.to_string(), value));
                }
                Ok(())
            }
            other => Err(format!(
                "a property write needs an object, found the value {:?}",
                other.to_string_spelling()
            )),
        }
    }

    /// Write an index in place: arrays by numeric index (past the
    /// end grows them, JavaScript's rule), objects by string key.
    pub fn write_index(&mut self, index: &JsValue, value: JsValue) -> Result<(), String> {
        match self {
            JsValue::Arr(items) => {
                let JsValue::Num(n) = index else {
                    return Err(format!(
                        "an array write needs a numeric index, found {:?}",
                        index.to_string_spelling()
                    ));
                };
                if *n < 0.0 || n.is_nan() {
                    return Err(format!(
                        "the array index {:?} is negative or not a number",
                        index.to_string_spelling()
                    ));
                }
                let at = n.trunc() as usize;
                while items.len() <= at {
                    items.push(JsValue::Undefined);
                }
                items[at] = value;
                Ok(())
            }
            JsValue::Obj(_) => {
                let JsValue::Str(key) = index else {
                    return Err(format!(
                        "an object write needs a string key, found {:?}",
                        index.to_string_spelling()
                    ));
                };
                self.write_property(key, value)
            }
            other => Err(format!(
                "an index write needs an array or an object, found the value {:?}",
                other.to_string_spelling()
            )),
        }
    }
}

/// A number's JavaScript spelling: integral doubles without a `.0`,
/// non-finite as `Infinity`/`NaN`.
fn spelling(n: f64) -> String {
    if n.is_nan() {
        "NaN".into()
    } else if n.is_infinite() {
        if n > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        }
    } else if n == n.trunc() && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// Convert one JSON value into a JavaScript value (the inputs the
/// driver seeds and the SDK operations' answers).
pub fn from_json(value: &Json) -> JsValue {
    match value {
        Json::Null => JsValue::Null,
        Json::Bool(b) => JsValue::Bool(*b),
        Json::Number(n) => JsValue::Num(n.as_f64().unwrap_or(f64::NAN)),
        Json::String(s) => JsValue::Str(s.clone()),
        Json::Array(items) => JsValue::Arr(items.iter().map(from_json).collect()),
        Json::Object(map) => JsValue::Obj(
            map.iter()
                .map(|(key, value)| (key.clone(), from_json(value)))
                .collect(),
        ),
    }
}

/// Convert one JavaScript value into JSON (the span attrs the fold
/// reads; `undefined`, `NaN`/`Infinity`, and host objects have no
/// JSON spelling and move through as `null`).
pub fn to_json(value: &JsValue) -> Json {
    match value {
        JsValue::Undefined | JsValue::Null | JsValue::Host(_) => Json::Null,
        JsValue::Bool(b) => Json::Bool(*b),
        JsValue::Num(n) => {
            // Integral doubles carry their integer spelling across
            // (the fold and the traces read them as counts); the
            // non-finite have no JSON spelling and move through as
            // null.
            if !n.is_finite() {
                Json::Null
            } else if n.fract() == 0.0 && n.abs() <= i64::MAX as f64 {
                if *n >= 0.0 {
                    Json::Number(JsonNumber::from(*n as u64))
                } else {
                    Json::Number(JsonNumber::from(*n as i64))
                }
            } else {
                Json::Number(JsonNumber::from_f64(*n).unwrap_or(JsonNumber::from(0)))
            }
        }
        JsValue::Str(s) => Json::String(s.clone()),
        JsValue::Arr(items) => Json::Array(items.iter().map(to_json).collect()),
        JsValue::Obj(pairs) => {
            let mut map = Map::new();
            for (key, value) in pairs {
                map.insert(key.clone(), to_json(value));
            }
            Json::Object(map)
        }
    }
}

#[cfg(test)]
mod tests;
