//! Acceptance tests for the span schema (issue #12, ADR-0001 F2): the
//! FNV-1a id, the line round-trip, `ItemRef::parse` rejections, lowercase
//! stage serialisation, and typed parse failures.

use serde_json::json;
use spiral_core::span::*;

fn span(item: Option<&str>) -> Span {
    Span::new(
        span_id("daemon", "raw record"),
        "2026-12-10T21:07:06Z".into(),
        item.map(|i| i.parse().unwrap()),
        Some(11),
        Stage::Build,
        "run_started",
        "daemon",
        "3fa9c1e2b7d0",
        serde_json::Map::new(),
    )
}

fn sample_attrs() -> serde_json::Map<String, serde_json::Value> {
    // Nested by design: the round-trip must survive nesting unchanged.
    let attrs = json!({
        "delivery": "1b2c3d",
        "nested": { "models": ["ollama-cloud/glm-5.3-flash:cloud"], "retry": { "count": 1 } }
    });
    attrs.as_object().unwrap().clone()
}

// ------------------------------------------------------------ span_id

/// `span_id("", "")` is the FNV-1a 64-bit offset basis.
#[test]
fn span_id_of_empty_inputs_is_the_offset_basis() {
    assert_eq!(span_id("", ""), "cbf29ce484222325");
}

#[test]
fn span_id_is_deterministic_and_change_sensitive() {
    let base = span_id("daemon", "raw");
    assert_eq!(base, span_id("daemon", "raw")); // deterministic
    assert_eq!(base.len(), 16);
    assert!(
        base.bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase()),
        "lowercase hex"
    );

    // Changing the source changes the id...
    assert_ne!(base, span_id("github", "raw"));
    // ...changing the raw record changes the id...
    assert_ne!(base, span_id("daemon", "other"));
    // ...and the 0x00 separator keeps ("a","bc") apart from ("ab","c").
    assert_ne!(span_id("a", "bc"), span_id("ab", "c"));
}

#[test]
fn span_id_matches_an_independent_fnv1a_reference() {
    // The same FNV-1a 64 stream, computed inline by fold (wrapping, as the
    // 64-bit definition does): the hash of the concatenation "a\x00b" must
    // equal span_id("a", "b").
    let fold = |bytes: &[u8]| {
        bytes.iter().fold(0xcbf29ce484222325u64, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        })
    };
    let expected = format!("{:016x}", fold(b"a\x00b"));
    assert_eq!(span_id("a", "b"), expected);
}

// ------------------------------------------------------------ ItemRef

#[test]
fn item_ref_parse_accepts_the_canonical_form() {
    let item = ItemRef::parse("a/b#1").unwrap();
    assert_eq!(
        item,
        ItemRef {
            owner: "a".into(),
            repo: "b".into(),
            issue: 1
        }
    );
    assert_eq!(item.to_string(), "a/b#1"); // Display round-trips the form
}

#[test]
fn item_ref_real_issue_shape() {
    let item = ItemRef::parse("masoudghanbarii/spiral#12").unwrap();
    assert_eq!(item.to_string(), "masoudghanbarii/spiral#12");
}

#[test]
fn item_ref_parse_rejects_the_documented_bad_shapes() {
    for bad in [
        "a#1", "a/b", "a/b#x", "a/b/c#1", "", "a/b#", "/b#1", "a/#1", "a/b#-1", "a/b#1x",
    ] {
        assert!(
            ItemRef::parse(bad).is_err(),
            "{bad:?} must be rejected (parse must require exactly one '/' and one '#', \
             a numeric issue, and non-empty owner and repo)"
        );
    }
}

// ------------------------------------------------------------ round-trip

#[test]
fn span_round_trips_through_a_line() {
    // Full shape from ADR-0001 D4.
    let original = span(Some("masoudghanbarii/spiral#7"));
    let line = to_line(&original);
    assert!(!line.contains('\n'), "one line, no trailing newline");
    let parsed = parse_line(&line).unwrap();
    assert_eq!(parsed, original); // value unchanged…
    assert_eq!(to_line(&parsed), line); // …and the line byte-identical
}

