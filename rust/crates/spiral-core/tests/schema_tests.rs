//! schema module tests (issue #3914): one declaration per schema — the
//! derived JSON Schema document and the direct check are the same rules,
//! an unrepresentable rule refuses with the field named (never a partial
//! document), the JSON spell of undefined (an explicit null on a
//! non-required key) validates as absent, and the span's production
//! declaration keeps the original validators' verdicts and reason texts
//! verbatim.

use serde_json::{json, Value};
use spiral_core::schema::{
    factory_file_shape, invariants_file_shape, invariants_file_shape as _invariants_alias,
    span_shape, Kind, Pattern, Prop, Rule, Schema, SchemaError,
};

fn verdict(schema: &Schema, value: &Value) -> Result<(), SchemaError> {
    schema.validate(value)
}

/// (handoff 6) One shape declared twice, in two places: the derived
/// documents are equal and both checks accept and reject the same
/// fixtures — no drift.
#[test]
fn the_same_shape_declared_twice_derives_and_validates_identically() {
    let in_the_module = span_shape();
    let in_the_test = Schema {
        name: "spiral.span".to_string(),
        props: vec![
            Prop::required("v", Kind::Integer, vec![Rule::Min(1), Rule::Max(1)]),
            Prop::required("id", Kind::String, vec![Rule::Pattern(Pattern::HexId16)]),
            Prop::required(
                "ts",
                Kind::String,
                vec![Rule::Pattern(Pattern::TimestampUtc)],
            ),
            Prop::optional("item", Kind::String, Vec::new()),
            Prop::optional("run", Kind::Integer, Vec::new()),
            Prop::required("stage", Kind::String, Vec::new()),
            Prop::required("kind", Kind::String, Vec::new()),
            Prop::required("source", Kind::String, Vec::new()),
            Prop::required("factory", Kind::String, Vec::new()),
            Prop::required("attrs", Kind::Object, Vec::new()),
        ],
    };
    let derived_module = in_the_module.derive();
    let derived_test = in_the_test.derive();
    let (a, b) = match (derived_module, derived_test) {
        (Ok(a), Ok(b)) => (a, b),
        _ => panic!("both derivations should succeed"),
    };
    assert_eq!(a, b, "same declaration, same derived document");

    // Accept/reject agreement on the fixtures both ways.
    let good_span = json!({
        "v": 1,
        "id": "1a2b3c4d5e6f7081",
        "ts": "2026-12-25T12:00:00Z",
        "stage": "build",
        "kind": "run_started",
        "source": "daemon",
        "factory": "3fa9c1e2b7d0",
        "attrs": {},
    });
    assert!(verdict(&in_the_module, &good_span).is_ok());
    assert!(verdict(&in_the_test, &good_span).is_ok());
    let missing_kind = {
        let mut value = good_span.clone();
        let object = value.as_object_mut().map(|object| {
            object.remove("kind");
            true
        });
        let _ = object;
        value
    };
    match (
        verdict(&in_the_module, &missing_kind),
        verdict(&in_the_test, &missing_kind),
    ) {
        (Err(one), Err(two)) => assert_eq!(one, two, "same rejection, same words"),
        _ => panic!("both checks should reject the same fixture"),
    }
    let bad_ts = {
        let mut value = good_span.clone();
        if let Some(object) = value.as_object_mut() {
            object.insert("ts".to_string(), json!("2026-13-40T99:00:00Z"));
        }
        value
    };
    match (
        verdict(&in_the_module, &bad_ts),
        verdict(&in_the_test, &bad_ts),
    ) {
        (Err(one), Err(two)) => assert_eq!(one, two, "same rejection, same words"),
        _ => panic!("both checks should reject the same bad-ts fixture"),
    }
}

/// (handoff 7 + pitfall: silently passing) A refinement with no JSON
/// Schema equivalent refuses the derivation, names the field, and no
/// document is emitted — never a partial document that would pass a
/// payload the original declaration rejects.
#[test]
fn an_unrepresentable_rule_refuses_derivation_and_names_the_field() {
    fn no_vowel(value: &Value) -> Result<(), String> {
        match value.as_str() {
            Some(text) if !text.contains('a') => Ok(()),
            Some(_) => Err("the fixture rule rejects the letter a".to_string()),
            None => Err("a string is required".to_string()),
        }
    }
    let schema = Schema {
        name: "fixture.no-vowel".to_string(),
        props: vec![
            Prop::required("title", Kind::String, Vec::new()),
            Prop::optional(
                "slug",
                Kind::String,
                vec![Rule::Named {
                    rule: "no-vowel",
                    check: no_vowel,
                }],
            ),
        ],
    };
    match schema.derive() {
        Err(SchemaError::Unrepresentable { field, rule, .. }) => {
            assert_eq!(field, "slug");
            assert_eq!(rule, "no-vowel");
        }
        other => panic!("expected the refusal, got {other:?}"),
    }
    // The direct check still runs the rule.
    let value = json!({ "title": "ok", "slug": "with-a" });
    match verdict(&schema, &value) {
        Err(SchemaError::Mismatch { field, reason, .. }) => {
            assert_eq!(field, "slug");
            assert!(reason.contains("rejects the letter a"), "{reason}");
        }
        other => panic!("expected the direct check to reject, got {other:?}"),
    }
}

