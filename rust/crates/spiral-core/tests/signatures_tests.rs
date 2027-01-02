//! `spiral_core::signatures` (ADR-0001 D8, issue #37): the failure
//! signature and its stability across numbers, hashes and paths, the
//! count-and-order of the top table, the candidate selection under the
//! `[improve]` keys, the proposal's validation and body, the rendered
//! analysis prompt, the `analysis_run` span, the throttle and the
//! window.

use serde_json::{json, Map, Value};
use spiral_core::factory::Improve;
use spiral_core::signatures::{
    analysis_due, analysis_run_span, candidates, marker_hash, normalize, proposal_issue_body,
    render_analysis_prompt, signature, signature_hash, top_signatures, validate_proposal,
    window_spans, AnalysisCounts, Proposal, SignatureCount,
};
use spiral_core::span::{span_id, Span, Stage};

/// One span at `2026-12-10T09:00:00Z` with the given failure attributes.
fn span(stage: Stage, kind: &str, item: Option<&str>, attrs: &[(&str, &str)]) -> Span {
    span_at(stage, kind, item, "2026-12-10T09:00:00Z", attrs)
}

/// The span builder, with the timestamp a parameter: the tests that
/// exercise the window and the throttle spread their spans over time.
fn span_at(stage: Stage, kind: &str, item: Option<&str>, ts: &str, attrs: &[(&str, &str)]) -> Span {
    let seed = format!("{kind}:{stage:?}:{}:{ts}", item.unwrap_or("fleet"));
    let mut map = Map::new();
    for (key, value) in attrs {
        map.insert((*key).to_string(), json!(value));
    }
    Span::new(
        span_id("spiral", &seed),
        ts.to_string(),
        item.map(|ref_| ref_.parse().expect("a valid item ref")),
        None,
        stage,
        kind,
        "spiral",
        "fac0",
        map,
    )
}

/// A proposal of one target, the fix kinds and criteria the factory's
/// rules accept.
fn proposal(target_repo: &str, fix_kind: &str, paths: &[&str]) -> Proposal {
    Proposal {
        title: "Stop the CI flake".to_string(),
        hypothesis: "the check races the upload".to_string(),
        fix_kind: fix_kind.to_string(),
        target_repo: target_repo.to_string(),
        paths: paths.iter().map(|path| path.to_string()).collect(),
        proposed_change: "add the missing wait".to_string(),
        acceptance_criteria: vec!["the check passes twice in a row".to_string()],
    }
}

#[test]
fn only_failure_spans_sign() {
    for s in [
        // `run_finished` needs a non-`success` status; a missing status
        // is a finished run, not a failure.
        span(
            Stage::Run,
            "run_finished",
            Some("octo/sp#1"),
            &[("status", "success")],
        ),
        span(Stage::Run, "run_finished", Some("octo/sp#1"), &[]),
        // `ci_completed` only carries a failure conclusion.
        span(
            Stage::Verify,
            "ci_completed",
            Some("octo/sp#2"),
            &[("conclusion", "success")],
        ),
        span(Stage::Verify, "ci_completed", Some("octo/sp#2"), &[]),
        // `verdict` only fails on `fail` and `error`.
        span(
            Stage::Verify,
            "verdict",
            Some("octo/sp#3"),
            &[("overall", "pass")],
        ),
        // The healthy and neutral kinds never sign.
        span(Stage::Verify, "pr_opened", Some("octo/sp#1"), &[]),
        span(Stage::Merge, "pr_merged", Some("octo/sp#1"), &[]),
        span(Stage::Deploy, "deploy_healthy", None, &[]),
    ] {
        assert_eq!(signature(&s), None, "kind {}", s.kind);
    }
}

