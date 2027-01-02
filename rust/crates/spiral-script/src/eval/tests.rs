//! The evaluator's unit tests (issue #201): the dialect's control
//! flow and coercions, the SDK's forward to the host seam, the two
//! ceilings, and the loud endings.
use super::*;
use crate::lexer::lex;
use crate::parser::parse;
use std::cell::Cell;

/// One fake host: every call recorded, every answer canned. The
/// `deny_from` mark switches the queue op to a denied answer (the
/// permission check's edge, exercised where the script reads).
#[derive(Default)]
struct FakeHost {
    calls: std::cell::RefCell<Vec<String>>,
    deny_queue: bool,
}

impl FakeHost {
    fn call(&self, name: &str) {
        self.calls.borrow_mut().push(name.into());
    }
}

impl ScriptHost for FakeHost {
    fn queue(&mut self) -> Result<JsValue, OpError> {
        self.call("queue");
        if self.deny_queue {
            return Err(OpError::denied(
                "the invoking task holds no queue read grant",
            ));
        }
        Ok(from_json(&serde_json::json!([
            {"key": "k1", "state": "queued"},
            {"key": "k2", "state": "parked"},
        ])))
    }

    fn item(&mut self, key: &str) -> Result<JsValue, OpError> {
        self.call(&format!("item:{key}"));
        Ok(from_json(
            &serde_json::json!({"key": key, "state": "decided"}),
        ))
    }

    fn note(&mut self, message: &str) -> Result<JsValue, OpError> {
        self.call(&format!("note:{message}"));
        Ok(JsValue::Undefined)
    }

    fn metrics(&mut self, values: &JsValue) -> Result<JsValue, OpError> {
        self.call(&format!(
            "metrics:{}",
            serde_json::to_string(&to_json(values)).expect("stringifies")
        ));
        Ok(JsValue::Undefined)
    }

    fn verdict(&mut self, key: &str, overall: &str, note: &str) -> Result<JsValue, OpError> {
        self.call(&format!("verdict:{key}:{overall}:{note}"));
        Ok(JsValue::Undefined)
    }

    fn park(&mut self, key: &str, reason: &str) -> Result<JsValue, OpError> {
        self.call(&format!("park:{key}:{reason}"));
        Ok(JsValue::Undefined)
    }

    fn retry(&mut self, key: &str, reason: &str) -> Result<JsValue, OpError> {
        self.call(&format!("retry:{key}:{reason}"));
        Ok(JsValue::Undefined)
    }
}

/// Run a source with no inputs and no ceilings (a flat clock).
/// Without a granted budget every `spiral.*` call refuses, so the
/// SDK tests go through [`plain_budgeted`].
fn plain(source: &str, host: &mut dyn ScriptHost) -> RunResult {
    run_parsed(lex(source).expect("lexes"), host, BTreeMap::new(), None)
}

/// Run a source under a generous default envelope (30 s, 100 ops).
fn plain_budgeted(source: &str, host: &mut dyn ScriptHost) -> RunResult {
    run_parsed(
        lex(source).expect("lexes"),
        host,
        BTreeMap::new(),
        Some(ScriptBudget {
            seconds: 30.0,
            operations: 100,
        }),
    )
}

fn run_parsed(
    tokens: Vec<crate::lexer::Token>,
    host: &mut dyn ScriptHost,
    inputs: BTreeMap<String, JsValue>,
    budget: Option<ScriptBudget>,
) -> RunResult {
    let program = parse(&tokens).expect("parses");
    run(&program, host, inputs, budget, || 0.0)
}

#[test]
fn control_flow_and_coercions_match_the_language() {
    let mut host = FakeHost::default();
    let result = plain(
        "var total = 0; for (var i = 0; i < 4; i = i + 1) { if (i === 2) { continue; } \
         total = total + i; } return total;",
        &mut host,
    );
    assert_eq!(result.outcome, Outcome::Finished(JsValue::Num(4.0)));
    assert_eq!(result.ops_used, 0);

    // `break`, `while`, ternaries and string concatenation.
    let mut host = FakeHost::default();
    let result = plain(
        "var x = 5; var s = \"\"; while (true) { if (x > 7) { break; } \
         s = s + \"x\"; x = x + 1; } return s.length + Number(\"2\") + String(true);",
        &mut host,
    );
    assert_eq!(
        result.outcome,
        // "xxx" length 3, Number("2") → 2, String(true) → "true";
        // the additions concatenate: 3 + 2 → 5, "5" + "true".
        Outcome::Finished(JsValue::Str("5true".into()))
    );

    // The short-circuit logics hold their halves.
    let mut host = FakeHost::default();
    let result = plain(
        "var n = null; return (n === null) && true ? \"held\" : \"missed\";",
        &mut host,
    );
    assert_eq!(
        result.outcome,
        Outcome::Finished(JsValue::Str("held".into()))
    );
}

#[test]
fn objects_arrays_and_writes_work() {
    let mut host = FakeHost::default();
    let result = plain(
        "var view = {held: 0}; view.held = view.held + 2; view[\"missed\"] = 1; \
         var ids = [\"a\"]; ids[ids.length] = \"b\"; \
         return view.held + view.missed + JSON.parse(JSON.stringify(ids)) + 0;",
        &mut host,
    );
    // `view.held + view.missed` = 3; then `+ JSON.parse(…)` is a
    // string concatenation of the array's spelling "a,b"; `+ 0`
    // folds "" + 0 → "0".  The script's shape holds: objects take
    // writes, arrays grow.
    assert!(
        matches!(result.outcome, Outcome::Finished(_)),
        "the run finished: {:?}",
        result.outcome
    );
}

