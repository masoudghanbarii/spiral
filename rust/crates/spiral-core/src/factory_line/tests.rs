use super::canvas::{New, Place};
use super::check::{edges, read, Way};
use super::edit::{apply, Edit};
use super::json_schema::{schema, text, NAME, RECORDED, SCOPE, SPAN, TEMPLATE};
use super::*;
use crate::automation_yaml::Yaml;
use serde_json::Value;

pub(super) const SAMPLE: &str = include_str!("samples/standard-ship.yaml");
/// The file as the frame "Project - Factory YAML" draws it: no `done`.
const FRAME: &str = r##"# spiral.factory.yaml: the factory line as code
# Canvas and file round-trip. Schema-validated, diffable.
version: 1
name: standard-ship
template: shared/standard-ship  # or: own
trigger:
  type: prompt
steps:
  - id: build  # running now
    block: agent.coding
    agent: claude
    output: draft-pr
    integration: github  # or gitlab, same block
    secrets: [scope:github-pr] # reference, never a value
  - id: review-draft
    block: agent.review
    agent: review-agent
    on: draft-pr
  - id: mark-ready
    block: gate.mark-ready
    requires: [review-draft]
  - id: review-pr
    block: agent.review
    agent: pr-review-agent
    on: ready-pr
  - id: merge
    block: integration.merge
    requires: [review-pr, ci-green]
  - id: document
    block: agent.docs
    after: merge  # documentation after merge, by design
  - id: release
    block: integration.release
    requires: [document]
  - id: announce
    block: notify.slack
    channel: "#shipped"
    message: "Shipped: {{release.version}}"
"##;

fn said(text: &str) -> String {
    match read(text) {
        Ok(_) => String::new(),
        Err(problems) => problems.iter().map(|p| format!("{p}\n")).collect(),
    }
}

/// A line of `steps`, with a head that is sound.
fn with_steps(steps: &str) -> String {
    format!("version: 1\nname: x\ntrigger: {{type: prompt}}\nsteps:\n{steps}")
}

#[test]
fn both_frames_files_are_sound() {
    assert_eq!(said(SAMPLE), "");
    assert_eq!(said(FRAME), "");
}

#[test]
fn the_demo_line_goes_the_way_the_blueprint_draws() -> Result<(), Vec<Problem>> {
    let line = read(SAMPLE)?;
    let name = |index: Option<usize>| index.map_or("·", |index| line.steps[index].id.as_str());
    let ways: Vec<String> = edges(&line)
        .iter()
        .map(|edge| {
            let way = match &edge.way {
                Way::Route(name) => name.as_str(),
                Way::Next => "",
                Way::Error => "error",
            };
            format!("{} {way}> {}", name(edge.from), name(edge.to))
        })
        .collect();
    assert_eq!(
        ways,
        [
            "changes-requested yes> build",
            "changes-requested no> mark-ready",
            "· > build",
            "build > review-draft",
            "review-draft > changes-requested",
            "mark-ready > review-pr",
            "review-pr > merge",
            "merge > document",
            "document > release",
            "release > announce",
            "announce > ·",
        ]
    );
    Ok(())
}

#[test]
fn a_loop_without_limits_is_refused() {
    let endless = SAMPLE
        .replace("  rounds: 3\n  tokens: 2000000\n", "")
        .replace("limits:  # how long a loop may go round\n", "");
    assert!(said(&endless).contains("`changes-requested` could go round forever"));
    let half = SAMPLE.replace("  tokens: 2000000\n", "");
    assert!(said(&half).contains("`limits` needs `rounds`, and `tokens` or `minutes`"));
    let own = endless.replace(
        "    no: mark-ready\n",
        "    no: mark-ready\n    limits: {rounds: 2, minutes: 30}\n",
    );
    assert_eq!(said(&own), "");
}

