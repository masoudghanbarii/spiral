//! The value module's unit tests (issue #201).
use super::*;

#[test]
fn truthiness_matches_the_language() {
    for (value, expected) in [
        (JsValue::Undefined, false),
        (JsValue::Null, false),
        (JsValue::Bool(false), false),
        (JsValue::Bool(true), true),
        (JsValue::Num(0.0), false),
        (JsValue::Num(-0.0), false),
        (JsValue::Num(f64::NAN), false),
        (JsValue::Num(1.0), true),
        (JsValue::Str(String::new()), false),
        (JsValue::Str("x".into()), true),
        (JsValue::Arr(vec![]), false),
        (JsValue::Arr(vec![JsValue::Null]), true),
        (JsValue::Obj(vec![]), true),
    ] {
        assert_eq!(value.truthy(), expected, "truthiness of {value:?}");
    }
}

#[test]
fn equality_distinguishes_strict_from_loose() {
    assert!(JsValue::Null.loosely_eq(&JsValue::Undefined));
    assert!(JsValue::Undefined.loosely_eq(&JsValue::Null));
    assert!(!JsValue::Null.strictly_eq(&JsValue::Undefined));
    assert!(JsValue::Num(3.0).strictly_eq(&JsValue::Num(3.0)));
    assert!(JsValue::Str("3".into()).loosely_eq(&JsValue::Str("3".into())));
    assert!(!JsValue::Str("3".into()).loosely_eq(&JsValue::Num(3.0)));
    assert!(!JsValue::Num(f64::NAN).strictly_eq(&JsValue::Num(f64::NAN)));
}

#[test]
fn properties_index_into_the_shapes() {
    assert_eq!(
        JsValue::Str("héllo".into()).property("length"),
        JsValue::Num(5.0)
    );
    assert_eq!(
        JsValue::Arr(vec![JsValue::Num(2.0), JsValue::Num(3.0)]).property("length"),
        JsValue::Num(2.0)
    );
    let object = JsValue::Obj(vec![
        ("release".into(), JsValue::Str("on".into())),
        ("count".into(), JsValue::Num(4.0)),
    ]);
    assert_eq!(
        object.property("release"),
        JsValue::Str("on".into()),
        "a whole word property"
    );
    assert_eq!(object.property("missing"), JsValue::Undefined);
    assert_eq!(
        object.index(&JsValue::Str("count".into())),
        JsValue::Num(4.0)
    );
    assert_eq!(
        JsValue::Arr(vec![JsValue::Str("a".into())]).index(&JsValue::Num(0.0)),
        JsValue::Str("a".into())
    );
    assert_eq!(
        JsValue::Arr(vec![JsValue::Str("a".into())]).index(&JsValue::Num(5.0)),
        JsValue::Undefined
    );
}

#[test]
fn spellings_round_trip_json() {
    let json = serde_json::json!({"mode": "on", "count": 3, "items": [true, null, "x"]});
    let value = from_json(&json);
    assert_eq!(to_json(&value), json);
    assert_eq!(
        to_json(&JsValue::Num(f64::NAN)),
        serde_json::Value::Null,
        "NaN has no JSON spelling and moves through as null"
    );
    assert_eq!(
        to_json(&JsValue::Undefined),
        serde_json::Value::Null,
        "undefined has no JSON spelling and moves through as null"
    );
}

#[test]
fn spellings_match_javascript() {
    assert_eq!(JsValue::Num(3.0).to_string_spelling(), "3");
    assert_eq!(JsValue::Num(2.5).to_string_spelling(), "2.5");
    assert_eq!(JsValue::Num(-7.0).to_string_spelling(), "-7");
    assert_eq!(JsValue::Num(f64::INFINITY).to_string_spelling(), "Infinity");
    assert_eq!(JsValue::Undefined.to_string_spelling(), "undefined");
    assert_eq!(JsValue::Bool(false).to_string_spelling(), "false");
    assert_eq!(
        JsValue::Arr(vec![JsValue::Num(1.0), JsValue::Null]).to_string_spelling(),
        "1,",
        "the array spelling holds null as an empty slot"
    );
    assert_eq!(JsValue::Obj(vec![]).to_string_spelling(), "[object Object]");
}

#[test]
fn number_coercions_match_javascript() {
    assert_eq!(JsValue::Str("3.5".into()).to_number(), 3.5);
    assert_eq!(JsValue::Str("  12  ".into()).to_number(), 12.0);
    assert_eq!(JsValue::Str(String::new()).to_number(), 0.0);
    assert!(JsValue::Str("junk".into()).to_number().is_nan());
    assert!(JsValue::Undefined.to_number().is_nan());
    assert_eq!(JsValue::Null.to_number(), 0.0);
    assert_eq!(JsValue::Bool(true).to_number(), 1.0);
}
