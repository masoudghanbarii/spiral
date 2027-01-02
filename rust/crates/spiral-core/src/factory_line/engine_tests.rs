use super::check::read;
use super::engine::*;
use super::Line;
use std::collections::BTreeMap;

const HEAD: &str = "version: 1\nname: x\ntrigger: {type: prompt}\n";

/// A run on a line, played by hand.
struct Play {
    line: Line,
    events: Vec<Event>,
    now: u64,
}

fn play(rest: &str) -> Play {
    let line = match read(&format!("{HEAD}{rest}")) {
        Ok(line) => line,
        Err(problems) => {
            let problems: Vec<String> = problems.iter().map(ToString::to_string).collect();
            assert_eq!(problems, Vec::<String>::new());
            Line {
                head: Vec::new(),
                steps: Vec::new(),
            }
        }
    };
    let mut play = Play {
        line,
        events: Vec::new(),
        now: 1000,
    };
    play.tell(What::Began {
        delivery: "one".into(),
    });
    play
}

impl Play {
    fn tell(&mut self, what: What) {
        self.events.push(Event { at: self.now, what });
    }

    fn run(&self) -> Run<'_> {
        Run::of(&self.line, &self.events)
    }

    /// Everything the engine decides by itself, then what it asks for.
    fn settle(&mut self) -> Vec<String> {
        for _ in 0..500 {
            let acts = next(&self.line, &self.events, self.now);
            let mut wrote = false;
            for act in &acts {
                if let Act::Write(what) = act {
                    self.tell(what.clone());
                    wrote = true;
                }
            }
            if !wrote {
                let id = |step: &usize| self.line.steps[*step].id.clone();
                let say = |act: &Act| match act {
                    Act::Work { step, round, .. } => format!("{} {round}", id(step)),
                    Act::RunLine { step, item, .. } => {
                        format!("{} [{}]", id(step), item.as_deref().unwrap_or(""))
                    }
                    Act::Ask { step, who, .. } => format!("{} asks {who}", id(step)),
                    Act::Prove(fact) => format!("? {fact}"),
                    Act::Sleep(at) => format!("until {}", at - 1000),
                    Act::Write(_) => String::new(),
                };
                return acts.iter().map(say).collect();
            }
        }
        vec!["never settles".into()]
    }

    fn round(&self, step: &str) -> u32 {
        let run = self.run();
        let place = self.line.steps.iter().position(|one| one.id == step);
        let last = place.and_then(|place| run.last(place).map(|turn| turn.round));
        last.unwrap_or(0)
    }

    fn done(&mut self, step: &str, values: &[(&str, &str)], facts: &[(&str, bool)]) -> Vec<String> {
        let to_text = |(key, value): &(&str, &str)| (key.to_string(), value.to_string());
        self.tell(What::Done {
            step: step.into(),
            round: self.round(step),
            out: Outcome {
                by: format!("{step}-agent"),
                values: values.iter().map(to_text).collect(),
                facts: facts
                    .iter()
                    .map(|(key, holds)| (key.to_string(), *holds))
                    .collect(),
                tokens: 100,
            },
            to: None,
        });
        self.settle()
    }

    fn failed(&mut self, step: &str) -> Vec<String> {
        self.tell(What::Failed {
            step: step.into(),
            round: self.round(step),
            why: "broke".into(),
            for_good: false,
            tokens: 0,
        });
        self.settle()
    }

    fn end(&self) -> String {
        let ended = self.run().ended;
        ended.map_or("still on".into(), |(how, why)| format!("{how:?}: {why}"))
    }
}

const NOTHING: [&str; 0] = [];