#[test]
fn a_secret_never_passes_and_is_never_repeated() {
    let token = format!("ghp_{}", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8");
    for text in [
        SAMPLE.replace("[scope:github-pr]", &format!("[{token}]")),
        SAMPLE.replace("Shipped: ", &token),
        SAMPLE.replace("# or: own", &format!("# {token}")),
    ] {
        let said = said(&text);
        assert!(said.contains("looks like a secret"), "{said}");
        assert!(!said.contains(&token));
    }
    let hook = "https://hooks.slack.com/services/T0/B0/abc";
    for other in [
        "https://HOOKS.slack.com/services/T0",
        "https://discordapp.com/api/webhooks/1/x",
    ] {
        assert!(said(&SAMPLE.replace("#shipped", other)).contains("looks like a secret"));
    }
    let about = SAMPLE.replace("or: own", "see https://hooks.slack.com/ for setup");
    assert_eq!(said(&about), "");
    for text in [
        SAMPLE.replace("tests-green, ", &format!("{token}, ")),
        SAMPLE.replace("id: announce", &format!("id: {token}")),
        SAMPLE.replace("agent: claude", &format!("{token}: x")),
        SAMPLE.replace("#shipped", hook),
        SAMPLE.replace("agent: claude", &format!("\"{hook}\": x")),
    ] {
        let said = said(&text);
        assert!(said.contains("looks like a secret"), "{said}");
        assert!(!said.contains(&token) && !said.contains("T0/B0"), "{said}");
    }
    let named = SAMPLE.replace("secrets: [scope:github-pr]", "github-token: abc");
    assert!(said(&named).contains("would hold a secret"));
    let value = SAMPLE.replace("scope:github-pr", "hunter2");
    assert!(said(&value).contains("a list of scopes, never a value"));
}

#[test]
fn what_is_wrong_is_said_on_its_line() {
    let cases = [
        ("  - id: a\n    block: agent.magic\n", "line 5: There is no block `agent.magic`"),
        ("  - id: a\n    block: gate.ci\n    colour: red\n", "`colour` is not known here"),
        ("  - id: a\n    block: gate.ci\n    after: b\n", "there is no such step"),
        ("  - id: a\n    block: gate.ci\n    after: a\n", "names the step itself"),
        ("  - id: a\n    block: gate.ci\n    on: docs\n", "No step before this one makes `docs`"),
        ("  - id: a\n    block: gate.ci\n  - id: a\n    block: gate.ci\n", "Two steps are called `a`"),
        ("  - id: a\n    block: gate.ci\n    after: x\n    after: y\n", "`after` is written twice"),
        ("  - id: a\n    block: notify.slack\n    channel: x\n", "needs `message`"),
        ("  - id: a\n    block: flow.wait\n", "either `for` or `event`"),
        ("  - id: a\n    block: flow.wait\n    for: 5 minutes\n", "a time such as"),
        ("  - id: a\n    block: flow.wait\n    event: x\n", "needs a `timeout`"),
        (
            "  - id: a\n    block: flow.condition\n    when: is it good\n    yes: done\n    no: done\n",
            "must be `step.field`",
        ),
        (
            "  - id: a\n    block: flow.condition\n    yes: done\n    no: done\n",
            "`a` is not a fact",
        ),
        (
            "  - id: a\n    block: gate.ci\n    after: b\n  - id: b\n    block: gate.ci\n    after: a\n",
            "`a`, `b` wait for each other",
        ),
        (
            "  - id: a\n    block: flow.condition\n    when: ci-green\n    yes: done\n    no: done\n  - id: b\n    block: gate.ci\n",
            "Nothing leads to `b`",
        ),
        (
            "  - id: a\n    block: flow.parallel\n    branches: [b, c]\n  - id: b\n    block: gate.ci\n  - id: c\n    block: gate.ci\n",
            "`b` leads nowhere",
        ),
        // A wait that never ends.
        (
            "  - id: q\n    block: flow.condition\n    when: ci-green\n    yes: b\n    no: done\n  - id: b\n    block: gate.ci\n    requires: [c]\n  - id: c\n    block: gate.ci\n    after: b\n",
            "`b` waits for `c`, which comes only after it",
        ),
        (
            "  - id: a\n    block: gate.ci\n    requires: [merged-pr]\n  - id: b\n    block: integration.merge\n",
            "`a` waits for `merged-pr`, which comes only after it",
        ),
        (
            "  - id: q\n    block: flow.condition\n    when: ci-green\n    yes: b\n    no: c\n  - id: b\n    block: gate.ci\n  - id: c\n    block: gate.ci\n  - id: d\n    block: flow.join\n    requires: [b, c]\n",
            "never gets there",
        ),
        (
            "  - id: a\n    block: gate.ci\n    on-error: z\n  - id: z\n    block: gate.ci\n  - id: b\n    block: gate.ci\n    after: a\n    requires: [z]\n",
            "`b` waits for `z`, which runs only when something fails",
        ),
        (
            "  - id: a\n    block: gate.ci\n    undo: b\n  - id: b\n    block: gate.ci\n    undo: a\n",
            "starts no step",
        ),
        (
            "  - id: a\n    block: gate.ci\n    on-error: z\n  - id: b\n    block: gate.ci\n  - id: z\n    block: gate.ci\n    requires: [b]\n",
            "waits for `b`",
        ),
        (
            "  - id: q1\n    block: flow.condition\n    when: ci-green\n    yes: b\n    no: q2\n  - id: b\n    block: gate.ci\n  - id: q2\n    block: flow.condition\n    when: ci-green\n    yes: c\n    no: k\n  - id: c\n    block: gate.ci\n  - id: k\n    block: gate.ci\n  - id: j\n    block: flow.join\n    requires: [b, c]\n    wait-for: any\n    after: k\n",
            "`j` waits for `b`, and a run that goes another way",
        ),
        (
            "  - id: a\n    block: gate.ci\n    undo: back\n  - id: b\n    block: gate.ci\n  - id: back\n    block: gate.ci\n    requires: [b]\n",
            "`a` may have to be undone before that",
        ),
        (
            "  - id: a\n    block: gate.ci\n  - id: b\n    block: gate.ci\n    undo: a\n",
            "so it must stand after it",
        ),
        ("  - id: a\n    block: flow.switch\n    value: b.x\n    cases: {x: done}\n    otherwise: done\n", "no step `b` to ask about"),
        ("  - id: a\n    block: flow.switch\n    value: a.x\n    cases: {x: done, x: a}\n    otherwise: done\n", "`x` is written twice"),
        ("  - id: a\n    block: gate.ci\ndone:\n  criteria:\n    - name: x\n      when: ghost.tests == passed\n", "no step `ghost`"),
        ("  - id: a\n    block: gate.ci\ndone:\n  criteria:\n    - name: x\n      when: vibes-good\n", "`vibes-good` is not a fact"),
    ];
    for (steps, wanted) in cases {
        let said = said(&with_steps(steps));
        assert!(said.contains(wanted), "wanted {wanted}, was told {said}");
    }
}

#[test]
fn branches_join_and_errors_are_caught() {
    let steps = "  - id: split\n    block: flow.parallel\n    branches: [b, c]\n  - id: b\n    block: gate.ci\n    undo: put-back\n  - id: c\n    block: gate.ci\n  - id: both\n    block: flow.join\n    requires: [b, c]\n    wait-for: all\n  - id: caught\n    block: flow.error-handler\n    catches: [b]\n    then: tell\n  - id: tell\n    block: notify.slack\n    channel: x\n    message: y\n  - id: put-back\n    block: gate.ci\n";
    assert_eq!(said(&with_steps(steps)), "");
    let undone = SAMPLE.replace(
        "    requires: [review-pr, ci-green]\n",
        "    requires: [review-pr, ci-green]\n    undo: revert\n",
    );
    for wait in ["on: merged-pr", "requires: [merge]"] {
        let revert = format!("  - id: revert\n    block: agent.coding\n    {wait}\ndone:");
        let text = undone.replace("done:", &revert);
        assert_ne!(text, SAMPLE);
        assert_eq!(said(&text), "", "{wait}");
    }
    let caught = "  - id: q\n    block: flow.condition\n    when: ci-green\n    yes: p\n    no: done\n  - id: p\n    block: gate.ci\n  - id: b\n    block: gate.ci\n  - id: h\n    block: flow.error-handler\n    catches: [b]\n    then: tell\n  - id: tell\n    block: gate.ci\n    requires: [p]\n";
    assert_eq!(said(&with_steps(caught)), "");
    // A gate that sends the work back holds no branch up for good.
    let again = "limits: {rounds: 3, minutes: 9}\nsteps:\n  - id: split\n    block: flow.parallel\n    branches: [b, c]\n  - id: b\n    block: gate.ci\n  - id: q\n    block: flow.condition\n    when: ci-green\n    yes: both\n    no: b\n  - id: c\n    block: gate.ci\n    on-error: tell\n  - id: both\n    block: flow.join\n    requires: [q, c]\n    after: c\n  - id: tell\n    block: gate.ci\n";
    let again = with_steps("").replace("steps:\n", again);
    assert_eq!(said(&again), "");
    let more = steps.replace("wait-for: all", "wait-for: 3");
    assert!(said(&with_steps(&more)).contains("more than the steps"));
}

#[test]
fn ways_that_part_meet_again() {
    let steps = "  - id: q\n    block: flow.condition\n    when: ci-green\n    yes: b\n    no: c\n  - id: b\n    block: gate.ci\n  - id: c\n    block: gate.ci\n";
    assert!(said(&with_steps(steps)).contains("`b` leads nowhere. Add `after: b`"));
    assert_eq!(said(&with_steps(&format!("{steps}    after: b\n"))), "");
    let any = "  - id: d\n    block: flow.join\n    requires: [b, c]\n    wait-for: any\n";
    assert_eq!(said(&with_steps(&format!("{steps}{any}"))), "");
}

#[test]
fn an_edit_touches_only_its_own_lines() -> Result<(), Problem> {
    let same = |text: &str, edit: Edit, from: &str, to: &str| {
        let out = apply(text, &edit)?;
        assert_eq!(out, text.replacen(from, to, 1), "{edit:?}");
        Ok::<_, Problem>(())
    };
    let set = |id: &str, key: &str, value: Option<Yaml>| Edit::Set {
        id: id.into(),
        key: key.into(),
        value,
    };
    let word = |text: &str| Some(Yaml::Str(text.into()));
    for ending in ["\n", "\r\n"] {
        let text = SAMPLE.replace('\n', ending);
        let gitlab = set("build", "integration", word("gitlab"));
        same(&text, gitlab, "integration: github", "integration: gitlab")?;
        let line = format!("    on: draft-pr{ending}");
        same(&text, set("review-draft", "on", None), &line, "")?;
        let with = format!("{line}    title: \"It's # fine\"{ending}");
        same(
            &text,
            set("review-draft", "title", word("It's # fine")),
            &line,
            &with,
        )?;
        let own = Edit::Head {
            key: "template".into(),
            value: word("own"),
        };
        same(
            &text,
            own,
            "template: shared/standard-ship",
            "template: own",
        )?;
    }
    Ok(())
}

#[test]
fn a_new_id_reaches_every_step_that_names_the_old_one() -> Result<(), Problem> {
    let edit = Edit::Rename {
        id: "build".into(),
        to: "write-code".into(),
    };
    let out = apply(SAMPLE, &edit)?;
    assert_eq!(said(&out), "");
    assert!(out.contains("- id: write-code\n") && out.contains("yes: write-code  # loop back"));
    Ok(())
}

#[test]
fn a_new_id_changes_words_and_nothing_around_them() -> Result<(), Problem> {
    let text = with_steps("  - id: a\n    block: gate.ci\n    # closes a\n  # opens b\n  - id: b\n    block: flow.switch\n    value: a.verdict\n    cases: {a: a, x: done}  # a\n    otherwise: c\n    limits: {rounds: 1, minutes: 1}\n  - id: c\n    block: notify.slack\n    requires:\n      - a  # tests first\n      - b  # then lint\n    channel: a\n    message: a {{a.version}} {{ab.a}}\n") + "done:\n  criteria:\n    - name: a\n      when: a.tests == passed  # a.tests\n";
    let edit = |from: &str, to: &str| Edit::Rename {
        id: from.into(),
        to: to.into(),
    };
    let out = apply(&text, &edit("a", "new"))?;
    let wanted = text
        .replace("id: a\n", "id: new\n")
        .replace("value: a.", "value: new.")
        .replace("{a: a,", "{a: new,")
        .replace("- a  #", "- new  #")
        .replace("{{a.version", "{{new.version")
        .replace("when: a.tests", "when: new.tests");
    assert_eq!(out, wanted);
    let gone = apply(&text, &Edit::Remove { id: "b".into() })?;
    assert!(gone.contains("# closes a") && !gone.contains("# opens b"));
    let moved = apply(
        &text,
        &Edit::Move {
            id: "a".into(),
            to: 1,
        },
    )?;
    assert!(
        moved.contains("gate.ci\n    # closes a\n  - id: c"),
        "{moved}"
    );

    let asks = apply(SAMPLE, &edit("changes-requested", "ask"))?;
    assert_eq!(said(&asks), "");
    assert!(asks.contains("when: changes-requested"));

    let above = with_steps("  - id: a\n    block: gate.ci\n  # b comes from ops\n    # and is slow\n  - id: b\n    block: gate.ci\n    note: \"it {{a.x}} and a.y\"\n");
    let gone = apply(&above, &Edit::Remove { id: "a".into() })?;
    assert!(gone.contains("ops\n    # and is slow\n  - id: b"), "{gone}");
    let quoted = apply(&above, &edit("a", "new"))?;
    assert!(quoted.contains("\"it {{new.x}} and a.y\""), "{quoted}");

    let limits = Edit::Head {
        key: "limits".into(),
        value: Some(Yaml::Map(vec![("rounds".into(), Yaml::Int(2))])),
    };
    let text = SAMPLE.replace("rounds: 3", "rounds: 3  # enough");
    assert!(apply(&text, &limits)?.contains("# enough"));
    Ok(())
}

#[test]
fn a_file_the_canvas_cannot_change_safely_is_left_alone() {
    let flow = "version: 1\nname: x\ntrigger: {type: prompt}\nsteps: [{id: a, block: gate.ci}]\n";
    assert_eq!(said(flow), "");
    let gone = Edit::Remove { id: "a".into() };
    assert!(apply(flow, &gone).is_err());
    assert!(apply("steps: [", &gone).is_err());
}

/// A small generator, so every run tries the same files.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % sides.max(1) as u64) as usize
    }

    fn text(&mut self) -> String {
        const WORDS: [&str; 14] = [
            "ship", "it's", "# no", "a: b", "\"q\"", "é✓", "[x]", "{y}", "true", "12", "c:\\d",
            ",", "- z", "'",
        ];
        let count = 1 + self.roll(3);
        let words: Vec<&str> = (0..count).map(|_| WORDS[self.roll(WORDS.len())]).collect();
        words.join(" ")
    }

    fn value(&mut self) -> Yaml {
        match self.roll(5) {
            0 => Yaml::Int(self.roll(90) as i64),
            1 => Yaml::Bool(self.roll(2) == 0),
            2 => Yaml::Seq((0..=self.roll(3)).map(|_| Yaml::Str(self.text())).collect()),
            3 => Yaml::Map(vec![(self.text(), Yaml::Str(self.text()))]),
            _ => Yaml::Str(self.text()),
        }
    }

    fn step(&mut self, id: String) -> Step {
        let keys = ["title", "note", "agent"];
        let count = self.roll(4);
        Step {
            id,
            block: "agent.coding".into(),
            fields: keys[..count]
                .iter()
                .map(|key| (key.to_string(), self.value()))
                .collect(),
            at: None,
        }
    }

    /// Comments and empty lines wherever a person could put them.
    fn scribbled(&mut self, text: &str) -> String {
        let mut out = String::new();
        for (index, line) in text.lines().enumerate() {
            match self.roll(6) {
                0 => {
                    let deep = " ".repeat(2 + 2 * self.roll(2));
                    out.push_str(&format!("{deep}# above {index}, isn't it\n"));
                }
                1 => out.push('\n'),
                _ => {}
            }
            out.push_str(line);
            if self.roll(4) == 0 {
                out.push_str(&format!("  # beside {index}"));
            }
            out.push('\n');
        }
        out
    }
}