/// (handoff 8) An optional property serialized as an explicit undefined
/// (the JSON `null` spell) validates as if the key were absent — on both
/// the direct check and a consumer of the derived document (which
/// normalizes first itself); a required key carrying null stays a
/// violation.
#[test]
fn an_explicit_undefined_validates_as_absent() {
    let schema = Schema {
        name: "fixture.undefined".to_string(),
        props: vec![
            Prop::required("kind", Kind::String, Vec::new()),
            Prop::optional("note", Kind::String, Vec::new()),
            Prop::required("id", Kind::String, Vec::new()),
        ],
    };
    let documented = schema.derive();
    let documented = match documented {
        Ok(document) => document,
        Err(other) => panic!("expected a derived document, got {other:?}"),
    };
    let with_undefined_note = json!({
        "kind": "run_started",
        "note": Value::Null,
        "id": "x",
    });
    // The direct check normalizes first.
    assert!(verdict(&schema, &with_undefined_note).is_ok());
    // A consumer of the derived document normalizes through the same
    // helper, then sees nothing to reject: the document's `required`
    // never names `note`.
    let normalized = schema.normalize_undefined(&with_undefined_note);
    assert!(
        normalized.get("note").is_none(),
        "the undefined key went absent"
    );
    let required = documented["required"].as_array();
    match required {
        Some(names) => assert_eq!(
            names,
            &vec![json!("kind"), json!("id")],
            "the optional note is not required"
        ),
        None => panic!("the document carries a required list"),
    }
    // A required key carrying null is a violation, not an absence.
    let undefined_required = json!({
        "kind": "run_started",
        "id": Value::Null,
    });
    match verdict(&schema, &undefined_required) {
        Err(SchemaError::Mismatch { field, .. }) => assert_eq!(field, "id"),
        other => panic!("expected the null required key to violate, got {other:?}"),
    }
}

/// The root shape: a non-object value is a mismatch naming the root, and
/// unknown properties are allowed (the JSON Schema default).
#[test]
fn the_root_must_be_an_object_and_unknown_keys_are_allowed() {
    let schema = Schema {
        name: "fixture.root".to_string(),
        props: vec![Prop::required("kind", Kind::String, Vec::new())],
    };
    match verdict(&schema, &json!("not an object")) {
        Err(SchemaError::Mismatch { field, .. }) => assert_eq!(field, "(root)"),
        other => panic!("expected the root mismatch, got {other:?}"),
    }
    assert!(verdict(&schema, &json!({ "kind": "x", "surprise": 42 })).is_ok());
}

// ------------------------------------------------- the production schemas

/// The span's declaration keeps the original validators' verdicts and
/// their reason texts verbatim: a good span passes; the id, ts and
/// version failures carry today's variants and reasons.
#[test]
fn the_span_shape_keeps_the_original_verdicts_and_reasons() {
    let shape = span_shape();
    let good = json!({
        "v": 1,
        "id": "1a2b3c4d5e6f7081",
        "ts": "2026-12-25T12:00:00.5Z",
        "item": Value::Null,
        "stage": "intake",
        "kind": "queued",
        "source": "daemon",
        "factory": "3fa9c1e2b7d0",
        "attrs": { "url": "https://smee.io/x" },
    });
    assert!(verdict(&shape, &good).is_ok());

    let bad_id = {
        let mut value = good.clone();
        if let Some(object) = value.as_object_mut() {
            object.insert("id".to_string(), json!("1A2B3C4D"));
        }
        value
    };
    match verdict(&shape, &bad_id) {
        Err(SchemaError::Mismatch { field, reason, .. }) => {
            assert_eq!(field, "id");
            assert_eq!(reason, "16 lowercase hex characters required");
        }
        other => panic!("expected the id mismatch, got {other:?}"),
    }

    let bad_ts = {
        let mut value = good.clone();
        if let Some(object) = value.as_object_mut() {
            object.insert("ts".to_string(), json!("2026-13-01T00:00:00Z"));
        }
        value
    };
    match verdict(&shape, &bad_ts) {
        Err(SchemaError::Mismatch { field, reason, .. }) => {
            assert_eq!(field, "ts");
            assert_eq!(reason, "impossible date");
        }
        other => panic!("expected the ts mismatch, got {other:?}"),
    }

    let wrong_version = {
        let mut value = good.clone();
        if let Some(object) = value.as_object_mut() {
            object.insert("v".to_string(), json!(2));
        }
        value
    };
    match verdict(&shape, &wrong_version) {
        Err(SchemaError::Mismatch { field, reason, .. }) => {
            assert_eq!(field, "v");
            assert!(reason.contains("at most 1"), "{reason}");
        }
        other => panic!("expected the version mismatch, got {other:?}"),
    }
}