#[test]
fn every_failure_kind_carries_its_signature() {
    assert_eq!(
        signature(&span(
            Stage::Run,
            "run_finished",
            Some("octo/sp#1"),
            &[("status", "failure")]
        ))
        .as_deref(),
        Some("run/run_finished/failure")
    );
    assert_eq!(
        signature(&span(
            Stage::Verify,
            "ci_completed",
            Some("octo/sp#2"),
            &[("conclusion", "failure")]
        ))
        .as_deref(),
        Some("verify/ci_completed/"),
        "`conclusion` is not a detail attribute: a bare CI failure signs empty"
    );
    assert_eq!(
        signature(&span(
            Stage::Verify,
            "verdict",
            Some("octo/sp#3"),
            &[("overall", "error")]
        ))
        .as_deref(),
        Some("verify/verdict/")
    );
    assert_eq!(
        signature(&span(
            Stage::Verify,
            "verdict",
            Some("octo/sp#3"),
            &[("overall", "fail"), ("note", "criterion 2: no evidence")]
        ))
        .as_deref(),
        Some("verify/verdict/criterion N: no evidence")
    );
    assert_eq!(
        signature(&span(
            Stage::Verify,
            "action_failed",
            None,
            &[("error", "gh exited 1")]
        ))
        .as_deref(),
        Some("verify/action_failed/gh exited N")
    );
    assert_eq!(
        signature(&span(
            Stage::Verify,
            "parked",
            Some("octo/sp#4"),
            &[("note", "verifier down")]
        ))
        .as_deref(),
        Some("verify/parked/verifier down")
    );
    assert_eq!(
        signature(&span(
            Stage::Release,
            "rolled_back",
            None,
            &[("reason", "probe red")]
        ))
        .as_deref(),
        Some("release/rolled_back/probe red")
    );
    assert_eq!(
        signature(&span(
            Stage::Run,
            "escaped_defect",
            Some("octo/sp#5"),
            &[("note", "revert landed")]
        ))
        .as_deref(),
        Some("run/escaped_defect/revert landed")
    );
    // The empty-run gate's verdict (issue #177): a build-stage fact
    // whose `note` is the detail - the worktree's no-commits read is
    // the same failure whatever the item or run number.
    assert_eq!(
        signature(&span(
            Stage::Build,
            "empty_run",
            Some("octo/sp#6"),
            &[
                ("reason", "empty-run"),
                ("note", "the agent exited 0 but produced no commits")
            ]
        ))
        .as_deref(),
        Some("build/empty_run/the agent exited N but produced no commits")
    );
    assert_eq!(
        signature(&span(
            Stage::Build,
            "empty_run",
            Some("octo/sp#9"),
            &[("reason", "empty-run")]
        ))
        .as_deref(),
        Some("build/empty_run/empty-run"),
        "a bare gate marker signs with its reason alone"
    );
    // The anti-churn gate's verdict (issue #180): a build-stage fact
    // whose detail is the class's reason - the rejection reads the
    // same whatever the item or run number.
    assert_eq!(
        signature(&span(
            Stage::Build,
            "anti_churn",
            Some("octo/sp#7"),
            &[
                ("reason", "anti-churn"),
                ("class", "coverage-padding"),
                (
                    "note",
                    "the diff weakens the tests: assertions deleted, or test bodies with none"
                )
            ]
        ))
        .as_deref(),
        Some(
            "build/anti_churn/the diff weakens the tests: assertions deleted, or test bodies with none"
        )
    );
    assert_eq!(
        signature(&span(
            Stage::Build,
            "anti_churn",
            Some("octo/sp#8"),
            &[("reason", "anti-churn")]
        ))
        .as_deref(),
        Some("build/anti_churn/anti-churn"),
        "a bare gate marker signs with its reason alone"
    );
}

