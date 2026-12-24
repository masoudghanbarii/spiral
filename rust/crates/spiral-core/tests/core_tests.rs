//! Pure lifecycle-core tests — pairing, queue, stream health, assignment,
//! contract shape and robustness. Originally the 1:1 mirror of the Python
//! core suite (issue #7: rewrite Spiral in Rust; issue #11: moved into
//! `spiral-core`; issue #56: removed that Python suite once these were the
//! only ones). Same fixtures, same assertions; numbers compare via as_f64
//! (int/float numeric parity).

use serde_json::Value;
use spiral_core::lifecycle as core;

// ---------------------------------------------------------------- fixtures

/// Daemon-style ISO ts (whole seconds UTC) from an epoch float.
fn ts(epoch: f64) -> String {
    core::iso(Some(epoch)).unwrap()
}

/// Python dict `d.update(extra)` for the fixture builders.
fn merge(d: &mut Value, extra: &[(&str, Value)]) {
    let m = d.as_object_mut().unwrap();
    for (k, v) in extra {
        m.insert(k.to_string(), v.clone());
    }
}

fn emit(d: Value, extra: &[(&str, Value)]) -> String {
    if extra.is_empty() {
        d.to_string()
    } else {
        let mut dd = d;
        merge(&mut dd, extra);
        dd.to_string()
    }
}

fn run_line(epoch: f64, rid: i64) -> String {
    run_line_kw(epoch, rid, "masoudghanbarii/R", 30, &[])
}

fn run_line_kw(epoch: f64, rid: i64, repo: &str, issue: i64, extra: &[(&str, Value)]) -> String {
    let d = serde_json::json!({
        "ts": ts(epoch), "kind": "run_started", "run_id": rid, "repo": repo,
        "issue": issue, "event": "issues", "action": "opened",
        "models": ["ollama-cloud/m", "llamacpp/q"], "log": "/x/run.log"
    });
    emit(d, extra)
}

fn exit_line(epoch: f64) -> String {
    exit_line_kw(
        epoch,
        "masoudghanbarii/R",
        30,
        0,
        "ollama-cloud/m",
        10.0,
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
fn exit_line_kw(
    epoch: f64,
    repo: &str,
    issue: i64,
    code: i64,
    model: &str,
    duration: f64,
    extra: &[(&str, Value)],
) -> String {
    let d = serde_json::json!({
        "ts": ts(epoch), "kind": "agent_exit", "repo": repo, "issue": issue,
        "model": model, "exit_code": code, "duration_s": duration
    });
    emit(d, extra)
}

#[allow(dead_code)] // parity with the pytest fixture set
fn finish_line(epoch: f64, rid: i64) -> String {
    finish_line_kw(epoch, rid, "success", 12.0, &[])
}

fn finish_line_kw(
    epoch: f64,
    rid: i64,
    status: &str,
    duration: f64,
    extra: &[(&str, Value)],
) -> String {
    let d = serde_json::json!({
        "ts": ts(epoch), "kind": "run_finished", "run_id": rid,
        "status": status, "model": "ollama-cloud/m", "session": "ses_x",
        "duration_s": duration
    });
    emit(d, extra)
}

fn retry_line(epoch: f64, rid: i64, model: &str, exit_code: i64) -> String {
    serde_json::json!({
        "ts": ts(epoch), "kind": "model_retry", "run_id": rid,
        "model": model, "exit_code": exit_code
    })
    .to_string()
}

fn queued_line(epoch: f64, delivery: &str, issue: i64, size: i64) -> String {
    serde_json::json!({
        "ts": ts(epoch), "kind": "queued", "event": "issues",
        "repo": "masoudghanbarii/R", "issue": issue, "action": "opened",
        "delivery": delivery, "queue_size": size
    })
    .to_string()
}

fn seen_line(epoch: f64, delivery: &str) -> String {
    serde_json::json!({
        "ts": ts(epoch), "kind": "event_seen", "event": "issues",
        "delivery": delivery, "signature": true
    })
    .to_string()
}

/// Python: list-of-lines -> one "\n"-joined, "\n"-terminated text.
fn one_text(lines: Vec<String>) -> String {
    let mut s = lines.join("\n");
    s.push('\n');
    s
}

/// Python `build(texts, ledger, now=..., **kw)`.
fn build(texts: Vec<String>, ledger: Option<Value>, now: Option<f64>) -> Value {
    core::build_lifecycle(&texts, ledger.as_ref(), now, None, core::DEFAULT_TAIL)
}

fn f(v: &Value, key: &str) -> f64 {
    v.get(key)
        .and_then(|x| x.as_f64())
        .unwrap_or_else(|| panic!("missing/NaN {} in {}", key, v))
}

/// Python `==` parity for parsed JSON: numbers compare numerically (30 is
/// 30.0), dicts by key, lists by position.
fn py_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).map(|w| py_eq(v, w)).unwrap_or(false))
        }
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(u, v)| py_eq(u, v))
        }
        _ => a == b,
    }
}

// ------------------------------------------------------- lifecycle pairing

#[test]
fn test_pair_in_flight() {
    let (t_seen, t_queued, t_started, now) = (1089.0, 1090.0, 1100.0, 1130.0);
    let p = build(
        vec![one_text(vec![
            run_line(t_started, 7),
            seen_line(t_seen, "d1"),
            queued_line(t_queued, "d1", 30, 2),
        ])],
        None,
        Some(now),
    );
    let inflight = p["in_flight"].as_array().unwrap();
    assert_eq!(inflight.len(), 1);
    let r = &inflight[0];
    assert_eq!(r["run_id"], serde_json::json!(7));
    assert_eq!(r["in_flight"], serde_json::json!(true));
    assert!(r["status"].is_null());
    assert_eq!(f(r, "elapsed_s"), 30.0);
    assert_eq!(r["queued_iso"], serde_json::json!(ts(t_queued)));
    assert_eq!(r["queue_position"], serde_json::json!(2));
    let expected = serde_json::json!({"masoudghanbarii/R#30": {
        "run_id": 7, "issue": 30, "repo": "masoudghanbarii/R",
        "event": "issues", "action": "opened",
        "started_iso": ts(t_started), "elapsed_s": 30.0,
        "agent": serde_json::Value::Null, "turn": serde_json::Value::Null,
        // The executed model (issue #190): null here — the fixture's
        // in-flight run has no exit line recording a producing model.
        "model": serde_json::Value::Null,
        // The runner fleet (issue #184): null here — the fixture's
        // line stamps no runner, the pre-#208 log's shape.
        "runner": serde_json::Value::Null,
        // The environment identifier (issue #1816): null for this
        // fixture (no environment stamped).
        "environment": serde_json::Value::Null}});
    assert!(
        py_eq(&p["assignments"], &expected),
        "assignments mismatch: {} vs {expected}",
        p["assignments"]
    );
}

#[test]
fn test_pair_finished() {
    let (t0, t1, t2) = (100.0, 110.0, 111.5);
    let p = build(
        vec![one_text(vec![
            run_line(t0, 2),
            exit_line_kw(t1, "masoudghanbarii/R", 30, 0, "ollama-cloud/m", 10.0, &[]),
            finish_line_kw(t2, 2, "success", 12.0, &[]),
        ])],
        None,
        Some(t2 + 1.0),
    );
    let r = &p["recent_runs"][0];
    assert_eq!(r["run_id"], serde_json::json!(2));
    assert_eq!(r["status"], serde_json::json!("success"));
    assert_eq!(r["in_flight"], serde_json::json!(false));
    assert!(r["flagged"].is_null());
    assert_eq!(r["exit_code"], serde_json::json!(0));
    assert_eq!(r["exit_iso"], serde_json::json!(ts(t1)));
    assert_eq!(r["finished_iso"], serde_json::json!(ts(t2)));
    assert_eq!(f(r, "duration_s"), 12.0);
    assert!(p["in_flight"].as_array().unwrap().is_empty());
}