#[test]
fn span_with_null_item_survives_the_round_trip() {
    let mut without_item = span(None);
    without_item.run = None;
    let attrs = sample_attrs();
    without_item.attrs = attrs.clone();
    let line = to_line(&without_item);
    assert!(
        line.contains("\"item\":null"),
        "item serialises as null: {line}"
    );
    assert!(
        line.contains("\"run\":null"),
        "run serialises as null: {line}"
    );
    let parsed = parse_line(&line).unwrap();
    assert_eq!(parsed.item, None);
    assert_eq!(parsed.run, None);
    assert_eq!(parsed.attrs, attrs); // nested attrs unchanged
    assert_eq!(to_line(&parsed), line);
}

#[test]
fn line_field_order_and_stage_are_ahead_of_d4() {
    let line = to_line(&span(Some("o/r#5")));
    // D4 order: v, id, ts, item, run, stage, kind, source, factory, attrs.
    for (a, b) in [
        ("\"v\":1", "\"id\""),
        ("\"ts\"", "\"item\""),
        ("\"run\"", "\"stage\""),
        ("\"stage\":", "\"kind\""),
        ("\"source\"", "\"factory\""),
    ] {
        let (pos_a, pos_b) = (line.find(a).unwrap(), line.find(b).unwrap());
        assert!(pos_a < pos_b, "{a} must precede {b}: {line}");
    }
    assert!(
        line.contains("\"stage\":\"build\""),
        "stage serialises lowercase: {line}"
    );
}

#[test]
fn stages_serialise_in_lowercase() {
    let pairs = [
        (Stage::Intake, "intake"),
        (Stage::Plan, "plan"),
        (Stage::Build, "build"),
        (Stage::Verify, "verify"),
        (Stage::Merge, "merge"),
        (Stage::Release, "release"),
        (Stage::Deploy, "deploy"),
        (Stage::Run, "run"),
        (Stage::Improve, "improve"),
    ];
    for (stage, lowercase) in pairs {
        let mut s = span(None);
        s.stage = stage;
        let line = to_line(&s);
        assert!(
            line.contains(&format!("\"stage\":\"{lowercase}\"")),
            "{line}"
        );
        let parsed = parse_line(&line).unwrap();
        assert_eq!(parsed.stage, stage);
    }
}

// ------------------------------------------------------------ parse_line

#[test]
fn parse_line_rejects_malformed_lines_with_typed_errors() {
    let mut good = span(Some("o/r#5"));
    good.id = "0000000000000abc".into();
    let line = to_line(&good);

    // Not JSON / not an object.
    assert!(matches!(parse_line(""), Err(SpanError::Line(_))));
    assert!(matches!(parse_line("not json"), Err(SpanError::Line(_))));
    assert!(matches!(parse_line("[1,2,3]"), Err(SpanError::Line(_))));

    // A required field missing (splice the field out of the line). `v`,
    // `id`, `ts`, `stage`, `kind`, `source`, `factory` and `attrs` are
    // required; only the two optional fields may be absent.
    let without_field = |field: &str| {
        let mut fields = serde_json::from_str::<serde_json::Value>(&line)
            .unwrap()
            .as_object()
            .unwrap()
            .clone();
        fields.remove(field);
        serde_json::Value::Object(fields).to_string()
    };
    for field in [
        "v", "id", "ts", "stage", "kind", "source", "factory", "attrs",
    ] {
        let bad_line = without_field(field);
        assert!(
            parse_line(&bad_line).is_err(),
            "missing {field} must be rejected"
        );
    }

    // The optional two read as null when absent (absent ≡ null).
    assert_eq!(parse_line(&without_field("item")).unwrap().item, None);
    assert_eq!(parse_line(&without_field("run")).unwrap().run, None);

    // A wrong-shape field.
    assert!(parse_line(&line.replace("\"stage\":\"build\"", "\"stage\":\"Build\"")).is_err());
    assert!(parse_line(&line.replace("\"stage\":\"build\"", "\"stage\":\"nope\"")).is_err());
    assert!(parse_line(&line.replace("\"item\":\"o/r#5\"", "\"item\":\"o r#5\"")).is_err());
    assert!(parse_line(&line.replace('"', "'")).is_err());
}

#[test]
fn parse_line_rejects_future_schema_versions() {
    let mut future = span(None);
    future.v = 2;
    let line = to_line(&future);
    assert_eq!(parse_line(&line).unwrap_err(), SpanError::UnknownVersion(2));
}