#[test]
fn a_line_runs_its_steps_in_turn_and_ends() {
    let mut run =
        play("steps:\n  - {id: a, block: agent.coding}\n  - {id: b, block: agent.docs}\n");
    assert_eq!(run.settle(), ["a 1"]);
    assert_eq!(run.settle(), ["a 1"], "asking twice starts nothing twice");
    assert_eq!(run.done("a", &[], &[]), ["b 1"]);
    assert_eq!(run.done("b", &[], &[]), NOTHING);
    assert_eq!(run.end(), "Done: 0/0 criteria hold.");
    run.tell(What::Heard {
        event: "late".into(),
    });
    assert_eq!(run.settle(), NOTHING);
}

const REVIEWED: &str = "limits: {rounds: 3, minutes: 60}\nsteps:\n  - {id: build, block: agent.coding}\n  - {id: review, block: agent.review}\n  - {id: ok, block: flow.condition, when: review.verdict == approved, yes: ship, no: build}\n  - {id: ship, block: integration.merge, requires: [ci-green]}\n";

#[test]
fn a_no_goes_back_and_old_proof_counts_no_more() {
    let mut run = play(REVIEWED);
    run.settle();
    run.tell(What::Proven {
        fact: "ci-green".into(),
        holds: true,
        by: "github".into(),
    });
    assert_eq!(run.done("build", &[], &[]), ["review 1"]);
    assert_eq!(
        run.done("review", &[("verdict", "changes")], &[]),
        ["build 2"]
    );
    assert_eq!(run.done("build", &[], &[]), ["review 2"]);
    let next = run.done("review", &[("verdict", "approved")], &[]);
    assert_eq!(next[0], "? ci-green", "it was green for the old code");
    run.tell(What::Proven {
        fact: "ci-green".into(),
        holds: true,
        by: "github".into(),
    });
    assert_eq!(run.settle(), ["ship 1"]);
    run.done("ship", &[], &[]);
    assert_eq!(run.end(), "Done: 0/0 criteria hold.");
}

#[test]
fn a_loop_ends_at_its_rounds_its_tokens_and_its_minutes() {
    let mut run = play(REVIEWED);
    run.settle();
    for _ in 0..3 {
        run.done("build", &[], &[]);
        run.done("review", &[("verdict", "changes")], &[]);
    }
    assert_eq!(
        run.end(),
        "Failed: `ok` failed: The limit of 3 rounds is reached."
    );

    let mut run = play(&REVIEWED.replace("minutes: 60", "tokens: 150"));
    run.settle();
    run.done("build", &[], &[]);
    run.done("review", &[("verdict", "changes")], &[]);
    assert!(run.end().contains("150 tokens"), "{}", run.end());

    let mut run = play(REVIEWED);
    run.settle();
    run.done("build", &[], &[]);
    run.now += 3600;
    run.done("review", &[("verdict", "changes")], &[]);
    assert!(run.end().contains("60 minutes"), "{}", run.end());
}

#[test]
fn a_loop_waits_longer_each_time() {
    let mut run = play("limits: {rounds: 9, minutes: 600}\nsteps:\n  - {id: a, block: agent.coding}\n  - {id: again, block: flow.loop, back-to: a, until: a.ok == yes, then: b, backoff: 10s}\n  - {id: b, block: agent.docs}\n");
    run.settle();
    assert_eq!(run.done("a", &[], &[]), ["until 10"]);
    run.now += 10;
    assert_eq!(run.settle(), ["a 2"]);
    assert_eq!(run.done("a", &[], &[]), ["until 30"]);
    run.now += 20;
    run.settle();
    assert_eq!(run.done("a", &[("ok", "yes")], &[]), ["b 1"]);
}

const APART: &str = "steps:\n  - {id: split, block: flow.parallel, branches: [a, b, c]}\n  - {id: a, block: agent.docs}\n  - {id: b, block: agent.docs}\n  - {id: c, block: agent.docs}\n  - {id: meet, block: flow.join, requires: [a, b, c], wait-for: 2}\n  - {id: z, block: agent.docs}\n";