fn comments(text: &str) -> Vec<&str> {
    let mut found: Vec<&str> = text
        .lines()
        .filter_map(|line| {
            line.find("# above")
                .or(line.find("# beside"))
                .map(|at| &line[at..])
        })
        .collect();
    found.sort_unstable();
    found
}

#[test]
fn any_line_survives_the_file_and_any_edit_survives_its_undoing() {
    let mut dice = Dice(0x5150_1986);
    for round in 0..400 {
        let steps = 1 + dice.roll(5);
        let line = Line {
            head: vec![
                ("version".into(), Yaml::Int(1)),
                ("name".into(), Yaml::Str(dice.text())),
                ("done".into(), dice.value()),
            ],
            steps: (0..steps)
                .map(|index| dice.step(format!("s{index}")))
                .collect(),
        };
        let written = write(&line);
        assert_eq!(
            parse(&written).as_ref(),
            Ok(&line),
            "round {round}\n{written}"
        );
        let text = dice.scribbled(&written);
        assert_eq!(parse(&text).as_ref(), Ok(&line), "round {round}\n{text}");

        let id = format!("s{}", dice.roll(steps));
        let new = dice.step("new".into());
        let at = dice.roll(steps + 1);
        let added = apply(&text, &Edit::Add { at, step: new });
        let back = added.and_then(|text| apply(&text, &Edit::Remove { id: "new".into() }));
        assert_eq!(back.as_ref(), Ok(&text), "round {round}");

        let to = dice.roll(steps);
        let moved = apply(&text, &Edit::Move { id: id.clone(), to });
        assert_eq!(
            moved.as_deref().map(comments),
            Ok(comments(&text)),
            "round {round}"
        );

        let value = Some(dice.value());
        let key = "instructions".to_string();
        let set = |value| Edit::Set {
            id: id.clone(),
            key: key.clone(),
            value,
        };
        let there = apply(&text, &set(value));
        let back = there.and_then(|text| apply(&text, &set(None)));
        assert_eq!(back.as_ref(), Ok(&text), "round {round}");
    }
}