#[test]
fn parse_line_rejects_bad_ids_and_bad_timestamps() {
    let mut bad_id = span(None);
    bad_id.id = "CBF29CE484222325".into(); // uppercase — not 16 lowercase hex
    assert!(matches!(
        parse_line(&to_line(&bad_id)),
        Err(SpanError::BadId { .. })
    ));

    for ts in [
        "",
        "yesterday",
        "2026-12-10T21:07:06",
        "2026/12/10T21:07:06Z",
        "2026-12-10 21:07:06Z",
        "2026-13-10T21:07:06Z",
        "2026-12-10T25:07:06Z",
        "2026-12-10T21:07:06+02:00",
    ] {
        let mut bad_ts = span(None);
        bad_ts.ts = ts.into();
        assert!(
            matches!(parse_line(&to_line(&bad_ts)), Err(SpanError::BadTs { .. })),
            "ts {ts:?} must be rejected"
        );
    }

    // The accepted UTC spellings.
    for ts in [
        "2026-12-10T21:07:06Z",
        "2026-12-10T21:07:06.5Z",
        "2026-12-10T21:07:06.123456789Z",
        "2026-02-28T00:00:00Z",
        "2026-12-10T21:07:06+00:00",
        "2026-12-10T21:07:06.25-00:00",
    ] {
        let mut good_ts = span(None);
        good_ts.ts = ts.into();
        let line = to_line(&good_ts);
        assert_eq!(parse_line(&line).unwrap().ts, ts, "{ts:?} passes");
    }
}

// ------------------------------------------------- issue #106 fields

/// A pre-#106 line (no attribution, no `cost_scope`) still parses: the
/// five new fields read as `None`, the line round-trips byte-identical,
/// and no query the store runs fails on it (issue #106's graceful
/// legacy-spans requirement).
#[test]
fn pre_106_line_round_trips_without_the_new_fields() {
    let line = r#"{"v":1,"id":"0e01c3a9078e0d6f","ts":"2026-12-10T21:07:06Z","item":null,"run":11,"stage":"build","kind":"run_started","source":"daemon","factory":"3fa9c1e2b7d0","attrs":{}}"#;
    let parsed = parse_line(line).expect("pre-#106 line parses");
    assert!(parsed.source_identity.is_none());
    assert!(parsed.source_label.is_none());
    assert!(parsed.creator_identity.is_none());
    assert!(parsed.origin_ticket.is_none());
    assert!(parsed.cost_scope.is_none());
    assert_eq!(to_line(&parsed), line, "byte-identical round trip");
}

/// A span carrying the #106 fields round-trips them through a line:
/// every field survives parse → serialise unchanged.
#[test]
fn attribution_fields_round_trip_through_a_line() {
    let mut attributed = span(Some("masoudghanbarii/spiral#106"));
    attributed.source_identity = Some("github-bot-42".into());
    attributed.source_label = Some("ci-bot".into());
    attributed.creator_identity = Some("automation-bot".into());
    attributed.origin_ticket = Some("masoudghanbarii/spiral#42".into());
    attributed.cost_scope = Some("workspace".into());
    let line = to_line(&attributed);
    for key in [
        "\"source_identity\":\"github-bot-42\"",
        "\"source_label\":\"ci-bot\"",
        "\"creator_identity\":\"automation-bot\"",
        "\"origin_ticket\":\"masoudghanbarii/spiral#42\"",
        "\"cost_scope\":\"workspace\"",
    ] {
        assert!(line.contains(key), "line carries {key}: {line}");
    }
    let parsed = parse_line(&line).unwrap();
    assert_eq!(parsed, attributed, "every field survives the round trip");
    assert_eq!(to_line(&parsed), line);
}

/// A span without attribution serialises *without* the new keys — a
/// pre-#106 reader reading a post-#106 span with no attribution sees
/// exactly the old shape (nothing nullable to trip on).
#[test]
fn unattributed_span_omits_the_new_keys_entirely() {
    let line = to_line(&span(None));
    for key in [
        "source_identity",
        "source_label",
        "creator_identity",
        "origin_ticket",
        "cost_scope",
    ] {
        assert!(!line.contains(key), "{key} must be omitted: {line}");
    }
}

// ------------------------------------------------- issue #113 fields