#[test]
fn branches_run_side_by_side_and_a_join_counts_them() {
    for (word, needs) in [("2", 2), ("any", 1), ("all", 3)] {
        let mut run = play(&APART.replace("wait-for: 2", &format!("wait-for: {word}")));
        assert_eq!(run.settle(), ["a 1", "b 1", "c 1"]);
        for (count, step) in ["a", "b", "c"].iter().enumerate() {
            let next = run.done(step, &[], &[]);
            let on = next.iter().any(|act| act == "z 1");
            assert_eq!(on, count + 1 >= needs, "{word}: {step} {next:?}");
        }
        run.done("z", &[], &[]);
        assert_eq!(run.end(), "Done: 0/0 criteria hold.");
        assert_eq!(run.round("z"), 1, "a late branch starts nothing");
    }
}

#[test]
fn a_switch_takes_the_case_of_the_value() {
    let line = "steps:\n  - {id: look, block: agent.review}\n  - {id: which, block: flow.switch, value: look.kind, cases: {bug: fix, docs: write}, otherwise: done}\n  - {id: fix, block: agent.coding}\n  - {id: write, block: agent.docs, after: fix}\n";
    for (kind, next) in [
        ("bug", vec!["fix 1"]),
        ("docs", vec!["write 1"]),
        ("other", vec![]),
    ] {
        let mut run = play(line);
        run.settle();
        assert_eq!(run.done("look", &[("kind", kind)], &[]), next);
    }
}

#[test]
fn waits_end_by_time_by_event_and_by_timeout() {
    let mut run = play("steps:\n  - {id: rest, block: flow.wait, for: 10m}\n  - {id: hear, block: flow.wait, event: deployed, timeout: 1h}\n  - {id: z, block: agent.docs}\n");
    assert_eq!(run.settle(), ["until 600"]);
    run.now += 600;
    assert_eq!(run.settle(), ["until 4200"]);
    let mut late = Play {
        line: run.line.clone(),
        events: run.events.clone(),
        now: run.now + 3600,
    };
    late.settle();
    assert_eq!(
        late.end(),
        "Failed: `hear` failed: `deployed` did not come in time."
    );
    run.tell(What::Heard {
        event: "deployed".into(),
    });
    assert_eq!(run.settle(), ["z 1"]);
}

#[test]
fn only_the_named_person_can_approve() -> Result<(), String> {
    let mut run = play("steps:\n  - {id: a, block: agent.coding, agent: claude}\n  - {id: ask, block: flow.approval, who: Ada, timeout: 1h}\n  - {id: z, block: agent.docs}\n");
    run.settle();
    assert_eq!(run.done("a", &[], &[]), ["ask asks Ada", "until 3600"]);
    assert!(run.run().answered("ask", 1, "claude", true).is_err());
    assert!(run.run().answered("ask", 1, "Bo", true).is_err());
    assert!(run.run().answered("a", 1, "Ada", true).is_err());
    let no = run.run().answered("ask", 1, "ada", false)?;
    let yes = run.run().answered("ask", 1, "ada", true)?;
    let mut refused = Play {
        line: run.line.clone(),
        events: run.events.clone(),
        now: run.now,
    };
    refused.tell(no);
    refused.settle();
    assert_eq!(refused.end(), "Failed: `ask` failed: ada said no.");
    run.tell(yes);
    assert_eq!(run.settle(), ["z 1"]);
    Ok(())
}

#[test]
fn another_line_runs_once_for_each_item() {
    let line = "steps:\n  - {id: list, block: agent.review}\n  - {id: each, block: flow.for-each, items: list.files, line: fix-one, at-most: 3, together: 2}\n  - {id: z, block: agent.docs}\n";
    let part = |run: &mut Play, part: usize, why: &str| {
        run.tell(What::Part {
            step: "each".into(),
            round: 1,
            part,
            why: why.into(),
            tokens: 0,
        });
        run.settle()
    };
    let mut run = play(line);
    run.settle();
    let next = run.done("list", &[("files", "[\"a\",\"b\",\"c\"]")], &[]);
    assert_eq!(next, ["each [a]", "each [b]"]);
    assert_eq!(part(&mut run, 1, ""), ["each [a]", "each [c]"]);
    part(&mut run, 0, "");
    assert_eq!(part(&mut run, 2, ""), ["z 1"]);

    let mut run = play(line);
    run.settle();
    run.done("list", &[("files", "a\nb\nc\nd")], &[]);
    assert!(run.end().contains("4 items are more than"), "{}", run.end());

    let mut run = play(line);
    run.settle();
    assert_eq!(
        run.done("list", &[("files", "")], &[]),
        ["z 1"],
        "no items, no work"
    );
}