#[test]
fn the_detail_takes_the_first_existing_attribute() {
    let s = span(
        Stage::Verify,
        "action_failed",
        None,
        &[
            ("status", "from status"),
            ("error", "from error"),
            ("note", "from note"),
        ],
    );
    assert_eq!(
        signature(&s).as_deref(),
        Some("verify/action_failed/from error")
    );
    let s = span(
        Stage::Verify,
        "action_failed",
        None,
        &[("note", "from note"), ("reason", "from reason")],
    );
    assert_eq!(
        signature(&s).as_deref(),
        Some("verify/action_failed/from note")
    );
    let s = span(
        Stage::Verify,
        "action_failed",
        None,
        &[("reason", "from reason")],
    );
    assert_eq!(
        signature(&s).as_deref(),
        Some("verify/action_failed/from reason")
    );
    // No failure attribute at all: an empty detail.
    let s = span(Stage::Verify, "action_failed", None, &[]);
    assert_eq!(signature(&s).as_deref(), Some("verify/action_failed/"));
}

#[test]
fn numbers_hashes_and_paths_normalise_away() {
    // Numbers.
    assert_eq!(
        signature(&span(
            Stage::Verify,
            "action_failed",
            None,
            &[("error", "timed out after 30s")]
        )),
        signature(&span(
            Stage::Verify,
            "action_failed",
            None,
            &[("error", "timed out after 12s")]
        ))
    );
    // Hashes: a run of 8 or more hex characters.
    assert_eq!(
        signature(&span(
            Stage::Verify,
            "action_failed",
            None,
            &[("error", "wrong head deadbeefdeadbeef")]
        )),
        signature(&span(
            Stage::Verify,
            "action_failed",
            None,
            &[("error", "wrong head cafebabe00000000")]
        ))
    );
    // Paths: any token with a `/`.
    assert_eq!(
        signature(&span(
            Stage::Verify,
            "action_failed",
            None,
            &[("error", "missing rust/crates/x.rs:12")]
        )),
        signature(&span(
            Stage::Verify,
            "action_failed",
            None,
            &[("error", "missing factory/prompts/y.md")]
        ))
    );
    // Whitespace collapses.
    assert_eq!(
        normalize("  a   b\tc\n\nd "),
        normalize("a b c d"),
        "runs of whitespace collapse to one space"
    );
    // A 7-hex run is not one: its digit groups normalise singly, an
    // 8-hex run is one hash, a 10-hex run too.
    assert_eq!(normalize("0a1b2c3"), "NaNbNcN");
    assert_eq!(normalize("0a1b2c3d"), "H");
    assert_eq!(normalize("deadbeef 00000000ff"), "H H");
    // Case folds first.
    assert_eq!(normalize("DEADBEEFCAFE1234"), "H");
    // Mixed: the digits collapse to one run each.
    assert_eq!(
        normalize("try 12 of 345 with 6789abcd1234"),
        "try N of N with H"
    );
    // The 120-character cut: 200 characters in, 120 out.
    let long: String = "word ".repeat(50);
    assert_eq!(normalize(&long).chars().count(), 120);
}

/// The FNV-1a 64-bit test vectors (the offset basis of the empty
/// string; the classic `foobar` one).
#[test]
fn signature_hash_is_fnv1a_64() {
    assert_eq!(signature_hash(""), "cbf29ce484222325");
    assert_eq!(signature_hash("foobar"), "85944171f73967e8");
    assert_eq!(
        signature_hash("verify/parked/verifier down").len(),
        16,
        "16 hex characters"
    );
    assert_ne!(signature_hash("a/b/c"), signature_hash("a/b/d"));
}