/// A pre-#113 line (no provenance) still parses: the two new fields
/// read as `None`, the line round-trips byte-identical, and a legacy
/// reader sees exactly the old shape — `SCHEMA_VERSION` unchanged
/// (issue #113).
#[test]
fn pre_113_line_round_trips_without_the_provenance_fields() {
    let line = r#"{"v":1,"id":"0e01c3a9078e0d6f","ts":"2026-12-10T21:07:06Z","item":null,"run":11,"stage":"build","kind":"run_started","source":"daemon","factory":"3fa9c1e2b7d0","attrs":{}}"#;
    let parsed = parse_line(line).expect("pre-#113 line parses");
    assert!(parsed.created_by_run.is_none());
    assert!(parsed.created_by_automation.is_none());
    assert_eq!(to_line(&parsed), line, "byte-identical round trip");
}

/// A stamped span carries the provenance through a line: both fields
/// survive parse → serialise unchanged, alongside the #106 fields.
#[test]
fn provenance_fields_round_trip_through_a_line() {
    let mut stamped = span(Some("masoudghanbarii/spiral#113"));
    stamped.source_identity = Some("github-bot-42".into());
    stamped.created_by_run = Some(452);
    stamped.created_by_automation = Some("issue-agent".into());
    let line = to_line(&stamped);
    for key in [
        "\"source_identity\":\"github-bot-42\"",
        "\"created_by_run\":452",
        "\"created_by_automation\":\"issue-agent\"",
    ] {
        assert!(line.contains(key), "line carries {key}: {line}");
    }
    let parsed = parse_line(&line).unwrap();
    assert_eq!(parsed, stamped, "every field survives the round trip");
    assert_eq!(to_line(&parsed), line);
}

/// A span without provenance serialises *without* the new keys — a
/// pre-#113 reader sees exactly the old shape (nothing nullable).
#[test]
fn unstamped_span_omits_the_provenance_keys_entirely() {
    let line = to_line(&span(None));
    for key in ["created_by_run", "created_by_automation"] {
        assert!(!line.contains(key), "{key} must be omitted: {line}");
    }
    // A half-stamped span (only the automation named) serialises only
    // what it carries — the fields ride the schema independently.
    let mut named = span(None);
    named.created_by_automation = Some("issue-agent".into());
    let line = to_line(&named);
    assert!(
        line.contains("\"created_by_automation\":\"issue-agent\""),
        "{line}"
    );
    assert!(!line.contains("created_by_run"), "{line}");
}

// ------------------------------------------------- the run context (#185)

/// A span without a run context serialises without the key — the
/// pre-#185 line shape is byte-identical — and reads back as `None`.
#[test]
fn a_span_without_a_run_context_round_trips_as_none() {
    let record = span(None);
    let line = to_line(&record);
    assert!(!line.contains("run_context"), "{line}");
    let Ok(parsed) = parse_line(&line) else {
        panic!("the line does not parse");
    };
    assert_eq!(parsed.run_context, None);
    assert_eq!(parsed, record);
}

/// The run context is a real field of the line: a stamped span
/// round-trips its context through `to_line`/`parse_line` (all three
/// spellings), and a pre-#185 line (carrying no `run_context`)
/// still parses — the default.
#[test]
fn a_stamped_span_round_trips_its_run_context() {
    for (name, context) in [
        ("worktree", spiral_core::factory::RunContext::Worktree),
        ("isolated", spiral_core::factory::RunContext::Isolated),
        ("shared", spiral_core::factory::RunContext::Shared),
    ] {
        let mut record = span(None);
        record.run_context = Some(context);
        let line = to_line(&record);
        assert!(
            line.contains(&format!("\"run_context\":\"{name}\"")),
            "{line}"
        );
        let Ok(parsed) = parse_line(&line) else {
            panic!("the line does not parse");
        };
        assert_eq!(parsed.run_context, Some(context));
    }
    // The legacy spelling: a line that predates the field parses to a
    // span whose context is `None`.
    let legacy = to_line(&span(None)).replace(
        "\"kind\":\"run_started\"",
        "\"kind\":\"run_started\",\"run_context\":null",
    );
    let Ok(parsed) = parse_line(&legacy) else {
        panic!("the legacy line does not parse");
    };
    assert_eq!(parsed.run_context, None);
}

/// A line that carries an unknown context word refuses to parse (the
/// vocabulary is closed — a typo can never pass as a context).
#[test]
fn an_unknown_run_context_word_is_a_parse_error() {
    let line = to_line(&span(None)).replace(
        "\"kind\":\"run_started\"",
        "\"kind\":\"run_started\",\"run_context\":\"offsite\"",
    );
    assert!(parse_line(&line).is_err(), "an off-vocabulary word refuses");
}