#[test]
fn a_failure_goes_where_on_error_says() {
    let mut run = play("steps:\n  - {id: a, block: agent.coding, on-error: tell}\n  - {id: z, block: agent.docs}\n  - {id: tell, block: agent.docs}\n");
    run.settle();
    assert_eq!(run.failed("a"), ["tell 1"]);
}

const UNDONE: &str = "steps:\n  - {id: a, block: agent.docs, undo: drop-a}\n  - {id: b, block: agent.docs, undo: drop-b}\n  - {id: go, block: integration.merge}\n  - {id: c, block: agent.docs, undo: drop-c}\n  - {id: d, block: agent.docs}\n  - {id: drop-a, block: agent.docs}\n  - {id: drop-b, block: agent.docs}\n  - {id: drop-c, block: agent.docs}\n";

#[test]
fn a_failed_run_takes_back_its_steps_last_first() {
    let mut run = play(UNDONE);
    run.settle();
    run.done("a", &[], &[]);
    assert_eq!(run.failed("b"), ["drop-b 1"], "it may have done half");
    assert_eq!(run.done("drop-b", &[], &[]), ["drop-a 1"]);
    run.failed("drop-a");
    assert_eq!(
        run.end(),
        "Failed: `b` failed: broke Not taken back: drop-a."
    );
}

#[test]
fn past_the_merge_a_failure_goes_forward() {
    let mut run = play(UNDONE);
    run.settle();
    for step in ["a", "b", "go", "c"] {
        run.done(step, &[], &[]);
    }
    assert_eq!(run.failed("d"), ["until 30"]);
    run.now += 30;
    assert_eq!(run.settle(), ["d 2"]);
    assert_eq!(run.failed("d"), ["until 90"]);
    run.now += 60;
    run.settle();
    run.failed("d");
    run.now += 120;
    assert_eq!(run.settle(), ["d 4"]);
    assert_eq!(
        run.failed("d"),
        ["drop-c 1"],
        "only what came after the merge"
    );
    run.done("drop-c", &[], &[]);
    assert_eq!(run.end(), "Failed: `d` failed: broke");
}

const GATED: &str = "limits: {rounds: 3, minutes: 600}\nsteps:\n  - {id: build, block: agent.coding}\n  - {id: review, block: agent.review}\ndone:\n  criteria: [tests-green, review-approved, {name: small, when: build.files < 40}]\n";

fn standings(run: &Play) -> Vec<Standing> {
    run.run()
        .criteria()
        .into_iter()
        .map(|(_, how)| how)
        .collect()
}

#[test]
fn the_done_gate_wants_proof_from_someone_else() {
    let mut run = play(GATED);
    run.settle();
    run.done("build", &[("files", "3")], &[("tests-green", true)]);
    let next = run.done("review", &[], &[("review-approved", true)]);
    assert_eq!(next, ["? tests-green", "until 86400"]);
    let own = Standing::OwnWord("build-agent".into());
    assert_eq!(
        standings(&run),
        [own.clone(), Standing::Met("review-agent".into()), own]
    );
    run.tell(What::Proven {
        fact: "tests-green".into(),
        holds: true,
        by: "github".into(),
    });
    run.settle();
    assert_eq!(run.end(), "still on");
    assert!(run.run().may_waive("small", "", "fine").is_err());
    assert!(run.run().may_waive("small", "build-agent", "fine").is_err());
    assert!(run.run().may_waive("small", "Ada", " ").is_err());
    assert!(run.run().may_waive("big", "Ada", "fine").is_err());
    let waived = |why: &str| What::Waived {
        criterion: "small".into(),
        who: "Ada".into(),
        why: why.into(),
    };
    run.tell(waived(""));
    run.settle();
    assert_eq!(run.end(), "still on", "a waiver without a reason is none");
    run.tell(waived("I counted them"));
    run.settle();
    assert_eq!(run.end(), "Done: 3/3 criteria hold.");
}