#[test]
fn top_signatures_counts_orders_and_keeps_samples() {
    let mut spans = Vec::new();
    // `recurring` twice across two items, `one-off` once, then 5 more
    // `recurring` spans late: 7 recurring total, the five newest its
    // samples.
    spans.push(span(
        Stage::Verify,
        "parked",
        Some("octo/sp#1"),
        &[("note", "recurring")],
    ));
    spans.push(span(
        Stage::Verify,
        "parked",
        Some("octo/sp#2"),
        &[("note", "recurring")],
    ));
    spans.push(span(
        Stage::Verify,
        "parked",
        Some("octo/sp#3"),
        &[("note", "one-off")],
    ));
    for n in 0..5 {
        spans.push(span_at(
            Stage::Verify,
            "parked",
            Some("octo/sp#9"),
            &format!("2026-12-1{:o}:0{n}:00Z", 1 + n / 10),
            &[("note", "recurring")],
        ));
    }
    let top = top_signatures(&spans, 10);
    assert_eq!(top.len(), 2, "two distinct signatures");
    assert_eq!(top[0].count, 7, "recurring, count first");
    assert_eq!(
        top[0].items,
        vec!["octo/sp#1", "octo/sp#2", "octo/sp#9"],
        "sorted items"
    );
    assert_eq!(top[0].sample_ids.len(), 5, "at most five samples");
    assert_eq!(top[1].count, 1);
    assert_eq!(top[1].signature, "verify/parked/one-off");
    // The samples are the newest five ids, in store order.
    assert_eq!(
        top[0].sample_ids[4], spans[7].id,
        "the last span is a sample"
    );
    assert_eq!(top[0].sample_ids[1], spans[4].id, "the first three dropped");
    // The limit truncates; ties break by signature.
    let top = top_signatures(&spans, 1);
    assert_eq!(top.len(), 1);
    assert_eq!(top[0].signature, "verify/parked/recurring");
    // Limit 0 gives none.
    assert!(top_signatures(&spans, 0).is_empty());
}

#[test]
fn candidates_respect_min_count_open_issues_and_max_open() {
    let improve = Improve {
        max_open: 2,
        trial_items: 10,
        min_count: 3,
        window_items: 30,
        every_hours: 24,
        guard_delta: 0.1,
    };
    let entry = |sig: &str, count: u64| -> SignatureCount {
        let hash = signature_hash(sig);
        SignatureCount {
            signature: sig.to_string(),
            hash,
            count,
            items: vec![],
            sample_ids: vec![],
        }
    };
    let top = vec![
        entry("verify/parked/red", 2),
        entry("verify/parked/open", 4),
        entry("verify/parked/full", 3),
        entry("verify/parked/good", 3),
    ];
    // `open` is one an issue is already open for.
    let open = vec![signature_hash("verify/parked/open")];
    let chosen = candidates(&top, &open, &improve);
    // count 2 skipped (min 3), `open` skipped, and then only
    // `max_open - already_open = 1` entries: `full` first.
    assert_eq!(
        chosen
            .iter()
            .map(|c| c.signature.as_str())
            .collect::<Vec<_>>(),
        vec!["verify/parked/full"]
    );
    let chosen = candidates(&top, &[], &improve);
    assert_eq!(
        chosen
            .iter()
            .map(|c| c.signature.as_str())
            .collect::<Vec<_>>(),
        vec!["verify/parked/open", "verify/parked/full"],
        "max_open 2 caps the open-total plus the kept"
    );
}

/// The factory of the validation tests: one target `owner/name`, the
/// frozen paths of the invariants' shape.
fn factory() -> spiral_core::factory::Factory {
    spiral_core::factory::Factory::parse(
        "schema = 1\n\
         trusted_authors = [\"a\"]\n\
         [modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\nimprove = \"shadow\"\nintake = \"off\"\n\
         [promotion]\nafter = 5\n\
         [budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n\
         [models]\nchain = [\"m1\", \"m2\"]\n\
         [release]\nquiet_minutes = 60\n\
         [watch]\nminutes = 10\n\
         [improve]\nmax_open = 3\ntrial_items = 10\nmin_count = 3\nwindow_items = 30\nevery_hours = 24\n\
         [frozen]\npaths = [\".github/workflows/**\", \"factory/invariants.toml\", \"scripts/ci.sh\"]\n\
         [[target]]\nrepo = \"owner/name\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n",
    )
    .expect("the test factory parses")
}