#[test]
fn the_published_schema_is_the_one_the_blocks_give() {
    let published = include_str!("../../../../../schemas/spiral.factory.v1.json");
    assert!(
        published == text(),
        "Run `spiral factory line schema > schemas/spiral.factory.v1.json`."
    );
}

/// Enough of JSON Schema to hold the published one against the checks.
fn fits(rule: &Value, value: &Value, root: &Value) -> bool {
    let Some(rules) = rule.as_object() else {
        return false;
    };
    rules.iter().all(|(key, rule)| match key.as_str() {
        "$ref" => {
            let name = rule.as_str().unwrap_or("").trim_start_matches("#/$defs/");
            fits(&root["$defs"][name], value, root)
        }
        "const" => rule == value,
        "enum" => rule.as_array().is_some_and(|words| words.contains(value)),
        "type" => match rule.as_str() {
            Some("object") => value.is_object(),
            Some("array") => value.is_array(),
            Some("string") => value.is_string(),
            Some("integer") => value.is_i64() || value.is_u64(),
            _ => false,
        },
        "pattern" => value.as_str().is_some_and(|text| match rule.as_str() {
            Some(NAME) => is_name(text),
            Some(SCOPE) => text.strip_prefix("scope:").is_some_and(is_name),
            Some(RECORDED) => super::evidence::recorded(text).is_some(),
            Some(SPAN) => super::check::span_seconds(text).is_some(),
            Some(TEMPLATE) => text == "own" || text.strip_prefix("shared/").is_some_and(is_name),
            _ => false,
        }),
        "minLength" => value.as_str().is_none_or(|text| !text.is_empty()),
        "minimum" => value.as_i64() >= rule.as_i64(),
        "maximum" => value.as_i64() <= rule.as_i64(),
        "minItems" => value
            .as_array()
            .is_none_or(|items| items.len() as u64 >= rule.as_u64().unwrap_or(0)),
        "not" => !fits(rule, value, root),
        "minProperties" => value.as_object().is_none_or(|items| !items.is_empty()),
        "uniqueItems" => value.as_array().is_none_or(|items| {
            (1..items.len()).all(|index| !items[..index].contains(&items[index]))
        }),
        "items" => value
            .as_array()
            .is_none_or(|items| items.iter().all(|item| fits(rule, item, root))),
        "required" => rule
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .all(|name| value.get(name).is_some()),
        "properties" => value
            .as_object()
            .into_iter()
            .flatten()
            .all(|(name, value)| rule.get(name).is_none_or(|rule| fits(rule, value, root))),
        "additionalProperties" => value
            .as_object()
            .into_iter()
            .flatten()
            .all(|(name, value)| {
                let known = rules
                    .get("properties")
                    .is_some_and(|known| known.get(name).is_some());
                known || (rule.is_object() && fits(rule, value, root))
            }),
        "anyOf" => rule
            .as_array()
            .is_some_and(|rules| rules.iter().any(|rule| fits(rule, value, root))),
        "oneOf" => rule
            .as_array()
            .is_some_and(|rules| rules.iter().filter(|rule| fits(rule, value, root)).count() == 1),
        "$schema" | "$id" | "$defs" | "title" | "description" => true,
        _ => false,
    })
}