#[test]
fn the_done_gate_sends_back_what_failed() {
    let mut run = play(GATED);
    run.settle();
    run.done("build", &[("files", "3")], &[]);
    assert_eq!(
        run.done(
            "review",
            &[],
            &[("review-approved", false), ("tests-green", true)]
        ),
        ["build 2"]
    );
    let acts = next(&run.line, &run.events, run.now);
    let missing = acts.iter().find_map(|act| match act {
        Act::Work { missing, .. } => Some(missing.clone()),
        _ => None,
    });
    let missing = missing.unwrap_or_default();
    assert!(
        missing.contains(&"review-approved".to_string()),
        "{missing:?}"
    );
}

#[test]
fn a_run_not_done_in_a_day_says_what_is_missing() {
    let mut run = play("steps:\n  - {id: a, block: agent.docs}\ndone: {criteria: [ci-green]}\n");
    run.settle();
    run.done("a", &[], &[]);
    run.now += 86_400;
    run.settle();
    assert_eq!(run.end(), "Failed: 0/1 criteria hold. Missing: ci-green.");
}

#[test]
fn words_are_filled_with_what_was_recorded() {
    let mut run = play(
        "steps:\n  - {id: release, block: integration.release}\n  - {id: z, block: agent.docs}\n",
    );
    run.settle();
    run.done("release", &[("version", "1.2")], &[]);
    let filled = run.run().filled("Shipped {{release.version}} {{ z.x }}!");
    assert_eq!(filled, "Shipped 1.2 !");
}

#[test]
fn events_keep_their_form_in_the_trace() -> Result<(), serde_json::Error> {
    let event = Event {
        at: 5,
        what: What::Done {
            step: "a".into(),
            round: 1,
            out: Outcome {
                by: "claude".into(),
                values: BTreeMap::from([("files".to_string(), "3".to_string())]),
                ..Outcome::default()
            },
            to: Some(vec!["b".into()]),
        },
    };
    let text = serde_json::to_string(&event)?;
    assert_eq!(
        text,
        r#"{"at":5,"did":"done","step":"a","round":1,"by":"claude","values":{"files":"3"},"tokens":0,"to":["b"]}"#
    );
    assert_eq!(serde_json::from_str::<Event>(&text)?, event);
    Ok(())
}

/// Every run of a sound line ends, whatever its steps answer.
/// Numbers that look random and are the same each time.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, most: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as usize % most.max(1)
    }
}

/// Run a line with whatever may happen, and see that it ends, that no step
/// runs twice at once and that nothing starts beside a failure.
fn runs_out(line: &Line, dice: &mut Dice, text: &str) {
    let mut run = Play {
        line: line.clone(),
        events: Vec::new(),
        now: 1000,
    };
    run.tell(What::Began {
        delivery: "x".into(),
    });
    let mut left = 400;
    while run.run().ended.is_none() && left > 0 {
        left -= 1;
        let settled = run.settle();
        assert_ne!(settled, ["never settles"], "{text}");
        let now = run.run();
        let mut on: Vec<usize> = Vec::new();
        on.extend(
            now.turns
                .iter()
                .filter(|one| one.state == State::Running)
                .map(|one| one.step),
        );
        let many = on.len();
        on.sort_unstable();
        on.dedup();
        assert_eq!(on.len(), many, "{text}");
        let acts = next(&run.line, &run.events, run.now);
        let Some(act) = acts.get(dice.roll(acts.len())) else {
            continue;
        };
        match act {
            Act::Work { step, .. } => {
                let id = run.line.steps[*step].id.clone();
                if dice.roll(6) == 0 {
                    run.failed(&id);
                } else {
                    let verdict = ["approved", "changes"][dice.roll(2)];
                    let facts = [
                        ("changes-requested", dice.roll(2) == 0),
                        ("review-approved", dice.roll(2) == 0),
                    ];
                    run.done(&id, &[("verdict", verdict), ("files", "3")], &facts);
                }
            }
            Act::Prove(fact) => {
                let holds = dice.roll(3) > 0;
                run.tell(What::Proven {
                    fact: fact.clone(),
                    holds,
                    by: "github".into(),
                });
                run.now += 60;
            }
            Act::Sleep(at) => run.now = run.now.max(*at),
            _ => {}
        }
    }
    assert!(run.run().ended.is_some(), "{text}\n{:#?}", run.events);
}