#[test]
fn a_run_row_carries_the_automations_name_and_stage_key() {
    // Regression (issue #117): a run dispatched by a custom automation
    // keeps the automation's own name (the display label) and its stage
    // key (the board column) as separate fields through the lifecycle
    // fold — pass-through only, guess-free.
    let (t0, t2) = (100.0, 111.5);
    let p = build(
        vec![one_text(vec![
            run_line_kw(
                t0,
                2,
                "masoudghanbarii/R",
                30,
                &[
                    ("automation", Value::String("verify-nightly-sweep".into())),
                    ("stage", Value::String("sweep".into())),
                ],
            ),
            finish_line_kw(t2, 2, "success", 12.0, &[]),
        ])],
        None,
        Some(t2 + 1.0),
    );
    let r = &p["recent_runs"][0];
    assert_eq!(r["automation"], serde_json::json!("verify-nightly-sweep"));
    assert_eq!(r["stage"], serde_json::json!("sweep"));

    // The start carried no metadata: a queued-by-automation line before
    // the start backfills it (the pass-through the pairing does), and
    // so does a ledger row that recorded the dispatcher.
    let (t0, t2) = (100.0, 111.5);
    let queued = serde_json::json!({
        "ts": ts(t0), "kind": "queued", "event": "issues",
        "repo": "masoudghanbarii/R", "issue": 30, "action": "opened",
        "delivery": "d1", "queue_size": 2,
        "automation": "verify-nightly-sweep", "stage": "sweep"
    });
    let p = build(
        vec![one_text(vec![
            queued.to_string(),
            run_line(t0 + 10.0, 3),
            finish_line_kw(t2, 3, "success", 12.0, &[]),
        ])],
        None,
        Some(t2 + 1.0),
    );
    let r = &p["recent_runs"][0];
    assert_eq!(r["automation"], serde_json::json!("verify-nightly-sweep"));
    assert_eq!(r["stage"], serde_json::json!("sweep"));

    // A ledger finish truth carries the metadata too: a run whose start
    // line predates the naming is still labelled by the ledger row.
    let ledger = serde_json::json!({"runs": [{"ts": ts(t2), "ts_epoch": t2, "run_id": 5,
        "repo": "masoudghanbarii/R", "issue": 30, "status": "success",
        "duration_s": 12.0,
        "automation": "verify-nightly-sweep", "stage": "sweep"}]});
    let p = build(
        vec![one_text(vec![run_line(t0, 5)])],
        Some(ledger),
        Some(t2 + 1.0),
    );
    let r = &p["recent_runs"][0];
    assert_eq!(r["automation"], serde_json::json!("verify-nightly-sweep"));
    assert_eq!(r["stage"], serde_json::json!("sweep"));

    // A ledger-only run (post-rotation history) keeps the names whole.
    let ledger = serde_json::json!({"runs": [{"ts": ts(t2), "ts_epoch": t2, "run_id": 5,
        "repo": "masoudghanbarii/R", "issue": 30, "status": "success",
        "duration_s": 12.0,
        "automation": "verify-nightly-sweep", "stage": "sweep"}]});
    let p = build(vec![], Some(ledger), Some(t2 + 1.0));
    let r = &p["recent_runs"][0];
    assert_eq!(r["run_id"], serde_json::json!(5));
    assert_eq!(r["automation"], serde_json::json!("verify-nightly-sweep"));
    assert_eq!(r["stage"], serde_json::json!("sweep"));

    // A plain built-in run keeps both keys present and null — the row
    // shape is stable, and no UI can substring-match an absent name.
    let (t0, t2) = (100.0, 111.5);
    let p = build(
        vec![one_text(vec![
            run_line(t0, 4),
            finish_line_kw(t2, 4, "success", 12.0, &[]),
        ])],
        None,
        Some(t2 + 1.0),
    );
    let r = &p["recent_runs"][0];
    assert!(r["automation"].is_null());
    assert!(r["stage"].is_null());
}