fn json(value: &Yaml) -> Value {
    match value {
        Yaml::Null => Value::Null,
        Yaml::Bool(value) => (*value).into(),
        Yaml::Int(value) => (*value).into(),
        Yaml::Float(value) => (*value).into(),
        Yaml::Str(value) => value.as_str().into(),
        Yaml::Seq(items) => items.iter().map(json).collect(),
        Yaml::Map(entries) => entries
            .iter()
            .map(|(key, value)| (key.clone(), json(value)))
            .collect(),
    }
}

#[test]
fn the_schema_and_the_checks_agree() {
    let schema = schema();
    let accepts = |text: &str| {
        crate::automation_yaml::parse(text).is_ok_and(|value| fits(&schema, &json(&value), &schema))
    };
    assert!(accepts(SAMPLE) && accepts(FRAME));
    let changes = [
        ("version: 1", "version: 2"),
        ("name: standard-ship", "name: Standard Ship"),
        ("shared/standard-ship", "elsewhere"),
        ("type: prompt", "type: telepathy"),
        ("type: prompt", "type: schedule"),
        ("rounds: 3", "rounds: 0"),
        ("rounds: 3", "rounds: 51"),
        ("agent.coding", "agent.magic"),
        ("output: draft-pr", "output: gold"),
        ("[scope:github-pr]", "[hunter2]"),
        ("[scope:github-pr]", "[]"),
        ("agent: claude", "token: abc"),
        ("on: draft-pr", "on: [draft-pr]"),
        ("yes: build", "maybe: build"),
        ("requires: [document]", "requires: [document, document]"),
        ("channel: \"#shipped\"", "channel: 5"),
        ("[tests-green, ", "[vibes-good, "),
        ("done:", "finally:"),
        ("id: build", "id: done"),
        ("[tests-green, ", "[docs-updated, "),
        ("block: gate.mark-ready", "block: flow.wait"),
        ("block: gate.mark-ready", "block: flow.join"),
        (
            "block: gate.mark-ready",
            "block: flow.wait\n    for: 1m\n    event: x",
        ),
    ];
    for (from, to) in changes {
        let text = SAMPLE.replacen(from, to, 1);
        assert_ne!(text, SAMPLE, "{from}");
        assert_ne!(said(&text), "", "the checks took {to}");
        assert!(!accepts(&text), "the schema took {to}");
    }
}

/// A line of `count` conditions, each with a way past the next step.
fn conditions(count: usize) -> String {
    let mut steps = String::new();
    let mut after = String::new();
    for at in 0..count {
        let next = at + 1;
        steps += &format!("  - id: q{at}\n    block: flow.condition\n    when: ci-green\n    yes: s{at}\n    no: q{next}\n{after}  - id: s{at}\n    block: gate.ci\n");
        after = format!("    after: s{at}\n");
    }
    steps + &format!("  - id: q{count}\n    block: gate.ci\n{after}")
}

#[test]
fn a_wait_that_hangs_on_an_early_choice_is_found_behind_many_others() {
    let steps =
        conditions(14) + "  - id: end\n    block: gate.ci\n    after: q14\n    requires: [s0]\n";
    let found = said(&with_steps(&steps));
    assert!(found.contains("`end`") || found.contains("`s0`"), "{found}");
    let fine =
        conditions(14) + "  - id: end\n    block: gate.ci\n    after: q14\n    requires: [q14]\n";
    assert_eq!(said(&with_steps(&fine)), "");
}

#[test]
fn a_switch_with_more_ways_than_bits_still_fails_as_it_should() {
    let mut steps = "  - id: a\n    block: gate.ci\n  - id: pick\n    block: flow.switch\n    value: a.verdict\n    otherwise: done\n    on-error: z\n    cases: {".to_string();
    let cases: Vec<String> = (0..66).map(|at| format!("v{at}: t{at}")).collect();
    steps += &(cases.join(", ") + "}\n");
    for at in 0..66 {
        steps += &format!("  - id: t{at}\n    block: flow.condition\n    when: ci-green\n    yes: done\n    no: done\n");
    }
    steps += "  - id: z\n    block: gate.ci\n    requires: [t65]\n";
    assert!(said(&with_steps(&steps)).contains("when `pick` fails"));
}

#[test]
fn what_a_failure_leads_to_never_waits_for_good() {
    let steps = "  - id: split\n    block: flow.parallel\n    branches: [a, b]\n  - id: a\n    block: gate.ci\n    on-error: tell\n  - id: b\n    block: gate.ci\n  - id: both\n    block: flow.join\n    requires: [a, b]\n    after: b\n  - id: tell\n    block: flow.condition\n    when: ci-green\n    yes: both\n    no: both\n";
    let found = said(&with_steps(steps));
    assert!(found.contains("when `a` fails"), "{found}");
    // Beside the failure the line stops, so its join may stay as it is.
    let aside = steps.replace("yes: both\n    no: both", "yes: done\n    no: done");
    assert_eq!(said(&with_steps(&aside)), "");
}