#[test]
fn every_run_comes_to_an_end() {
    let circles = CIRCLES.map(String::from);
    let lines = [REVIEWED, APART, UNDONE, GATED, super::tests::SAMPLE].map(String::from);
    let mut dice = Dice(7);
    for text in lines.into_iter().chain(circles) {
        let text = match text.contains("version: 1") {
            true => text,
            false => format!("{HEAD}{text}"),
        };
        let Ok(line) = read(&text) else {
            assert_eq!(text, "a sound line");
            continue;
        };
        for _ in 0..100 {
            runs_out(&line, &mut dice, &text);
        }
    }
}

#[test]
fn a_line_nobody_thought_of_comes_to_an_end_too() {
    let mut dice = Dice(11);
    let mut sound = 0;
    for _ in 0..6000 {
        let many = 3 + dice.roll(4);
        let mut text = HEAD.to_string();
        if dice.roll(4) > 0 {
            text.push_str("limits: {rounds: 3, minutes: 600}\n");
        }
        text.push_str("steps:\n");
        for at in 0..many {
            let mut other = || match dice.roll(many + 1) {
                0 => "done".to_string(),
                at => format!("s{}", at - 1),
            };
            let (a, b, c) = (other(), other(), other());
            let what = match dice.roll(9) {
                0 => format!("flow.condition, when: s0.verdict == approved, yes: {a}, no: {b}"),
                1 => format!("flow.parallel, branches: [{a}, {b}]"),
                2 => format!("flow.join, requires: [{a}, {b}]"),
                3 => format!("flow.error-handler, catches: [{a}], then: {b}"),
                4 => format!("agent.docs, after: {a}"),
                5 => format!("agent.review, on-error: {c}"),
                6 => "integration.merge".to_string(),
                _ => "agent.coding".to_string(),
            };
            text.push_str(&format!("  - {{id: s{at}, block: {what}}}\n"));
        }
        let Ok(line) = read(&text) else {
            continue;
        };
        sound += 1;
        for _ in 0..8 {
            runs_out(&line, &mut dice, &text);
        }
    }
    assert!(sound > 100, "{sound}");
}

/// Circles no condition closes: by a failure, by branches, by `after`, and
/// one in which nobody has any work.
const CIRCLES: [&str; 4] = [
    "limits: {rounds: 3, minutes: 60}\nsteps:\n  - {id: build, block: agent.coding}\n  - {id: z, block: agent.docs}\n  - {id: h, block: flow.error-handler, catches: [build], then: build}\n",
    "limits: {rounds: 3, minutes: 60}\nsteps:\n  - {id: build, block: agent.coding}\n  - {id: ok, block: flow.condition, when: build.verdict == approved, yes: done, no: again}\n  - {id: again, block: flow.parallel, branches: [build]}\n",
    "limits: {rounds: 3, minutes: 60}\nsteps:\n  - {id: fix, block: agent.coding}\n  - {id: review, block: agent.review, after: fix}\n  - {id: ok, block: flow.condition, when: review.verdict == approved, yes: done, no: fix}\n",
    "limits: {rounds: 3, minutes: 60}\nsteps:\n  - {id: a, block: flow.parallel, branches: [b, c]}\n  - {id: b, block: flow.parallel, branches: [a]}\n  - {id: c, block: agent.docs}\n",
];