#[test]
fn validate_proposal_rejects_the_violations() {
    let factory = factory();
    assert!(validate_proposal(&proposal("owner/name", "test", &[]), &factory).is_ok());
    // Unknown target.
    assert!(validate_proposal(&proposal("someone/else", "test", &[]), &factory).is_err());
    // Bad fix kind.
    assert!(validate_proposal(&proposal("owner/name", "refactor", &[]), &factory).is_err());
    assert!(validate_proposal(&proposal("owner/name", "", &[]), &factory).is_err());
    // No criterion.
    let mut no_criteria = proposal("owner/name", "test", &[]);
    no_criteria.acceptance_criteria.clear();
    assert!(validate_proposal(&no_criteria, &factory).is_err());
    // Frozen paths, one glob and one literal.
    assert!(validate_proposal(
        &proposal("owner/name", "test", &[".github/workflows/ci.yml"]),
        &factory
    )
    .is_err());
    assert!(validate_proposal(
        &proposal(
            "owner/name",
            "test",
            &["docs/guide.md", "factory/invariants.toml"]
        ),
        &factory
    )
    .is_err());
    // However it is spelled, a frozen file is the same file.
    for spelled in [
        "./factory/invariants.toml",
        "factory//invariants.toml",
        "/factory/invariants.toml",
        "docs/../factory/invariants.toml",
        "./.github/workflows/ci.yml",
        "Factory/Invariants.toml",
        ".GitHub/workflows/ci.yml",
        "spiral/factory/invariants.toml",
        "a/scripts/ci.sh",
        "/Users/x/spiral/scripts/ci.sh",
        "../spiral/scripts/ci.sh",
        " scripts/ci.sh ",
        "`scripts/ci.sh`",
        "factory\\invariants.toml",
        "scripts/ci.sh:12",
        "scripts/ci.sh:12-20",
        "scripts/ci.sh#L12",
        "\"scripts/ci.sh\"",
        "scripts/ci.sh (edit)",
        "scripts/*.sh",
        "factory/",
        ".github",
    ] {
        let tried = proposal("owner/name", "test", &[spelled]);
        assert!(validate_proposal(&tried, &factory).is_err(), "{spelled}");
        assert_eq!(
            spiral_core::signatures::frozen_path(&tried, &factory),
            Some(spelled)
        );
    }
    for free in ["scripts/ci.sh.md", "docs/factory/notes.md"] {
        let tried = proposal("owner/name", "tool", &[free]);
        assert!(validate_proposal(&tried, &factory).is_ok(), "{free}");
    }
    // An unfrozen path is fine.
    assert!(validate_proposal(
        &proposal("owner/name", "tool", &["docs/guide.md"]),
        &factory
    )
    .is_ok());
}

#[test]
fn the_issue_body_carries_the_sections_and_the_marker() {
    let improve = Improve {
        max_open: 2,
        trial_items: 10,
        min_count: 3,
        window_items: 30,
        every_hours: 24,
        guard_delta: 0.1,
    };
    let sig = "verify/parked/verifier down";
    let counted = &top_signatures(
        &[
            span(
                Stage::Verify,
                "parked",
                Some("octo/sp#1"),
                &[("note", "verifier down")],
            ),
            span(
                Stage::Verify,
                "parked",
                Some("octo/sp#2"),
                &[("note", "verifier down")],
            ),
            span(
                Stage::Verify,
                "parked",
                Some("octo/sp#3"),
                &[("note", "verifier down")],
            ),
        ],
        10,
    )[0];
    let body = proposal_issue_body(&proposal("owner/name", "test", &[]), counted);
    assert!(body.contains("## Context"), "{body}");
    assert!(body.contains(&format!("`{sig}`")), "{body}");
    assert!(body.contains("octo/sp#1, octo/sp#2, octo/sp#3"), "{body}");
    assert!(
        body.contains("counted") || body.contains("3 occurrence(s)"),
        "{body}"
    );
    assert!(body.contains("## Scope"), "{body}");
    assert!(body.contains("owner/name"), "{body}");
    assert!(body.contains("## Acceptance criteria"), "{body}");
    assert!(
        body.contains("- [ ] the check passes twice in a row"),
        "{body}"
    );
    let last_line = body.lines().last().expect("a body has lines");
    assert_eq!(
        last_line,
        format!("<!-- spiral:signature:{} -->", counted.hash),
        "the marker is the last line"
    );
    assert_eq!(marker_hash(&body).as_deref(), Some(counted.hash.as_str()));
    assert_eq!(counted.count, 3, "the count rides along");
    assert_eq!(
        counted.count, improve.min_count,
        "three is the min_count itself"
    );
    // No marker in a plain body: none.
    assert_eq!(marker_hash("## Context\n\nbody without a marker"), None);
    // A later marker line wins over an earlier one, so a body that
    // quotes one still carries its own last.
    let quoted = format!(
        "quoted: <!-- spiral:signature:{} -->\nreal end",
        counted.hash
    );
    assert_eq!(
        marker_hash(&quoted),
        None,
        "only a trailing marker line is one"
    );
    let two_markers = format!(
        "<!-- spiral:signature:{} -->\nx\n<!-- spiral:signature:{} -->",
        "0123456789abcdef", counted.hash
    );
    assert_eq!(
        marker_hash(&two_markers).as_deref(),
        Some(counted.hash.as_str())
    );
}