#[test]
fn a_schedule_is_labelled_in_words_when_they_are_true() -> Result<(), Vec<Problem>> {
    for (cron, label) in [
        ("*/15 * * * *", "Schedule · Every 15 minutes"),
        ("0 9 * * 1-5", "Schedule · 0 9 * * 1-5"),
    ] {
        let text = SAMPLE.replace(
            "type: prompt",
            &format!("type: schedule\n  cron: \"{cron}\""),
        );
        let cards = canvas::canvas(&read(&text)?).cards;
        let modes = cards.first().map(|card| card.modes.clone());
        assert_eq!(
            modes,
            Some(vec![(canvas::Mode::Schedule, label.to_string())])
        );
    }
    Ok(())
}

#[test]
fn the_canvas_has_the_blueprints_cards() -> Result<(), Vec<Problem>> {
    let seen = canvas::canvas(&read(SAMPLE)?);
    let cards: Vec<String> = seen
        .cards
        .iter()
        .map(|card| format!("{} | {} | {}", card.kind, card.title, card.about))
        .collect();
    assert_eq!(
        cards,
        [
            "TRIGGER | Prompt | A prompt starts a run",
            "AGENT | Coding agent | Writes code, opens a draft PR",
            "ARTIFACT | Draft PR | GitHub or GitLab, your choice",
            "AGENT | Review agent | Reviews the draft",
            "◆ FLOW · CONDITION | Changes requested? | Yes loops back. No continues.",
            "GATE | Mark ready | Draft becomes ready for review",
            "AGENT | PR review agent | Final review pass",
            "GATE | Merge | CI green, then merge",
            "AGENT | Documentation agent | Documents everything after merge",
            "ARTIFACT | Release | Versioned release with notes",
            "NOTIFICATION | Slack notification | “Shipped” to the company Slack",
            "✓ DONE · DEFINITION OF DONE | Done when | ",
        ]
    );
    let criteria: Vec<&str> = seen.cards[11]
        .criteria
        .iter()
        .map(|(_, words)| words.as_str())
        .collect();
    assert_eq!(
        criteria,
        [
            "Tests green",
            "Review approved",
            "Docs updated",
            "Release published",
            "Slack notified"
        ]
    );
    // One arrow to each next card, and the way back between the rows.
    for card in 0..11 {
        assert_eq!(seen.next(card).len(), 1, "after card {card}");
    }
    assert_eq!(seen.next(4)[0].name, "No");
    let rows = seen.rows(4);
    assert_eq!(rows.len(), 3);
    assert!(rows[0].above.is_empty() && rows[2].above.is_empty());
    let back = canvas::Track {
        from: 0,
        from_below: true,
        to: Some((1, false)),
        words: "↩ Yes · back to Coding agent".into(),
    };
    assert_eq!(rows[1].above, [back]);
    Ok(())
}

#[test]
fn every_block_dropped_anywhere_leaves_a_line_that_reads() -> Result<(), Problem> {
    let cards = canvas::canvas(&parse(SAMPLE).unwrap_or_default()).cards;
    let mut places: Vec<Option<canvas::Place>> =
        cards.into_iter().map(|card| Some(card.place)).collect();
    places.push(None);
    let mut unsound = Vec::new();
    for shelf in canvas::palette() {
        for (new, title) in shelf.items {
            for place in &places {
                let (text, id) = match canvas::add(SAMPLE, new, place.as_ref()) {
                    Ok(added) => added,
                    // These two are in the sample already.
                    Err(_) if ["Prompt", "Done"].contains(&title) => continue,
                    Err(problem) if problem.message.starts_with("Join waits") => continue,
                    Err(problem) => return Err(problem),
                };
                let problems = said(&text);
                if !problems.is_empty() {
                    unsound.push(format!("{title} on {place:?}: {problems}"));
                }
                // Taking it out again gives the line it was put in.
                if let Some(id) = id {
                    let back = canvas::remove(&text, &id)?;
                    assert_eq!(said(&back), "", "{title} on {place:?} and out again");
                }
            }
        }
    }
    assert_eq!(unsound, Vec::<String>::new());
    Ok(())
}

#[test]
fn a_block_between_a_condition_and_its_way_out_joins_that_way() -> Result<(), Problem> {
    let on = canvas::Place::Step("mark-ready".into());
    let (text, id) = canvas::add(SAMPLE, canvas::New::Block("gate.ci"), Some(&on))?;
    assert_eq!(id.as_deref(), Some("ci"));
    assert!(text.contains("    no: ci\n  - id: ci\n    block: gate.ci\n  - id: mark-ready"));
    assert_eq!(said(&text), "");
    assert_eq!(canvas::remove(&text, "ci")?, SAMPLE);
    // Every line that was there stays, but the one that names the step.
    let kept = SAMPLE
        .lines()
        .filter(|line| text.lines().any(|other| other == *line));
    assert_eq!(kept.count(), SAMPLE.lines().count() - 1);
    Ok(())
}

#[test]
fn a_draft_never_writes_over_what_it_has_not_seen() -> Result<(), Problem> {
    let mut draft = draft::Draft::open(None);
    draft.change(SAMPLE.into());
    assert!(draft.shared() && draft.unsaved());
    draft.add(canvas::New::Block("gate.ci"), None)?;
    assert!(draft.unsaved() && !draft.shared());
    assert_eq!(draft.picked, Some(canvas::Place::Step("ci".into())));
    let mine = draft.text().to_string();
    // Another agent wrote the file in the meantime.
    assert!(!draft.found(Some(SAMPLE.into())), "unsaved work stays");
    assert!(draft.to_write(Some(SAMPLE.into())).is_err());
    assert_eq!(draft.to_write(Some(SAMPLE.into()))?, mine);
    draft.written();
    assert!(!draft.unsaved());
    // Without unsaved work the canvas follows the file.
    assert!(draft.found(Some(SAMPLE.into())));
    assert_eq!((draft.text(), &draft.picked), (SAMPLE, &None));
    Ok(())
}