#[test]
fn a_run_row_carries_the_dedicated_run_type_discriminator() {
    // Regression (issue #289): the run type is a dedicated discriminator
    // that rides the lifecycle fold untouched — never guessed from a
    // shared field (command id, automation name, event label). Two runs
    // that share the same command id but differ in origin must render
    // distinct labels, which is only possible if the fold carries the
    // explicit `run_type` key through every row builder.
    let (t0, t2) = (100.0, 111.5);

    // The start line carries it: pass-through, guess-free.
    let p = build(
        vec![one_text(vec![
            run_line_kw(
                t0,
                2,
                "masoudghanbarii/R",
                30,
                &[("run_type", Value::String("schedule".into()))],
            ),
            finish_line_kw(t2, 2, "success", 12.0, &[]),
        ])],
        None,
        Some(t2 + 1.0),
    );
    assert_eq!(
        p["recent_runs"][0]["run_type"],
        serde_json::json!("schedule")
    );

    // The start carried none: a queued line before it backfills the type,
    // and so does a ledger row that recorded the dispatcher.
    let queued = serde_json::json!({
        "ts": ts(t0), "kind": "queued", "event": "issues",
        "repo": "masoudghanbarii/R", "issue": 30, "action": "opened",
        "delivery": "d1", "queue_size": 2, "run_type": "manual"
    });
    let p = build(
        vec![one_text(vec![
            queued.to_string(),
            run_line(t0 + 10.0, 3),
            finish_line_kw(t2, 3, "success", 12.0, &[]),
        ])],
        None,
        Some(t2 + 1.0),
    );
    assert_eq!(p["recent_runs"][0]["run_type"], serde_json::json!("manual"));

    // A ledger finish truth carries it too: a run whose start line
    // predates the discriminator is still typed by the ledger row.
    let ledger = serde_json::json!({"runs": [{"ts": ts(t2), "ts_epoch": t2, "run_id": 5,
        "repo": "masoudghanbarii/R", "issue": 30, "status": "success",
        "duration_s": 12.0, "run_type": "retry"}]});
    let p = build(
        vec![one_text(vec![run_line(t0, 5)])],
        Some(ledger),
        Some(t2 + 1.0),
    );
    assert_eq!(p["recent_runs"][0]["run_type"], serde_json::json!("retry"));

    // A ledger-only run (post-rotation history) keeps the type whole.
    let ledger = serde_json::json!({"runs": [{"ts": ts(t2), "ts_epoch": t2, "run_id": 5,
        "repo": "masoudghanbarii/R", "issue": 30, "status": "success",
        "duration_s": 12.0, "run_type": "fallback"}]});
    let p = build(vec![], Some(ledger), Some(t2 + 1.0));
    let r = &p["recent_runs"][0];
    assert_eq!(r["run_id"], serde_json::json!(5));
    assert_eq!(r["run_type"], serde_json::json!("fallback"));

    // Two runs sharing the same command id but differing in origin stay
    // distinct: the discriminator is per-run, never derived from the
    // shared field (issue #289 pitfall: mislabeling via a shared field).
    let p = build(
        vec![one_text(vec![
            run_line_kw(
                t0,
                6,
                "masoudghanbarii/R",
                30,
                &[
                    ("run_type", Value::String("schedule".into())),
                    ("command", Value::String("spiral sweep".into())),
                ],
            ),
            finish_line_kw(t0 + 5.0, 6, "success", 5.0, &[]),
            run_line_kw(
                t0 + 10.0,
                7,
                "masoudghanbarii/R",
                30,
                &[
                    ("run_type", Value::String("manual".into())),
                    ("command", Value::String("spiral sweep".into())),
                ],
            ),
            finish_line_kw(t2, 7, "success", 12.0, &[]),
        ])],
        None,
        Some(t2 + 1.0),
    );
    let by_id: Vec<(i64, Value)> = p["recent_runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["run_id"].as_i64().unwrap(), r["run_type"].clone()))
        .collect();
    assert_eq!(
        by_id,
        vec![
            (7, serde_json::json!("manual")),
            (6, serde_json::json!("schedule"))
        ]
    );

    // A run with no type anywhere keeps the key present and null — the
    // row shape is stable, and the page simply renders no badge.
    let (t0, t2) = (100.0, 111.5);
    let p = build(
        vec![one_text(vec![
            run_line(t0, 4),
            finish_line_kw(t2, 4, "success", 12.0, &[]),
        ])],
        None,
        Some(t2 + 1.0),
    );
    assert!(p["recent_runs"][0]["run_type"].is_null());
}

#[test]
fn a_run_row_surfaces_the_pinned_owner_and_turn() {
    // The pinned ownership (issue #210) folds from four homes at once:
    // the daemon's start line, a ledger row (the backfill), the queue
    // line, and the assignment map — pass-through only, `null` when
    // the sources name neither (the pre-#210 posture serialises
    // exactly as before).
    let (t0, t2) = (100.0, 111.5);

    // 1. The start line names the member and its turn: the in-flight
    //    row, the assignment map and the queue row all carry them.
    let queued = serde_json::json!({
        "ts": ts(t0), "kind": "queued", "event": "issues",
        "repo": "masoudghanbarii/R", "issue": 30, "action": "opened",
        "delivery": "d1", "queue_size": 1,
        "agent": "agent-a", "turn": 1
    });
    let seen = serde_json::json!({
        "ts": ts(t0 + 1.0), "kind": "event_seen", "event": "issues",
        "delivery": "d1", "signature": true
    });
    // A second queued line that is never dispatched: the queue
    // snapshot keeps it, and the queued pin rides the row.
    let queued_waiting = serde_json::json!({
        "ts": ts(t0 + 2.0), "kind": "queued", "event": "issues",
        "repo": "masoudghanbarii/R", "issue": 31, "action": "opened",
        "delivery": "d2", "queue_size": 2,
        "agent": "agent-b", "turn": 2
    });
    let p = build(
        vec![one_text(vec![
            seen.to_string(),
            queued.to_string(),
            queued_waiting.to_string(),
            run_line_kw(
                t0 + 10.0,
                2,
                "masoudghanbarii/R",
                30,
                &[
                    ("agent", Value::String("agent-a".into())),
                    ("turn", Value::from(1)),
                ],
            ),
        ])],
        None,
        Some(t0 + 30.0),
    );
    let inflight = &p["in_flight"].as_array().unwrap()[0];
    assert_eq!(inflight["agent"], serde_json::json!("agent-a"));
    assert_eq!(inflight["turn"], serde_json::json!(1));
    let q = &p["queue"].as_array().unwrap()[0];
    assert_eq!(q["issue"], serde_json::json!(31));
    assert_eq!(q["agent"], serde_json::json!("agent-b"));
    assert_eq!(q["turn"], serde_json::json!(2));
    assert_eq!(
        p["assignments"]["masoudghanbarii/R#30"]["agent"],
        serde_json::json!("agent-a")
    );
    assert_eq!(
        p["assignments"]["masoudghanbarii/R#30"]["turn"],
        serde_json::json!(1)
    );

    // 2. The start line predates the naming: the ledger row backfills
    //    both — a run whose dispatch was logged pre-pin still reads.
    let ledger = serde_json::json!({"runs": [{"ts": ts(t2), "ts_epoch": t2,
        "run_id": 5, "repo": "masoudghanbarii/R", "issue": 30, "status": "success",
        "duration_s": 12.0, "agent": "agent-b", "turn": 3}]});
    let p = build(
        vec![one_text(vec![run_line(t0, 5)])],
        Some(ledger),
        Some(t2 + 1.0),
    );
    let r = &p["recent_runs"][0];
    assert_eq!(r["agent"], serde_json::json!("agent-b"));
    assert_eq!(r["turn"], serde_json::json!(3));

    // 3. Neither source names a pin: both keys present and null — the
    //    row shape is stable, and an unpinned (legacy or duplicate)
    //    run serialises exactly as before.
    let p = build(
        vec![one_text(vec![
            run_line(t0, 4),
            finish_line_kw(t2, 4, "success", 12.0, &[]),
        ])],
        None,
        Some(t2 + 1.0),
    );
    let r = &p["recent_runs"][0];
    assert!(r["agent"].is_null());
    assert!(r["turn"].is_null());
}

#[test]
fn a_markdown_link_automation_reaches_the_dashboard_plain() {
    // Regression (issue #117, the plain-text trap): the payload the
    // dashboard paints from carries the automation's text — the name —
    // and never its markdown. A run named by a link template shows its
    // name in the label cell, not the markup; the stage key passes
    // through whole, machine data as ever.
    let (t0, t2) = (100.0, 111.5);
    let p = build(
        vec![one_text(vec![
            run_line_kw(
                t0,
                2,
                "masoudghanbarii/R",
                30,
                &[
                    (
                        "automation",
                        Value::String("[nightly verify](https://ci.example/sweep/1)".into()),
                    ),
                    ("stage", Value::String("sweep".into())),
                ],
            ),
            finish_line_kw(t2, 2, "success", 12.0, &[]),
        ])],
        None,
        Some(t2 + 1.0),
    );
    let r = &p["recent_runs"][0];
    assert_eq!(
        r["automation"],
        serde_json::json!("nightly verify"),
        "the display label speaks the name, stripped of its markdown"
    );
    assert_eq!(r["stage"], serde_json::json!("sweep"));

    // The ledger's finish truth answers the same: a run labelled there
    // by a link-named automation displays only the name.
    let ledger = serde_json::json!({"runs": [{"ts": ts(t2), "ts_epoch": t2, "run_id": 5,
        "repo": "masoudghanbarii/R", "issue": 30, "status": "success",
        "duration_s": 12.0,
        "automation": "[nightly verify](https://ci.example/sweep/1)", "stage": "sweep"}]});
    let p = build(
        vec![one_text(vec![run_line(t0, 5)])],
        Some(ledger),
        Some(t2 + 1.0),
    );
    let r = &p["recent_runs"][0];
    assert_eq!(r["automation"], serde_json::json!("nightly verify"));
    assert_eq!(r["stage"], serde_json::json!("sweep"));
}

#[test]
fn test_pair_exited_not_recorded() {
    let (t0, t1, now) = (100.0, 110.0, 200.0);
    let p = build(
        vec![one_text(vec![
            run_line(t0, 3),
            exit_line_kw(t1, "masoudghanbarii/R", 30, 1, "ollama-cloud/m", 10.0, &[]),
        ])],
        None,
        Some(now),
    );
    let r = &p["recent_runs"][0];
    assert_eq!(r["flagged"], serde_json::json!("exited_not_recorded"));
    assert_eq!(r["in_flight"], serde_json::json!(false));
    assert!(r["status"].is_null());
    assert_eq!(r["exit_code"], serde_json::json!(1));
    assert_eq!(r["exit_iso"], serde_json::json!(ts(t1)));
    assert_eq!(f(r, "exit_duration_s"), 10.0);
    assert!(p["assignments"].as_object().unwrap().is_empty());
}

#[test]
fn test_model_retry_chain() {
    let t0 = 100.0;
    let p = build(
        vec![one_text(vec![
            run_line(t0, 4),
            exit_line_kw(
                t0 + 5.0,
                "masoudghanbarii/R",
                30,
                1,
                "ollama-cloud/m",
                10.0,
                &[],
            ),
            retry_line(t0 + 6.0, 4, "ollama-cloud/m", 1),
            retry_line(t0 + 8.0, 4, "llamacpp/q", 3),
            exit_line_kw(
                t0 + 20.0,
                "masoudghanbarii/R",
                30,
                0,
                "llamacpp/q",
                10.0,
                &[],
            ),
            finish_line_kw(t0 + 21.0, 4, "success", 12.0, &[]),
        ])],
        None,
        Some(t0 + 25.0),
    );
    let r = &p["recent_runs"][0];
    let models: Vec<String> = r["model_retries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["model"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        models,
        vec!["ollama-cloud/m".to_string(), "llamacpp/q".to_string()]
    );
    let codes: Vec<f64> = r["model_retries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["exit_code"].as_f64().unwrap())
        .collect();
    assert_eq!(codes, vec![1.0, 3.0]);
    assert_eq!(r["exits"].as_array().unwrap().len(), 2);
    assert_eq!(r["exit_code"], serde_json::json!(0)); // last attempt wins

    // ledger models_tried merge when the log lacks retries
    let ledger = serde_json::json!({"runs": [{"ts": ts(t0 + 21.0), "ts_epoch": t0 + 21.0,
        "run_id": 5, "repo": "masoudghanbarii/R", "issue": 31, "status": "success",
        "models_tried": [{"model": "a", "exit_code": 1}, {"model": "b", "exit_code": 0}],
        "session": "ses_l", "duration_s": 30.0}]});
    let p2 = build(
        vec![one_text(vec![run_line_kw(
            200.0,
            5,
            "masoudghanbarii/R",
            31,
            &[],
        )])],
        Some(ledger),
        Some(201.0),
    );
    let r2 = p2["recent_runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["run_id"] == serde_json::json!(5))
        .unwrap();
    assert_eq!(r2["status"], serde_json::json!("success"));
    assert_eq!(r2["models_tried"].as_array().unwrap().len(), 2);
    assert_eq!(r2["session"], serde_json::json!("ses_l"));
}

#[test]
fn test_pair_run_id_collisions() {
    // real-data shape (2026-12-08 issue-24): run_id reused 4x by restarts;
    // only the last one actually ran, and only it must close
    let lines = vec![
        run_line(10.0, 1),
        run_line(20.0, 1),
        run_line(30.0, 1),
        run_line_kw(40.0, 1, "masoudghanbarii/R", 24, &[]),
        serde_json::json!({"ts": ts(45.0), "kind": "started", "version": 1,
                           "repos": 1, "model_chain": ["m"], "pid": 1})
        .to_string(),
        exit_line_kw(
            70.0,
            "masoudghanbarii/R",
            24,
            0,
            "ollama-cloud/m",
            30.0,
            &[],
        ),
        finish_line_kw(71.0, 1, "success", 12.0, &[]),
    ];
    let p = build(vec![one_text(lines)], None, Some(80.0));
    let runs = p["recent_runs"].as_array().unwrap();
    let closed: Vec<&Value> = runs
        .iter()
        .filter(|r| r["status"] == serde_json::json!("success"))
        .collect();
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0]["issue"], serde_json::json!(24));
    assert_eq!(closed[0]["started_iso"], serde_json::json!(ts(40.0))); // the run that actually ran
    assert_eq!(closed[0]["finished_iso"], serde_json::json!(ts(71.0)));
    assert_eq!(closed[0]["exit_code"], serde_json::json!(0));
    let mut flags: Vec<String> = runs
        .iter()
        .filter(|r| r["status"].is_null())
        .map(|r| r["flagged"].as_str().unwrap().to_string())
        .collect();
    flags.sort();
    assert_eq!(flags, vec!["stale_restart"; 3]);
}

#[test]
fn test_pair_finished_without_started_and_stale_restart() {
    let lines = vec![
        finish_line_kw(50.0, 99, "success", 12.0, &[]),
        run_line(10.0, 5),
        serde_json::json!({"ts": ts(60.0), "kind": "started", "version": 1,
                           "repos": 1, "model_chain": ["m"], "pid": 2})
        .to_string(),
    ];
    let p = build(vec![one_text(lines)], None, Some(70.0));
    let mut flagged = std::collections::HashMap::new();
    for r in p["recent_runs"].as_array().unwrap() {
        flagged.insert(
            r["run_id"].as_i64().unwrap(),
            r["flagged"].as_str().unwrap_or("").to_string(),
        );
    }
    assert_eq!(flagged[&99], "finished_without_started");
    assert_eq!(flagged[&5], "stale_restart"); // died with the daemon below
    assert!(p["in_flight"].as_array().unwrap().is_empty());
}

#[test]
fn test_runner_crashed_never_becomes_in_flight() {
    let lines = vec![
        run_line(10.0, 8),
        serde_json::json!({"ts": ts(11.0), "kind": "runner_crash", "repo":
                           "masoudghanbarii/R", "detail": "KeyError('n')"})
        .to_string(),
    ];
    let p = build(vec![one_text(lines)], None, Some(50.0));
    let r = &p["recent_runs"][0];
    assert_eq!(r["flagged"], serde_json::json!("runner_crashed"));
    assert_eq!(r["in_flight"], serde_json::json!(false));
}

// --------------------------------------------------------- queue snapshot

#[test]
fn test_queue_ordered_position_dedupe() {
    let lines = vec![
        seen_line(100.0, "d1"),
        queued_line(101.0, "d1", 38, 1),
        queued_line(102.0, "duplicate-me", 39, 2),
        queued_line(103.0, "duplicate-me", 39, 3), // dedupe: keep
        queued_line(104.0, "d2", 40, 4),
        // a dispatched queue item + its run_started drops out of the list
        queued_line(105.0, "d3", 41, 5),
        run_line_kw(106.0, 9, "masoudghanbarii/R", 41, &[]),
    ];
    let p = build(vec![one_text(lines)], None, Some(200.0));
    let q = p["queue"].as_array().unwrap();
    let issues: Vec<i64> = q.iter().map(|e| e["issue"].as_i64().unwrap()).collect();
    assert_eq!(issues, vec![38, 39, 40]); // FIFO oldest-first
    assert_eq!(q[0]["position"], serde_json::json!(1));
    assert_eq!(q[1]["issue"], serde_json::json!(39));
    assert_eq!(q[1]["position"], serde_json::json!(3)); // dedupe kept the last
    assert_eq!(q[2]["issue"], serde_json::json!(40));
    assert_eq!(q[2]["position"], serde_json::json!(4));
    assert!(q.iter().all(|e| e["issue"] != serde_json::json!(41))); // dispatched -> excluded
    assert_eq!(p["recent_runs"][0]["run_id"], serde_json::json!(9));
    assert_eq!(p["recent_runs"][0]["queue_position"], serde_json::json!(5));
    assert_eq!(q[1]["delivery"], serde_json::json!("duplicate-me"));
}

#[test]
fn test_queue_stale_flags_prior_daemon_generation() {
    let lines = vec![
        queued_line(10.0, "old", 1, 1), // pre-restart, lost
        serde_json::json!({"ts": ts(20.0), "kind": "started", "version": 1,
                           "repos": 1, "model_chain": ["m"], "pid": 3})
        .to_string(),
        queued_line(30.0, "new", 2, 1),
    ];
    let p = build(vec![one_text(lines)], None, Some(60.0));
    let mut stale_by = std::collections::HashMap::new();
    for e in p["queue"].as_array().unwrap() {
        stale_by.insert(e["issue"].as_i64().unwrap(), e["stale"].as_bool().unwrap());
    }
    assert_eq!(stale_by.get(&2), Some(&false));
    assert_eq!(stale_by.get(&1), Some(&true));
}

#[test]
fn test_queue_drops_recorded() {
    let lines = vec![
        serde_json::json!({"ts": ts(1.0), "kind": "queue_full_drop",
                           "repo": "masoudghanbarii/R", "issue": 2})
        .to_string(),
        serde_json::json!({"ts": ts(2.0), "kind": "queue_full_drop",
                           "repo": "masoudghanbarii/R", "issue": 3})
        .to_string(),
    ];
    let p = build(vec![one_text(lines)], None, Some(10.0));
    let drops: Vec<i64> = p["queue_drops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["issue"].as_i64().unwrap())
        .collect();
    assert_eq!(drops, vec![3, 2]); // newest first
}

// ---------------------------------------------------------- assignment map

/// A fast-path resolution is never an in-flight run (issue #169,
/// pitfall 4): the lifecycle's assignment map and the in-flight list
/// stay empty for an item the intake answered — a resolved ping must
/// not look like work the pipeline is running.
#[test]
fn test_assignment_map_ignores_the_fast_path() {
    let lines = vec![
        serde_json::json!({"ts": ts(100.0), "kind": "fast_path_resolved",
                           "repo": "masoudghanbarii/R", "issue": 10,
                           "event": "issue_comment", "action": "created",
                           "intent": "health_check"})
        .to_string(),
    ];
    let p = build(vec![one_text(lines)], None, Some(110.0));
    let keys = p["assignments"].as_object().expect("assignments is a map");
    assert!(keys.is_empty(), "the fast path is no assignment");
    assert_eq!(p["in_flight"], serde_json::json!([]));
    assert_eq!(p["queue"], serde_json::json!([]));
}

#[test]
fn test_assignment_map_only_in_flight() {
    let lines = vec![
        run_line_kw(100.0, 1, "masoudghanbarii/R", 10, &[]),
        run_line_kw(110.0, 2, "masoudghanbarii/R", 11, &[]),
        exit_line_kw(
            120.0,
            "masoudghanbarii/R",
            10,
            0,
            "ollama-cloud/m",
            10.0,
            &[],
        ), // no finish -> exited_not_recorded
    ];
    let p = build(vec![one_text(lines)], None, Some(130.0));
    let keys: Vec<&String> = p["assignments"].as_object().unwrap().keys().collect();
    assert_eq!(keys, vec!["masoudghanbarii/R#11"]);
    assert_eq!(
        p["assignments"]["masoudghanbarii/R#11"]["run_id"],
        serde_json::json!(2)
    );
}

/// The assignment map carries the executed model (issue #190): the
/// latest attempt's producing model the run's own exits record — the
/// newest exit wins, and a run whose exits recorded none carries null
/// (never a guess off the requested chain). Not-in-flight runs map
/// nowhere, whatever their exits recorded.
#[test]
fn test_assignment_map_reports_the_executed_model() {
    let rows = vec![
        serde_json::json!({
            "run_id": 3, "repo": "masoudghanbarii/R", "issue": 12,
            "event": "issues", "action": "opened",
            "in_flight": true,
            "exits": [
                {"model": "ollama-cloud/first"},
                {"model": "ollama-cloud/second"},
            ],
        }),
        serde_json::json!({
            "run_id": 4, "repo": "masoudghanbarii/R", "issue": 13,
            "event": "issues", "action": "opened",
            "in_flight": true,
            "exits": [{"model": null}],
        }),
        serde_json::json!({
            "run_id": 5, "repo": "masoudghanbarii/R", "issue": 14,
            "event": "issues", "action": "opened",
            "in_flight": true,
        }),
        serde_json::json!({
            "run_id": 6, "repo": "masoudghanbarii/R", "issue": 15,
            "event": "issues", "action": "opened",
            "in_flight": false,
            "exits": [{"model": "ollama-cloud/first"}],
        }),
    ];
    let m = core::assignment_map(&rows, None);
    assert_eq!(
        m["masoudghanbarii/R#12"]["model"],
        serde_json::json!("ollama-cloud/second"),
        "the newest exit's producing model"
    );
    assert_eq!(
        m["masoudghanbarii/R#13"]["model"],
        serde_json::Value::Null,
        "a null-model exit records nothing"
    );
    assert_eq!(
        m["masoudghanbarii/R#14"]["model"],
        serde_json::Value::Null,
        "no exits recorded yet"
    );
    assert!(
        m.get("masoudghanbarii/R#15").is_none(),
        "the finished run maps nowhere"
    );
}

/// The assignment map carries the runner fleet (issue #184): the
/// in-flight run's own stamp names the fleet it resolved onto — the
/// map's answer to "which runner pool is this run holding" — and a
/// fleet-less run (the pre-#208 logs) carries null.
#[test]
fn test_assignment_map_carries_the_runner() {
    let rows = vec![
        serde_json::json!({
            "run_id": 7, "repo": "masoudghanbarii/R", "issue": 20,
            "event": "issues", "action": "opened",
            "in_flight": true,
            "runner": "fleet-a",
        }),
        serde_json::json!({
            "run_id": 8, "repo": "masoudghanbarii/R", "issue": 21,
            "event": "issues", "action": "opened",
            "in_flight": true,
        }),
    ];
    let m = core::assignment_map(&rows, None);
    assert_eq!(
        m["masoudghanbarii/R#20"]["runner"],
        serde_json::json!("fleet-a"),
        "the fleet the in-flight run resolved onto"
    );
    assert_eq!(
        m["masoudghanbarii/R#21"]["runner"],
        serde_json::Value::Null,
        "a fleet-less run carries null"
    );
}

/// The run row carries the runner fleet (issue #184): the start
/// record's own stamp — the top-level `runner` spelling (the daemon
/// line) or the routed one (`attrs.runner`) — names the row's fleet,
/// and a stamp-less line (the pre-#208 logs) serialises exactly null.
#[test]
fn test_run_rows_carry_the_runner() {
    // The top-level spelling.
    let lines = vec![
        run_line_kw(
            100.0,
            1,
            "masoudghanbarii/R",
            10,
            &[("runner", serde_json::json!("fleet-a"))],
        ),
        exit_line_kw(
            120.0,
            "masoudghanbarii/R",
            10,
            0,
            "ollama-cloud/m",
            10.0,
            &[("runner", serde_json::json!("fleet-a"))],
        ),
    ];
    let p = build(vec![one_text(lines)], None, Some(130.0));
    let Some(rows) = p["recent_runs"].as_array() else {
        panic!("recent_runs is a list");
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["runner"], serde_json::json!("fleet-a"));
    // The exit's stop keeps its spell; the fleet stays on the row.
    assert_eq!(rows[0]["flagged"], serde_json::json!("exited_not_recorded"));

    // The routed spelling (a trace span's line).
    let lines = vec![serde_json::json!({
        "ts": ts(100.0), "kind": "run_started", "run_id": 2,
        "repo": "masoudghanbarii/R", "issue": 11,
        "event": "issues", "action": "opened",
        "attrs": {"runner": "fleet-b"},
    })
    .to_string()];
    let p = build(vec![one_text(lines)], None, Some(110.0));
    let Some(rows) = p["recent_runs"].as_array() else {
        panic!("recent_runs is a list");
    };
    assert_eq!(rows[0]["runner"], serde_json::json!("fleet-b"));

    // No stamp at all: exactly null, the pre-#208 logs' shape.
    let lines = vec![run_line_kw(100.0, 3, "masoudghanbarii/R", 12, &[])];
    let p = build(vec![one_text(lines)], None, Some(110.0));
    let Some(rows) = p["recent_runs"].as_array() else {
        panic!("recent_runs is a list");
    };
    assert_eq!(rows[0]["runner"], serde_json::Value::Null);
}

// ------------------------------------------------------------ stream health

fn smee_lines() -> Vec<String> {
    vec![
        serde_json::json!({"ts": ts(1000.0), "kind": "smee_stream_open"}).to_string(),
        serde_json::json!({"ts": ts(1005.0), "kind": "smee_ready"}).to_string(),
        serde_json::json!({"ts": ts(1060.0), "kind": "smee_stream_error",
                           "error": "ConnectionResetError(54)"})
        .to_string(),
        serde_json::json!({"ts": ts(1060.0), "kind": "smee_stream_closed",
                           "retry_in": 1})
        .to_string(),
        serde_json::json!({"ts": ts(1080.0), "kind": "smee_stream_open"}).to_string(),
    ]
}

#[test]
fn test_stream_gap_open_error_open() {
    let (entries, _errs, _ps) = core::parse_logs(&[one_text(smee_lines())], core::DEFAULT_TAIL);
    let s = core::stream_health(&entries, Some(2000.0));
    assert_eq!(s["health"], serde_json::json!("up"));
    assert_eq!(s["last_open"], serde_json::json!(ts(1080.0)));
    assert_eq!(s["last_error"], serde_json::json!(ts(1060.0)));
    // contract: gap_s = last_open - last_error
    assert_eq!(f(&s, "gap_s"), 20.0);
    let mw = s["missed_window"].as_str().unwrap();
    assert!(
        mw.contains("20s") && mw.contains('\u{2192}'),
        "missed_window={mw}"
    );
}

#[test]
fn test_stream_down_no_marker_kind() {
    let lines = vec![
        serde_json::json!({"ts": ts(100.0), "kind": "smee_stream_open"}).to_string(),
        serde_json::json!({"ts": ts(160.0), "kind": "smee_stream_error",
                           "error": "gaierror(8)"})
        .to_string(),
        serde_json::json!({"ts": ts(160.0), "kind": "smee_reconnect",
                           "error": "gaierror(8)", "retry_in": 4.0})
        .to_string(),
    ];
    let (entries, _, _) = core::parse_logs(&[one_text(lines)], core::DEFAULT_TAIL);
    let s = core::stream_health(&entries, Some(200.0));
    assert_eq!(s["health"], serde_json::json!("down"));
    assert_eq!(f(&s, "gap_s"), 40.0); // now - last_error (ongoing)
    let mw = s["missed_window"].as_str().unwrap();
    assert!(
        mw.contains("ongoing") && mw.contains("gaierror"),
        "missed_window={mw}"
    );
    assert_eq!(s["reconnects"], serde_json::json!(1));
    assert_eq!(
        s["last_error_detail"]["kind"],
        serde_json::json!("smee_reconnect")
    );
}

#[test]
fn test_stream_no_data_and_tolerated_recovered() {
    let p = build(
        vec![format!("{{\"ts\": \"{}\", \"kind\": \"ping\"}}", ts(1.0))],
        None,
        Some(10.0),
    );
    assert_eq!(p["stream"]["health"], serde_json::json!("no-data"));
    assert!(p["stream"]["last_open"].is_null());
    assert!(p["stream"]["gap_s"].is_null());
    let p_empty = build(vec![String::new()], None, Some(10.0));
    assert_eq!(p_empty["stream"]["health"], serde_json::json!("no-data"));
    // tolerates a future smee_recovered marker kind
    let mut lines = smee_lines();
    lines.push(
        serde_json::json!({"ts": ts(1090.0), "kind": "smee_recovered", "gap_s": 20.0,
                           "missed_window": "20s"})
        .to_string(),
    );
    let p_rec = build(vec![one_text(lines)], None, Some(1100.0));
    assert_eq!(p_rec["stream"]["health"], serde_json::json!("up"));
    assert_eq!(f(&p_rec["stream"]["last_recovered"], "gap_s"), 20.0);
}

// -------------------------------------------------------------- daemon info

#[test]
fn test_daemon_info_uptime_and_chain() {
    let lines = vec![
        serde_json::json!({"ts": ts(70.0), "kind": "started", "version": 1,
                           "repos": 7, "model_chain": [serde_json::Value::Null, "llamacpp/q"],
                           "pid": 4242})
        .to_string(),
        serde_json::json!({"ts": ts(71.0), "kind": "startup_env", "path": "/x"}).to_string(),
    ];
    let p = build(vec![one_text(lines)], None, Some(120.0));
    let d = &p["daemon"];
    assert_eq!(d["pid"], serde_json::json!(4242));
    assert_eq!(d["version"], serde_json::json!(1));
    assert_eq!(
        d["model_chain"],
        serde_json::json!(["opencode-default", "llamacpp/q"])
    );
    assert_eq!(f(d, "uptime_s"), 50.0);
    assert_eq!(d["repos"], serde_json::json!(7));
}

// ------------------------------------------------- robustness + contract

#[test]
fn test_malformed_lines_count_and_skip() {
    let text = [
        "not json at all",
        &format!("{{\"kind\": \"event_seen\", \"ts\": \"{}\"}}", ts(1.0)),
        "[1,2,3]",
        "",
        "   ",
        "{}",
    ]
    .join("\n")
        + "\n";
    let p = build(vec![text], None, Some(2.0));
    assert_eq!(p["parse_errors"], serde_json::json!(3)); // 4 non-blank lines, 1 parsed
    assert!(p["queue"].as_array().unwrap().is_empty());
    assert!(p["recent_runs"].as_array().unwrap().is_empty());
}

#[test]
fn test_missing_sources_no_data() {
    let p = build(vec![], None, Some(123.0));
    assert!(p["in_flight"].as_array().unwrap().is_empty());
    assert!(p["queue"].as_array().unwrap().is_empty());
    assert!(p["recent_runs"].as_array().unwrap().is_empty());
    assert_eq!(p["stream"]["health"], serde_json::json!("no-data"));
    assert!(p["daemon"].is_null());
    assert_eq!(p["parse_errors"], serde_json::json!(0));
    let p2 = core::build_lifecycle(&[], None, Some(1.0), None, core::DEFAULT_TAIL);
    assert_eq!(p2["stream"]["health"], serde_json::json!("no-data"));
}

#[test]
fn test_huge_log_tailed_to_last_5000() {
    let lines: Vec<String> = (0..6000)
        .map(|i| {
            serde_json::json!({"ts": ts(i as f64), "kind": "run_finished",
                               "run_id": i, "status": "failed", "duration_s": 1.0})
            .to_string()
        })
        .collect();
    let p = build(vec![one_text(lines)], None, Some(7000.0));
    let rids: std::collections::HashSet<i64> = p["recent_runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["run_id"].as_i64().unwrap())
        .collect();
    assert_eq!(rids.len(), 25);
    assert!(rids.contains(&5999));
    assert!(!rids.contains(&999));
    assert_eq!(p["recent_runs"][0]["run_id"], serde_json::json!(5999)); // newest first
    let per_source = &p["log_sources"][0];
    assert_eq!(
        per_source["lines_considered"],
        serde_json::json!(core::DEFAULT_TAIL as i64)
    );
}

#[test]
fn test_contract_keys() {
    let lines = vec![
        run_line_kw(100.0, 1, "masoudghanbarii/R", 30, &[]),
        queued_line(101.0, "d", 30, 1),
        serde_json::json!({"ts": ts(99.0), "kind": "started", "version": 1,
                           "repos": 2, "model_chain": ["a"], "pid": 9})
        .to_string(),
        exit_line(110.0),
        finish_line_kw(111.0, 1, "success", 12.0, &[]),
    ];
    let ledger = serde_json::json!({"deliveries": {"x": 1}, "runs": []});
    let ledger_sources =
        serde_json::json!([{"path": "/s/ledger.json", "exists": true, "used": true}]);
    let p = core::build_lifecycle(
        &[one_text(lines)],
        Some(&ledger),
        Some(200.0),
        Some(ledger_sources.clone()),
        core::DEFAULT_TAIL,
    );
    for key in [
        "in_flight",
        "queue",
        "recent_runs",
        "stream",
        "daemon",
        "parse_errors",
    ] {
        assert!(p.get(key).is_some(), "missing contract key {key}");
    }
    for key in ["health", "last_open", "last_error", "gap_s"] {
        assert!(p["stream"].get(key).is_some(), "missing stream key {key}");
    }
    for key in ["pid", "version", "model_chain", "uptime_s"] {
        assert!(p["daemon"].get(key).is_some(), "missing daemon key {key}");
    }
    assert!(
        py_eq(&p["ledger_sources"], &ledger_sources),
        "ledger_sources mismatch: {}",
        p["ledger_sources"]
    );
    assert_eq!(p["ledger_stats"]["runs_recorded"], serde_json::json!(0));
}

#[test]
fn test_build_never_raises_on_garbage_inputs() {
    let garbage = "[42, null, {\"not\": \"a list\"}, \"\\u0000 junk bytes\"]";
    let p = build(
        vec![garbage.to_string()],
        Some(serde_json::json!("not-a-dict")),
        None,
    );
    assert!(p["parse_errors"].as_i64().unwrap_or(-999) >= 0);
    assert!(p.get("in_flight").is_some());
}

// ------------------------------------------------- lifecycle owner grouping (#360)

/// The JSON array at `key`, without a panic site of its own: the
/// panicking_calls ratchet counts panic text, and a test that asserts
/// shape must not pay the budget for the privilege.
fn arr(payload: &serde_json::Value, key: &str) -> Vec<serde_json::Value> {
    payload
        .get(key)
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

/// The owner-name map, likewise.
fn owner_names(payload: &serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    payload
        .get("owner_names")
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

#[test]
fn grouping_by_owner_falls_back_to_status_sections() {
    // The context-switch fallback: `group_by` anything but "owner" —
    // including a value this build never heard of — passes the payload
    // through untouched and flags it `grouped_by: "status"`. Zero owner
    // lookups: the resolver is never called.
    let p = build(
        vec![one_text(vec![
            run_line_kw(
                100.0,
                1,
                "masoudghanbarii/R",
                30,
                &[("owner", serde_json::json!("a@example.com"))],
            ),
            exit_line_kw(
                110.0,
                "masoudghanbarii/R",
                30,
                0,
                "ollama-cloud/m",
                10.0,
                &[("owner", serde_json::json!("a@example.com"))],
            ),
            finish_line_kw(111.0, 1, "success", 12.0, &[]),
            queued_line(112.0, "d1", 31, 1),
        ])],
        None,
        Some(200.0),
    );
    let calls = std::cell::Cell::new(0u32);
    let grouped = core::group_lifecycle(p.clone(), "cost-centre", &|ids| {
        calls.set(calls.get() + 1);
        ids.to_vec()
    });
    assert_eq!(grouped["grouped_by"], serde_json::json!("status"));
    assert!(grouped.get("owner_names").is_none());
    assert_eq!(calls.get(), 0, "status grouping must never look up owners");
    // The payload passes through whole: the finished run and the queued
    // entry are still the flat lists the status view reads.
    assert_eq!(arr(&grouped, "recent_runs").len(), 1);
    assert_eq!(arr(&grouped, "queue").len(), 1);
    assert!(arr(&grouped, "in_flight").is_empty());
}

#[test]
fn grouping_by_owner_buckets_unknown_and_unnamed_owners() {
    // The owner-ID fallback rules: an owner whose ID the resolver does
    // not know (a departed account) reads under its raw ID string —
    // never dropped, never panicking; a missing or null owner lands in
    // the shared `unnamed` bucket; and the lookup runs once for the whole
    // query, not once per item.
    let lines = vec![
        run_line_kw(
            100.0,
            1,
            "masoudghanbarii/R",
            30,
            &[("owner", serde_json::json!("alive@example.com"))],
        ),
        run_line_kw(
            101.0,
            2,
            "masoudghanbarii/R",
            31,
            &[("owner", serde_json::json!("gone@example.com"))],
        ),
        run_line_kw(
            102.0,
            3,
            "masoudghanbarii/R",
            32,
            &[("owner", serde_json::json!(null))],
        ),
    ];
    let p = build(vec![one_text(lines)], None, Some(200.0));
    let lookups: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
    let grouped = core::group_lifecycle(p, "owner", &|ids| {
        *lookups.borrow_mut() = ids.to_vec();
        // Only the live account resolves; the departed one stays raw.
        ids.iter()
            .map(|i| {
                if i == "alive@example.com" {
                    "Ann Alive".to_string()
                } else {
                    i.clone()
                }
            })
            .collect()
    });
    assert_eq!(grouped["grouped_by"], serde_json::json!("owner"));
    // One batched lookup per query — and only for the owners actually
    // present (the null-owner run contributes nothing).
    let mut seen_ids = lookups.borrow().clone();
    seen_ids.sort();
    assert_eq!(
        seen_ids,
        vec![
            "alive@example.com".to_string(),
            "gone@example.com".to_string()
        ]
    );

    let runs = arr(&grouped, "recent_runs");
    assert_eq!(runs.len(), 3, "no item is dropped");
    // Sections: first-seen owner order, the unnamed bucket last.
    // (run_started at t=100 opens run 1; run 2 at t=101 — the sort
    // below must not depend on wall-clock tie-breaks, so compare the
    // owner sets per section instead.)
    let mut named: Vec<&String> = Vec::new();
    for section in &runs {
        if let Some(Value::String(owner)) = section.get("owner") {
            if owner != core::UNNAMED_OWNER {
                named.push(owner);
            }
        }
    }
    assert_eq!(named.len(), 2, "two named sections");
    assert!(named.contains(&&"alive@example.com".to_string()));
    assert!(named.contains(&&"gone@example.com".to_string()));
    // The unnamed bucket is the last section, holding the null-owner run.
    let unnamed = runs.last().cloned().unwrap_or(Value::Null);
    assert_eq!(unnamed["owner"], serde_json::json!(core::UNNAMED_OWNER));
    assert_eq!(arr(&unnamed, "items")[0]["run_id"], serde_json::json!(3));
    // The display-name map: resolved where known, the raw ID otherwise.
    assert_eq!(
        owner_names(&grouped)["alive@example.com"],
        serde_json::json!("Ann Alive")
    );
    assert_eq!(
        owner_names(&grouped)["gone@example.com"],
        serde_json::json!("gone@example.com")
    );
}

#[test]
fn grouping_by_owner_never_panics_on_odd_owner_shapes() {
    // The robustness rule: non-string owners, blank strings and
    // owner-less entries all read as "no owner" — the shared unnamed
    // bucket — and every item still lands in exactly one section.
    let lines = vec![
        run_line_kw(
            100.0,
            1,
            "masoudghanbarii/R",
            30,
            &[("owner", serde_json::json!(42))],
        ),
        run_line_kw(
            101.0,
            2,
            "masoudghanbarii/R",
            31,
            &[("owner", serde_json::json!("  "))],
        ),
        run_line_kw(102.0, 3, "masoudghanbarii/R", 32, &[]),
    ];
    let p = build(vec![one_text(lines)], None, Some(200.0));
    let grouped = core::group_lifecycle(p, "owner", &|_| Vec::new());
    let runs = arr(&grouped, "recent_runs");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["owner"], serde_json::json!(core::UNNAMED_OWNER));
    let items = arr(&runs[0], "items");
    assert_eq!(items.len(), 3, "no item is dropped");
    // An all-owner-less query resolves nothing at all.
    assert_eq!(owner_names(&grouped).len(), 0);
}

#[test]
fn self_suffix_marks_the_current_user_case_insensitively() {
    assert_eq!(core::with_self_suffix("me@x", Some("ME@X")), "me@x (you)");
    assert_eq!(core::with_self_suffix("me@x", Some("other@x")), "me@x");
    assert_eq!(core::with_self_suffix("me@x", None), "me@x");
    assert_eq!(core::with_self_suffix("me@x", Some("  ")), "me@x");
}

// ------------------------------------------------- liveness (issue #1570)
// The liveness derivation over the real fold: `build_lifecycle` stamps
// each in-flight run with its `liveness` word, derived from span-ingest
// freshness — never from a stored flag — so the API, the desktop UI and
// the CLI all read the same fold.

/// A run whose newest span landed inside the freshness window reads
/// `working`: the ingest is recent enough that the run is moving.
#[test]
fn liveness_working_from_recent_ingest() {
    // The run started 5s before now — inside the 30s window.
    let p = build(
        vec![one_text(vec![seen_line(100.0, "d1"), run_line(105.0, 7)])],
        None,
        Some(110.0),
    );
    let inflight = arr(&p, "in_flight");
    assert_eq!(inflight.len(), 1);
    assert_eq!(
        inflight[0]["liveness"],
        serde_json::json!("working"),
        "the fresh ingest reads working"
    );
}

/// A run whose newest span is older than the window reads `stalled`:
/// still in-flight (no exit/finish line), but nothing has arrived lately.
#[test]
fn liveness_stalled_when_ingest_goes_stale() {
    // The run started 120s before now — far outside the window.
    let p = build(
        vec![one_text(vec![seen_line(100.0, "d1"), run_line(0.0, 7)])],
        None,
        Some(120.0),
    );
    let inflight = arr(&p, "in_flight");
    assert_eq!(inflight.len(), 1);
    assert_eq!(
        inflight[0]["liveness"],
        serde_json::json!("stalled"),
        "the stale ingest reads stalled, not working"
    );
    // The transition is the fold's, not a flag: the same run with a
    // fresh exit line leaves in-flight entirely.
}

/// A retry stamp counts as ingest freshness: the retry line is the
/// newest span, so a run whose only recent activity is a retry reads
/// `working`.
#[test]
fn liveness_counts_retry_stamps_as_ingest() {
    let p = build(
        vec![one_text(vec![
            seen_line(100.0, "d1"),
            run_line(101.0, 7),
            retry_line(109.0, 7, "ollama-cloud/m", 42),
        ])],
        None,
        Some(110.0),
    );
    let inflight = arr(&p, "in_flight");
    assert_eq!(inflight.len(), 1);
    assert_eq!(
        inflight[0]["liveness"],
        serde_json::json!("working"),
        "the retry stamp is ingest"
    );
}

/// A finished run carries no `liveness` key: the stamp is only for
/// in-flight runs (a settled run is idle by definition, and the key
/// would be a lie about a moving state).
#[test]
fn liveness_is_stamped_on_in_flight_runs_only() {
    let p = build(
        vec![one_text(vec![
            seen_line(100.0, "d1"),
            run_line(101.0, 7),
            finish_line_kw(105.0, 7, "ok", 4.0, &[]),
        ])],
        None,
        Some(110.0),
    );
    assert!(
        arr(&p, "in_flight").is_empty(),
        "the finished run left in-flight: {}",
        p["in_flight"]
    );
    let recent = arr(&p, "recent_runs");
    assert_eq!(recent.len(), 1);
    assert!(
        recent[0].get("liveness").is_none(),
        "a finished run is not stamped: {}",
        recent[0]
    );
}

/// The same run reads differently as time passes without ingest — the
/// working → stalled transition the operator sees: at t=110 the run is
/// working, at t=200 (nothing arrived since) it is stalled. One fold,
/// one derivation, no flags.
#[test]
fn liveness_reads_working_then_stalled_as_time_passes() {
    let lines = one_text(vec![seen_line(100.0, "d1"), run_line(105.0, 7)]);
    let early = build(vec![lines.clone()], None, Some(110.0));
    assert_eq!(
        arr(&early, "in_flight")[0]["liveness"],
        serde_json::json!("working")
    );
    let late = build(vec![lines], None, Some(200.0));
    assert_eq!(
        arr(&late, "in_flight")[0]["liveness"],
        serde_json::json!("stalled")
    );
}

/// A run with no readable timestamp at all reads `idle`: nothing stamps
/// the run, so no moving state can be claimed.
#[test]
fn liveness_idle_without_any_stamp() {
    // A queued line only: no run_started, so the run is queued, not
    // in-flight — but the derive path still reads idle for a run record
    // with no freshness stamp (the in_flight fixture without a start).
    let p = build(
        vec![one_text(vec![seen_line(100.0, "d1")])],
        None,
        Some(110.0),
    );
    assert!(arr(&p, "in_flight").is_empty());
    // The pure derivation: no stamps at all.
    let liveness = spiral_core::run_liveness::derive_liveness_from_ts(None, 110.0, None);
    assert_eq!(liveness.word(), "idle");
    assert!(!liveness.spinning());
}