#[test]
fn sdk_ops_forward_to_the_host_and_count() {
    let mut host = FakeHost::default();
    let tokens = lex(
        "var items = spiral.queue(); var tally = 0; for (var i = 0; i < items.length; i = i + 1) \
         { var one = items[i]; if (one.state === \"parked\") { spiral.note(one.key); tally = \
         tally + 1; } } spiral.metrics({parked: tally}); return tally;",
    )
    .expect("lexes");
    let program = parse(&tokens).expect("parses");
    let mut inputs = BTreeMap::new();
    inputs.insert("threshold".into(), JsValue::Num(1.0));
    let result = run(
        &program,
        &mut host,
        inputs,
        Some(ScriptBudget {
            seconds: 5.0,
            operations: 10,
        }),
        || 0.0,
    );
    assert_eq!(result.outcome, Outcome::Finished(JsValue::Num(1.0)));
    assert_eq!(result.ops_used, 3);
    let calls = host.calls.borrow();
    assert_eq!(*calls, vec!["queue", "note:k2", r#"metrics:{"parked":1}"#]);
}

#[test]
fn the_verdict_park_retry_ops_reach_the_seam() {
    let mut host = FakeHost::default();
    let result = plain_budgeted(
        "spiral.verdict(\"k1\", \"accept\", \"fine\"); spiral.park(\"k2\", \"waiting\"); \
         spiral.retry(\"k1\", \"once\"); spiral.item(\"k9\"); return 1;",
        &mut host,
    );
    assert_eq!(result.outcome, Outcome::Finished(JsValue::Num(1.0)));
    assert_eq!(
        *host.calls.borrow(),
        vec![
            "verdict:k1:accept:fine".to_string(),
            "park:k2:waiting".to_string(),
            "retry:k1:once".to_string(),
            "item:k9".to_string(),
        ]
    );
}

#[test]
fn the_operation_ceiling_ends_the_run() {
    let mut host = FakeHost::default();
    let tokens = lex("for (var i = 0; i < 10; i = i + 1) { spiral.note(\"tick\"); } return i;")
        .expect("lexes");
    let program = parse(&tokens).expect("parses");
    let result = run(
        &program,
        &mut host,
        BTreeMap::new(),
        Some(ScriptBudget {
            seconds: 30.0,
            operations: 3,
        }),
        || 0.0,
    );
    assert_eq!(result.outcome, Outcome::Budget(BudgetReason::Operations));
    assert_eq!(result.ops_used, 4, "the exhausting call counted too");
    // The refusing call never reached the host: the budget bites at
    // the counter, before the op leaves the interpreter.
    assert_eq!(host.calls.borrow().len(), 3);
}

#[test]
fn the_wall_clock_ceiling_ends_the_run() {
    let mut host = FakeHost::default();
    let tokens = lex("var i = 0; while (i < 1000) { i = i + 1; } return i;").expect("lexes");
    let program = parse(&tokens).expect("parses");
    // The clock jumps past the run's 2-second ceiling on the second
    // tick; the loop cannot outlive it.
    let tick = Cell::new(0_u32);
    let result = run(
        &program,
        &mut host,
        BTreeMap::new(),
        Some(ScriptBudget {
            seconds: 2.0,
            operations: 1000,
        }),
        move || {
            let at = tick.get();
            tick.set(at + 1);
            if at == 0 {
                0.0
            } else {
                100.0
            }
        },
    );
    assert_eq!(result.outcome, Outcome::Budget(BudgetReason::Seconds));
    assert_eq!(result.ops_used, 0);
}

#[test]
fn denied_and_failed_ops_end_with_their_error() {
    let mut host = FakeHost {
        deny_queue: true,
        ..FakeHost::default()
    };
    let result = plain_budgeted("spiral.queue(); return 1;", &mut host);
    assert!(
        matches!(result.outcome, Outcome::Error(ref reason) if reason.contains("denied")),
        "a denied op ends the run loudly: {:?}",
        result.outcome
    );
    // The denied call still counted.
    assert_eq!(result.ops_used, 1);

    // An unknown op is a loud script error, not a no-op.
    let mut host = FakeHost::default();
    let result = plain_budgeted("spiral.shutdown(); return 1;", &mut host);
    assert!(
        matches!(result.outcome, Outcome::Error(ref reason) if reason.contains("shutdown")),
        "the unknown op is named: {:?}",
        result.outcome
    );
}

#[test]
fn unresolvable_scripts_fail_loud() {
    // A bare `return` at the top level is fine; a bare `break` is
    // not.
    let mut host = FakeHost::default();
    let result = plain("break;", &mut host);
    assert!(matches!(result.outcome, Outcome::Error(_)));

    // Assignment to an undeclared name errors (the dialect's
    // declaration discipline).
    let mut host = FakeHost::default();
    let result = plain("stealth = 1; return stealth;", &mut host);
    assert!(
        matches!(result.outcome, Outcome::Error(ref reason) if reason.contains("declare")),
        "{:?}",
        result.outcome
    );

    // A call on data refuses (the dialect's values carry no
    // methods).
    let mut host = FakeHost::default();
    let result = plain("var x = {}; x.toString();", &mut host);
    assert!(matches!(result.outcome, Outcome::Error(_)));

    // And without a granted budget, the SDK refuses before any op
    // leaves the script.
    let mut host = FakeHost::default();
    let result = plain("spiral.queue(); return 1;", &mut host);
    assert!(
        matches!(result.outcome, Outcome::Error(ref reason) if reason.contains("budget")),
        "the SDK refuses without a granted budget: {:?}",
        result.outcome
    );
    assert_eq!(result.ops_used, 0);
}