#[test]
fn a_draft_goes_back_step_by_step() -> Result<(), Problem> {
    let mut draft = draft::Draft::open(Some(SAMPLE.into()));
    draft.add(canvas::New::Block("flow.wait"), None)?;
    let own = draft.text().to_string();
    assert!(draft.remove()?, "the new step is the picked one");
    assert!(draft.undo() && draft.text() == own);
    assert!(draft.undo() && draft.text() == SAMPLE && !draft.undo());
    assert!(draft.redo() && draft.text() == own);
    draft.follow();
    assert!(draft.shared() && draft.go_own() && draft.text() == own);
    // The panel scrolls to the picked card.
    draft.picked = Some(canvas::Place::Step("build".into()));
    let at = draft.picked_line().and_then(|at| own.lines().nth(at));
    assert_eq!(at, Some("  - id: build"));
    // A line keeps one trigger, and gives up the last one added.
    draft.picked = Some(canvas::Place::Trigger);
    assert!(draft.remove().is_err());
    draft.add(canvas::New::Trigger("issue"), None)?;
    draft.picked = Some(canvas::Place::Trigger);
    assert!(draft.remove()? && draft.line().triggers().len() == 1);
    // A text that cannot be read leaves the last good line on the canvas.
    draft.change("steps: [".into());
    assert!(!draft.problems().is_empty() && draft.to_write(None).is_err());
    assert!(draft.line().step("wait").is_some());
    Ok(())
}

/// A small random source: the same steps every time.
fn dice(state: &mut u64, sides: usize) -> usize {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    ((*state >> 33) as usize) % sides
}

#[test]
fn writing_never_leaves_the_text_and_goes_all_the_way_back() {
    use writing::{Key, Move};
    const MOVES: [Move; 12] = [
        Move::Left,
        Move::Right,
        Move::WordLeft,
        Move::WordRight,
        Move::Up(1),
        Move::Down(1),
        Move::Up(9),
        Move::Down(9),
        Move::LineStart,
        Move::LineEnd,
        Move::Start,
        Move::End,
    ];
    let texts = [
        SAMPLE.to_string(),
        SAMPLE.replace('\n', "\r\n"),
        "é\r\n\n  ⚡ñ: x".into(),
        "steps:\r\n  - id: a\r\n    block: gate.ci\r\n".into(),
    ];
    let mut state = 7;
    for start in texts {
        let mut draft = draft::Draft::open(Some(start.clone()));
        for _ in 0..150 {
            let to = MOVES[dice(&mut state, MOVES.len())];
            match dice(&mut state, 8) {
                0 => draft.press(Key::Type(
                    ["a", "é", ": ", "- b\n"][dice(&mut state, 4)].into(),
                )),
                1 => draft.press(Key::Enter),
                2 => draft.press(Key::Indent),
                3 => draft.press(Key::Outdent),
                4 => draft.press(Key::Erase(to)),
                5 => draft.point(dice(&mut state, start.len()), dice(&mut state, 2) == 1),
                6 => draft.take(dice(&mut state, start.len()), dice(&mut state, 2) == 1),
                _ => draft.go(to, dice(&mut state, 2) == 1),
            }
            let caret = draft.caret;
            for at in [caret.at, caret.anchor] {
                assert!(draft.text().is_char_boundary(at));
                assert!(
                    !(draft.text()[..at].ends_with('\r') && draft.text()[at..].starts_with('\n'))
                );
            }
            for line in draft.text().lines() {
                let whole: String = writing::parts(line)
                    .iter()
                    .map(|(part, _)| &line[part.clone()])
                    .collect();
                assert_eq!(whole, line);
            }
        }
        while draft.undo() {}
        assert_eq!(draft.text(), start);
    }
}

#[test]
fn the_editors_keys_do_what_they_do_everywhere() {
    use writing::{Key, Move};
    let mut draft = draft::Draft::open(Some("steps:\n  - id: build\n".into()));
    draft.go(Move::End, false);
    draft.go(Move::Up(1), false);
    draft.go(Move::LineEnd, false);
    draft.press(Key::Enter);
    for letter in "block: gate.ci".chars() {
        draft.press(Key::Type(letter.into()));
    }
    assert_eq!(draft.text(), "steps:\n  - id: build\n  block: gate.ci\n");
    draft.press(Key::Indent);
    draft.go(Move::WordLeft, true);
    assert_eq!(draft.selected(), "ci  ");
    // Letters typed in a row go back as one; the new line is its own step.
    assert!(draft.undo() && draft.undo());
    assert_eq!(draft.text(), "steps:\n  - id: build\n  \n");
    assert!(draft.undo());
    assert_eq!(draft.text(), "steps:\n  - id: build\n");
    draft.select_all();
    draft.press(Key::Indent);
    assert_eq!(draft.text(), "  steps:\n    - id: build\n");
    draft.press(Key::Outdent);
    assert_eq!(draft.text(), "steps:\n  - id: build\n");
    draft.take(15, false);
    assert_eq!(draft.selected(), "build");
    draft.take(15, true);
    assert_eq!(draft.selected(), "  - id: build\n");
}

#[test]
fn a_letter_put_right_can_be_undone() {
    use writing::{Key, Move};
    let mut draft = draft::Draft::open(Some("name: x".into()));
    draft.go(Move::End, false);
    draft.press(Key::Indent);
    let indented = draft.text().to_string();
    for key in [Key::Type("a".into()), Key::Erase(Move::Left)] {
        draft.press(key);
    }
    for letter in ["b", "c", "d"] {
        draft.press(Key::Type(letter.into()));
    }
    assert!(draft.undo());
    assert_eq!(draft.text(), indented);
    assert!(draft.undo());
    assert_eq!(draft.text(), "name: x");
    assert!(!draft.undo());
}

#[test]
fn a_file_from_windows_keeps_its_line_endings() {
    use writing::{Key, Move};
    let text = "steps:\r\n  - id: a\r\n    block: gate.ci\r\n";
    let mut draft = draft::Draft::open(Some(text.into()));
    draft.point(text.len() - 2, false);
    draft.go(Move::Up(1), false);
    draft.press(Key::Type("b".into()));
    assert!(draft.text().contains("- id: ab\r\n"));
    draft.press(Key::Erase(Move::Left));
    draft.press(Key::Type("c\nd\r\n".into()));
    assert!(draft.text().contains("- id: ac\r\nd\r\n\r\n"));
    assert!(draft.undo());
    assert_eq!(draft.text(), text);
    assert!(!draft.undo(), "the letter that was erased left no step");
}