#[test]
fn the_prompt_is_rendered_and_the_samples_are_cut() {
    let template = "S: {{signature}}\nC: {{count}}\nJ: {{samples}}\nT: {{targets}}\nU: {{unknown}}";
    let s = span(
        Stage::Verify,
        "parked",
        Some("octo/sp#1"),
        &[("note", "short"), ("long", &"x".repeat(1500))],
    );
    let rendered = render_analysis_prompt(
        template,
        "verify/parked/",
        3,
        std::slice::from_ref(&s),
        &["owner/name".to_string()],
    );
    assert!(rendered.contains("S: verify/parked/"), "{rendered}");
    assert!(rendered.contains("C: 3"), "{rendered}");
    assert!(rendered.contains("T: [\"owner/name\"]"), "{rendered}");
    assert!(rendered.contains("short"), "{rendered}");
    // The template's unknown placeholder stays as it is: only the four
    // the analysis knows are filled.
    assert!(rendered.contains("U: {{unknown}}"), "{rendered}");
    // The long attribute is cut to 1000 characters.
    let samples_start = rendered.find('[').expect("a JSON array");
    assert!(
        rendered[samples_start..].contains(&"x".repeat(1000)),
        "the 1000 first characters stay: {rendered}"
    );
    assert!(
        !rendered.contains(&"x".repeat(1001)),
        "nothing longer than 1000 stays"
    );
    // Sample-less rendering is still valid JSON: an empty array.
    let rendered = render_analysis_prompt(template, "s", 1, &[], &[]);
    assert!(rendered.contains("J: []"), "{rendered}");
    assert!(rendered.contains("T: []"), "{rendered}");
}

#[test]
fn analysis_runs_are_throttled_by_every_hours() {
    // No `analysis_run` span in the history: due.
    let no_run: Vec<Span> = vec![span(Stage::Verify, "parked", Some("octo/sp#1"), &[])];
    assert!(analysis_due(&no_run, "2026-12-10T09:00:00Z", 24));
    // The last run 23 hours ago: not yet due.
    let history: Vec<Span> = vec![analysis_run_span(
        &Default::default(),
        "2026-12-09T11:00:00Z",
        "fac0",
    )];
    assert!(!analysis_due(&history, "2026-12-10T09:00:00Z", 24));
    // Exactly 24 hours later: due again.
    assert!(analysis_due(&history, "2026-12-10T11:00:00Z", 24));
    // The newest of several runs reads - an earlier run does not.
    let two_runs: Vec<Span> = vec![
        analysis_run_span(&Default::default(), "2026-12-05T00:00:00Z", "fac0"),
        analysis_run_span(&Default::default(), "2026-12-10T01:00:00Z", "fac0"),
    ];
    assert!(!analysis_due(&two_runs, "2026-12-10T09:00:00Z", 24));
    assert!(analysis_due(&two_runs, "2026-12-11T01:00:00Z", 24));
    // A broken clock: the throttle never starts a loop that cannot
    // place `now`.
    assert!(!analysis_due(&history, "not a timestamp", 24));
    // A longer throttle window delays the due moment.
    assert!(!analysis_due(&history, "2026-12-10T09:00:00Z", 48));
    assert!(!analysis_due(&two_runs, "2026-12-12T00:00:00Z", 48));
    assert!(analysis_due(&two_runs, "2026-12-12T02:00:00Z", 48));
}