#[test]
fn a_limit_holds_whatever_closes_the_circle() {
    let mut run = play(CIRCLES[0]);
    run.settle();
    for _ in 0..3 {
        assert_eq!(run.end(), "still on");
        run.failed("build");
    }
    assert_eq!(
        run.end(),
        "Failed: `h` failed: The limit of 3 rounds is reached."
    );
    for text in &CIRCLES[1..3] {
        let mut run = play(text);
        run.settle();
        let mut left = 20;
        while run.end() == "still on" && left > 0 {
            left -= 1;
            for id in ["build", "review", "fix"] {
                run.done(id, &[("verdict", "changes")], &[]);
            }
        }
        assert!(run.end().contains("The limit of 3 rounds"), "{}", run.end());
    }
    let mut run = play(CIRCLES[3]);
    run.settle();
    assert!(run.events.len() < 40, "{}", run.events.len());
}

const RACED: &str = "limits: {rounds: 3, minutes: 60}\nsteps:\n  - {id: build, block: agent.coding}\n  - {id: split, block: flow.parallel, branches: [ask, ci]}\n  - {id: ask, block: flow.approval, who: Ada}\n  - {id: ship, block: integration.merge}\n  - {id: ci, block: gate.ci}\n  - {id: green, block: flow.condition, when: ci.v == ok, yes: fin, no: build}\n  - {id: fin, block: agent.docs, after: ship}\n";

#[test]
fn what_an_old_round_brings_late_counts_no_more() -> Result<(), String> {
    let mut run = play(RACED);
    run.settle();
    run.done("build", &[], &[]);
    let late = run.run().answered("ask", 1, "Ada", true)?;
    assert_eq!(run.done("ci", &[("v", "red")], &[]), ["build 2"]);
    run.tell(late);
    assert_eq!(run.settle(), ["build 2"], "the yes was to the old code");
    run.tell(What::Failed {
        step: "ask".into(),
        round: 1,
        why: "no".into(),
        for_good: true,
        tokens: 0,
    });
    assert_eq!(run.settle(), ["build 2"]);
    let again = run.done("build", &[], &[]);
    assert_eq!(again, ["ask asks Ada", "ci 2"]);
    assert!(run.run().answered("ask", 1, "Ada", true).is_err());

    let text = RACED
        .replace(
            "{id: ask, block: flow.approval, who: Ada}",
            "{id: ask, block: agent.review}",
        )
        .replace("yes: fin", "yes: ship")
        .replace(
            "integration.merge}",
            "integration.merge, requires: [review-approved]}",
        );
    let mut run = play(&text);
    run.settle();
    run.done("build", &[], &[]);
    run.done("ci", &[("v", "red")], &[]);
    run.done("ask", &[], &[("review-approved", true)]);
    run.done("build", &[], &[]);
    let on = run.done("ci", &[("v", "ok")], &[]);
    assert!(on.contains(&"ask 2".to_string()), "{on:?}");
    assert_eq!(run.round("ship"), 0);
    Ok(())
}

#[test]
fn a_merge_that_ends_late_still_cannot_be_undone() {
    let mut run = play(RACED);
    run.settle();
    run.done("build", &[], &[]);
    let yes = run.run().answered("ask", 1, "Ada", true);
    yes.into_iter().for_each(|yes| run.tell(yes));
    run.settle();
    assert_eq!(run.done("ci", &[("v", "red")], &[]), ["build 2"]);
    run.done("ship", &[], &[]);
    assert!(run.run().pivot().is_some());
}