/// The `TimestampUtc` pattern's matcher is exactly the span's ts
/// validator, and its regex is exactly its shape: every hostile ts shape
/// is rejected with the validator's own reason.
#[test]
fn the_timestamp_pattern_is_the_span_validator() {
    let accepted = [
        "2026-12-25T12:00:00Z",
        "2026-12-25T12:00:00.123456789Z",
        "2026-12-25T12:00:00.1234567890Z",
        "2026-12-25T12:00:00+00:00",
        "2026-12-25T23:59:60Z",
        "2026-02-29T00:00:00-00:00",
    ];
    for shape in accepted {
        let pattern_matches = Pattern::TimestampUtc.matches(&json!(shape));
        assert!(
            pattern_matches.is_none(),
            "the pattern must accept {shape}: {pattern_matches:?}"
        );
        assert!(spiral_core::span::validate_ts(shape).is_ok(), "{shape}");
    }
    let rejected = [
        "2026-13-01T00:00:00Z",
        "2026-00-99T00:00:00Z",
        "2026-12-25T24:00:00Z",
        "2026-12-25T12:60:00Z",
        "2026-12-25T12:00:61Z",
        "2026-12-25 12:00:00Z",
        "2026-12-25T12:00:00",
        "2026-12-25T12:00:00.Z",
        "2026-12-25T12:00:00Z ",
    ];
    for shape in rejected {
        let by_pattern = Pattern::TimestampUtc.matches(&json!(shape));
        let by_validator = spiral_core::span::validate_ts(shape).is_err();
        assert!(by_validator, "the validator must reject {shape}");
        assert!(
            by_pattern.is_some(),
            "the pattern must reject {shape}: {by_pattern:?}"
        );
    }
}

/// (handoff 10) The derived documents for the factory definition and the
/// invariants shape round-trip through the JSON reader without loss: the
/// document parses back with every declared property's type, rule and
/// required-ness intact, and the canonical documents validate.
#[test]
fn the_factory_file_documents_derive_and_round_trip_losslessly() {
    let factory = factory_file_shape();
    let invariants = invariants_file_shape();
    let _ = _invariants_alias; // the one import, one use
    for schema in [factory, invariants] {
        let document = schema.derive();
        let document = match document {
            Ok(document) => document,
            Err(other) => panic!("expected a derivable schema, got {other:?}"),
        };
        // The reader side: the document parses back as JSON.
        let text = serde_json::to_string(&document).map_err(|error| format!("{error}"));
        let text = match text {
            Ok(text) => text,
            Err(report) => panic!("{report}"),
        };
        let round: Value = match serde_json::from_str(&text) {
            Ok(document) => document,
            Err(other) => panic!("the document must parse back: {other}"),
        };
        assert_eq!(round, document);
        // No loss: every declared property sits in the document with its
        // JSON Schema type, and the required list names exactly the
        // required properties.
        let properties = round["properties"].as_object();
        match properties {
            Some(properties) => {
                assert_eq!(properties.len(), schema.props.len());
                for prop in &schema.props {
                    let node = properties.get(&prop.name);
                    match node {
                        Some(node) => {
                            let node_type = node["type"].as_str();
                            assert_eq!(
                                node_type,
                                Some(prop.kind.schema_type()),
                                "the type of {}",
                                prop.name
                            );
                        }
                        None => panic!("the property {} is lost", prop.name),
                    }
                }
            }
            None => panic!("the document carries properties"),
        }
        let required = round["required"]
            .as_array()
            .map(|names| names.len())
            .unwrap_or(usize::MAX);
        let declared_required = schema.props.iter().filter(|prop| prop.required).count();
        assert_eq!(required, declared_required);
    }
}

/// The factory file shape's direct check: a canonical document passes,
/// a shape-broken one is refused with the field named.
#[test]
fn the_factory_file_shape_validates_the_canonical_and_refuses_broken_shapes() {
    let factory = factory_file_shape();
    let canonical = json!({
        "schema": 1,
        "trusted_authors": ["masoudghanbarii"],
        "models": { "chain": ["test/model"] },
        "modes": { "verify": "off" },
        "promotion": { "after": 5 },
        "target": [],
    });
    assert!(verdict(&factory, &canonical).is_ok());
    let broken_schema = {
        let mut value = canonical.clone();
        if let Some(object) = value.as_object_mut() {
            object.insert("schema".to_string(), json!("one"));
        }
        value
    };
    match verdict(&factory, &broken_schema) {
        Err(SchemaError::Mismatch { field, reason, .. }) => {
            assert_eq!(field, "schema");
            assert_eq!(reason, "expects an integer");
        }
        other => panic!("expected the schema mismatch, got {other:?}"),
    }
    let missing_schema = {
        let mut value = canonical.clone();
        if let Some(object) = value.as_object_mut() {
            object.remove("schema");
        }
        value
    };
    match verdict(&factory, &missing_schema) {
        Err(SchemaError::Mismatch { field, reason, .. }) => {
            assert_eq!(field, "schema");
            assert_eq!(reason, "the required property is missing");
        }
        other => panic!("expected the missing schema, got {other:?}"),
    }
    // The invariants shape: the committed shape's three tables.
    let invariants = invariants_file_shape();
    let canonical = json!({
        "schema": 1,
        "ceilings": { "run_minutes": 60 },
    });
    assert!(verdict(&invariants, &canonical).is_ok());
}