#[test]
fn the_window_is_the_last_items_spans() {
    let items = [
        span_at(
            Stage::Verify,
            "parked",
            Some("octo/sp#1"),
            "2026-12-08T09:00:00Z",
            &[("note", "a")],
        ),
        span_at(
            Stage::Verify,
            "parked",
            Some("octo/sp#1"),
            "2026-12-08T10:00:00Z",
            &[("note", "a")],
        ),
        span_at(
            Stage::Verify,
            "parked",
            Some("octo/sp#2"),
            "2026-12-09T09:00:00Z",
            &[("note", "b")],
        ),
        span_at(
            Stage::Verify,
            "parked",
            None,
            "2026-12-09T09:30:00Z",
            &[("note", "fleet")],
        ),
        span_at(
            Stage::Verify,
            "parked",
            Some("octo/sp#3"),
            "2026-12-10T09:00:00Z",
            &[("note", "c")],
        ),
    ];
    // The last two items (by each item's newest ts): #2 and #3, with
    // #1's two and every item-less span left out.
    let window = window_spans(&items, 2);
    assert_eq!(window.len(), 2);
    assert_eq!(
        window[0].item.as_ref().map(ToString::to_string).as_deref(),
        Some("octo/sp#2")
    );
    assert_eq!(
        window[1].item.as_ref().map(ToString::to_string).as_deref(),
        Some("octo/sp#3")
    );
    // The window spans stay in the store order.
    let window = window_spans(&items, 30);
    assert_eq!(
        window.first().map(|span| span.id.as_str()),
        Some(items[0].id.as_str()),
        "all three items, store order"
    );
    assert_eq!(window.len(), 4, "the fleet span never takes part");
    assert_eq!(window_spans(&items, 0).len(), 0, "a window of 0 is empty");
}

#[test]
fn the_analysis_run_span_carries_the_counts() {
    let counts = AnalysisCounts {
        items: 30,
        spans: 120,
        signatures: 9,
        candidates: 2,
        opened: 1,
        shadow: 0,
        failed: 0,
        unusable: 1,
        rejected: 1,
        dry_run: true,
    };
    let span = analysis_run_span(&counts, "2026-12-10T09:00:00Z", "fac0");
    assert_eq!(span.kind, "analysis_run");
    assert_eq!(span.stage, Stage::Improve);
    assert_eq!(span.item, None, "a fleet span, item-less");
    assert_eq!(span.source, "spiral");
    assert_eq!(span.factory, "fac0");
    assert_eq!(span.attrs.get("items"), Some(&Value::from(30usize)));
    assert_eq!(span.attrs.get("signatures"), Some(&Value::from(9usize)));
    assert_eq!(span.attrs.get("candidates"), Some(&Value::from(2usize)));
    assert_eq!(span.attrs.get("opened"), Some(&Value::from(1u64)));
    assert_eq!(span.attrs.get("unusable"), Some(&Value::from(1usize)));
    assert_eq!(span.attrs.get("rejected"), Some(&Value::from(1usize)));
    assert_eq!(span.attrs.get("dry_run"), Some(&Value::from(true)));
    // The id is per-moment stable but the ts readable by the throttle.
    let again = analysis_run_span(&counts, "2026-12-10T09:00:00Z", "fac0");
    assert_eq!(span.id, again.id, "the same moment, the same id");
    assert!(
        span.ts_key().is_some(),
        "the ts reads, or the throttle cannot see it"
    );
}