#[test]
fn the_caret_and_the_canvas_point_at_the_same_step() {
    let mut draft = draft::Draft::open(Some(SAMPLE.into()));
    let step = |id: &str| Some(canvas::Place::Step(id.into()));
    let at = |draft: &draft::Draft, words: &str| draft.text().find(words).unwrap_or_default();
    draft.point(at(&draft, "agent: review-agent"), false);
    assert_eq!(draft.picked, step("review-draft"));
    draft.point(0, false);
    assert_eq!(draft.picked, None);
    draft.pick(canvas::Place::Step("merge".into()));
    assert!(draft.text()[draft.caret.at..].starts_with("  - id: merge"));
}

#[test]
fn the_changed_lines_are_the_ones_that_changed() {
    let changed = |old: &str, new: &str| writing::changed(old, new);
    assert_eq!(changed("a\nb\nc", "a\nb\nc"), (vec![], 0));
    assert_eq!(changed("a\nb\nc", "a\nx\nb\ny\nc"), (vec![1, 3], 0));
    assert_eq!(changed("a\nb\nc", "a\nc"), (vec![], 1));
    assert_eq!(changed("a\nb\nc", "a\nB\nc"), (vec![1], 1));
    assert_eq!(changed("", "a\nb"), (vec![0, 1], 0));
}

const AFTERS: &str = "version: 1
name: x
trigger: {type: prompt}
limits: {rounds: 3, minutes: 9}
steps:
";

fn ways(text: &str) -> Result<Vec<String>, Problem> {
    let line = super::check::read(text).map_err(|mut problems| problems.remove(0))?;
    let name = |at: Option<usize>| at.map_or("-", |at| line.steps[at].id.as_str());
    let mut ways: Vec<String> = super::check::edges(&line)
        .iter()
        .map(|edge| {
            let mark = if edge.way == Way::Error { "!" } else { ">" };
            format!("{}{mark}{}", name(edge.from), name(edge.to))
        })
        .collect();
    ways.sort();
    Ok(ways)
}

#[test]
fn removing_what_a_failure_leads_to_makes_no_other_step_do_its_work() -> Result<(), Problem> {
    let text = format!(
        "{AFTERS}  - id: merge\n    block: integration.merge\n    on-error: rescue\n  - id: docs\n    block: agent.docs\n  - id: rescue\n    block: agent.coding\n  - id: announce\n    block: notify.slack\n    channel: c\n    message: m\n"
    );
    let out = canvas::remove(&text, "rescue")?;
    assert_eq!(
        ways(&out)?,
        ["->merge", "announce>-", "docs>announce", "merge>docs"]
    );
    // Beside the line: a step dropped there still stands on the line.
    let place = Place::Step("rescue".into());
    let (out, _) = canvas::add(&text, New::Block("flow.condition"), Some(&place))?;
    assert!(ways(&out)?.contains(&"condition>announce".to_string()));
    // Nor is it what a loop goes back to.
    let (out, _) = canvas::add(&text, New::Block("flow.loop"), None)?;
    assert!(!out.contains("back-to: rescue"));
    // A drop that left the line failing can be taken out again.
    let text = format!(
        "{AFTERS}  - id: s0\n    block: gate.ci\n    undo: s1\n  - id: s1\n    block: gate.ci\n  - id: s2\n    block: gate.ci\n  - id: s3\n    block: flow.join\n    requires: [s0, s1]\n"
    );
    assert!(ways(&text).is_err());
    canvas::remove(&text, "s3")?;
    Ok(())
}

#[test]
fn a_step_that_a_failure_also_leads_to_stays_on_the_line() -> Result<(), Problem> {
    let text = format!(
        "{AFTERS}  - id: build\n    block: agent.coding\n    on-error: announce\n  - id: tests\n    block: gate.ci\n  - id: green\n    block: flow.condition\n    when: ci-green\n    yes: announce\n    no: build\n  - id: announce\n    block: notify.slack\n    channel: c\n    message: m\n"
    );
    let place = Place::Step("announce".into());
    let (out, id) = canvas::add(&text, New::Block("flow.wait"), Some(&place))?;
    let after = ways(&out)?;
    assert!(after.contains(&"green>wait".to_string()));
    assert!(after.contains(&"wait>announce".to_string()));
    let back = canvas::remove(&out, &id.unwrap_or_default())?;
    assert_eq!(ways(&back)?, ways(&text)?);
    Ok(())
}

#[test]
fn a_step_dropped_in_takes_over_what_the_next_one_came_after() -> Result<(), Problem> {
    let text = format!(
        "{AFTERS}  - id: small\n    block: flow.condition\n    when: ci-green\n    yes: release\n    no: docs\n  - id: docs\n    block: agent.docs\n  - id: release\n    block: gate.ci\n    after: docs\n"
    );
    let place = Place::Step("release".into());
    let (out, id) = canvas::add(&text, New::Block("flow.wait"), Some(&place))?;
    let after = ways(&out)?;
    assert!(after.contains(&"docs>wait".to_string()));
    assert!(after.contains(&"wait>release".to_string()));
    let back = canvas::remove(&out, &id.unwrap_or_default())?;
    assert_eq!(ways(&back)?, ways(&text)?);
    Ok(())
}

#[test]
fn a_renamed_step_keeps_the_places_of_its_cards() -> Result<(), Problem> {
    let text = with_steps(
        "  - id: build\n    block: agent.coding\n    output: draft-pr\nlayout:\n  build: [40, 8]\n",
    );
    let place = canvas::Place::Step("build".into());
    let at = |text: &str, place: &canvas::Place| -> Result<_, Problem> {
        let line = parse(text).map_err(|mut all| all.remove(0))?;
        let cards = canvas::canvas(&line).cards;
        Ok(cards
            .into_iter()
            .find(|card| card.place == *place)
            .and_then(|card| card.at))
    };
    let out = canvas::rename(&text, "build", "write")?;
    assert_eq!(
        at(&out, &canvas::Place::Step("write".into()))?,
        at(&text, &place)?
    );
    assert!(out.contains("write: [40, 8]"), "{out}");
    assert!(canvas::rename(&text, "build", "Not A Name").is_err());
    Ok(())
}