#[test]
fn what_was_done_before_the_merge_is_not_undone() {
    let mut run = play("steps:\n  - {id: split, block: flow.parallel, branches: [m, x]}\n  - {id: x, block: agent.docs, undo: dx}\n  - {id: m, block: integration.merge}\n  - {id: fin, block: flow.join, requires: [m, x]}\n  - {id: z, block: agent.docs}\n  - {id: dx, block: agent.docs}\n");
    run.settle();
    run.done("x", &[], &[]);
    run.done("m", &[], &[]);
    run.tell(What::Failed {
        step: "z".into(),
        round: 1,
        why: "broke".into(),
        for_good: true,
        tokens: 0,
    });
    assert_eq!(run.settle(), NOTHING);
    assert_eq!(run.end(), "Failed: `z` failed: broke");
}

#[test]
fn one_event_ends_one_wait() {
    let mut run = play("limits: {rounds: 3, minutes: 60}\nsteps:\n  - {id: build, block: agent.coding}\n  - {id: hear, block: flow.wait, event: deployed, timeout: 1d}\n  - {id: ok, block: flow.condition, when: build.v == good, yes: ship, no: build}\n  - {id: ship, block: agent.docs}\n");
    run.settle();
    let heard = || What::Heard {
        event: "deployed".into(),
    };
    run.tell(heard());
    assert_eq!(run.done("build", &[("v", "bad")], &[]), ["build 2"]);
    let waits = run.done("build", &[("v", "good")], &[]);
    assert_eq!(waits, [format!("until {}", 86_400)]);
    run.tell(heard());
    assert_eq!(run.settle(), ["ship 1"]);
}

#[test]
fn nothing_starts_beside_a_failure() {
    let mut run = play("steps:\n  - {id: split, block: flow.parallel, branches: [w, a]}\n  - {id: w, block: flow.wait, event: never, timeout: 10s}\n  - {id: a, block: agent.docs}\n  - {id: b, block: agent.docs}\n  - {id: end, block: flow.join, requires: [w, b]}\n");
    run.settle();
    run.now += 10;
    run.done("a", &[], &[]);
    assert_eq!(run.round("b"), 0);
    assert_eq!(
        run.end(),
        "Failed: `w` failed: `never` did not come in time."
    );
}

#[test]
fn lists_versions_and_costs_are_read_as_they_are() {
    let text = "limits: {rounds: 3, tokens: 250}\nsteps:\n  - {id: a, block: agent.coding}\n  - {id: v, block: flow.condition, when: a.v == 1.1, yes: done, no: each}\n  - {id: each, block: flow.for-each, items: a.list, line: x, at-most: 5, together: 5}\n";
    let mut run = play(text);
    run.settle();
    let on = run.done("a", &[("v", "1.10"), ("list", "[1, \"two\"]")], &[]);
    assert_eq!(on, ["each [1]", "each [two]"]);
    let mut run = play(text);
    run.settle();
    run.done("a", &[], &[]);
    assert_eq!(
        run.end(),
        "Failed: `each` failed: `a.list` was not recorded."
    );
    // The same start twice is one.
    let mut run = play(text);
    run.settle();
    run.tell(What::Started {
        step: "a".into(),
        round: 1,
        undoes: None,
    });
    assert_eq!(run.settle(), ["a 1"]);
}

#[test]
fn what_the_parts_of_a_step_cost_counts() {
    let mut run = play("limits: {rounds: 9, tokens: 1500}\nsteps:\n  - {id: list, block: agent.review}\n  - {id: sub, block: flow.sub-line, line: x}\n  - {id: ok, block: flow.condition, when: list.v == good, yes: done, no: list}\n");
    run.settle();
    for round in 1..=2 {
        assert_eq!(run.end(), "still on");
        run.done("list", &[("v", "bad")], &[]);
        run.tell(What::Part {
            step: "sub".into(),
            round,
            part: 0,
            why: String::new(),
            tokens: 1000,
        });
        run.settle();
    }
    assert_eq!(
        run.end(),
        "Failed: `ok` failed: The limit of 1500 tokens is reached."
    );
}
