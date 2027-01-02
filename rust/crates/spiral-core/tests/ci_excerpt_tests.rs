use serde_json::Value;
use spiral_core::ci_excerpt::{render, Excerpt, Job, Limits, Scan};

fn job(id: u64, text: &str) -> Job {
    let mut scan = Scan::default();
    for line in text.lines() {
        scan.push(line);
    }
    Job {
        id,
        failed: true,
        scan,
    }
}
fn decode(block: &Excerpt) -> Vec<Value> {
    let v = &block.payload;
    assert_eq!(v.to_string().len(), block.bytes);
    assert_eq!(v["version"], 1);
    v["evidence"].as_array().unwrap().clone()
}
fn rows(s: &str) -> Vec<Value> {
    decode(&render(&[job(1, s)], Limits::default()).unwrap())
}

#[test]
fn go_across_old_read_window() {
    let text = format!(
        "prep\nC:\\cart service\\main.go:7:4: undefined: tax\n{}done",
        "cleanup\n".repeat(150000)
    );
    assert!(text.len() > 1048576);
    let v = rows(&text);
    assert_eq!(v[0]["ecosystem"], "go");
    assert_eq!(v[0]["line"], 2);
    assert_eq!(v[0]["after"], "cleanup");
    assert_eq!(v[0]["before"], "prep");
    assert_eq!(rows("--- FAIL: TestCart (0.05s)")[0]["reason"], "test");
}
#[test]
fn rust_timestamp_color() {
    let v =
        rows("2026-12-29T08:00:00.000Z \x1b[31merror[E0308]\x1b[0m: types\n --> src/lib.rs:12:7");
    assert_eq!(v[0]["ecosystem"], "rust");
    assert_eq!(v[0]["text"], "error[E0308]: types");
}
#[test]
fn vitest_case() {
    assert_eq!(
        rows("   × checkout > retains tax  9ms")[0]["ecosystem"],
        "vitest"
    );
}
#[test]
fn typescript_case() {
    assert_eq!(
        rows("src/cart.ts(7,5): error TS2322: Type mismatch")[0]["ecosystem"],
        "typescript"
    );
}
#[test]
fn plain_tsc_recognizes_module_extensions_and_requires_coordinates() {
    let v = rows(concat!(
        "C:\\app (v2).mts(8,2): error TS2322: mismatch\n",
        "src/bill.cts(1,3): error TS2304: unresolved\n",
        "cart.ts.old(1,3): error TS2304: archive\n",
        "cart.ts(a,5): error TS2322: invalid line\n",
        "cart.ts(7,): error TS2322: invalid column\n",
        "cart.ts: error TS2322: printed",
    ));
    assert_eq!(v.len(), 2);
    assert_eq!(v[0]["line"], 2);
    assert_eq!(v[1]["line"], 1);
}

#[test]
fn tap_console_output_cannot_displace_a_real_failure() {
    let v = rows(concat!(
        "not ok 1 - lost invoice\n",
        "# cart.ts(7,5): error TS2322: printed\n",
        "# cart.ts:7:5 - error TS2322: printed\n",
        "# cart.go:7:5: printed\n",
        "ok 2 - prints example compiler messages\n",
    ));
    assert_eq!(v.len(), 1);
    assert_eq!(v[0]["line"], 1);
}

#[test]
fn pretty_typescript_needs_a_location_and_ignores_passing_titles() {
    let log = concat!(
        "\x1b[96mC:\\my app\\cart.ts\x1b[0m:\x1b[93m1\x1b[0m:7 - \x1b[91merror\x1b[0m TS2322: type mismatch\n",
        "cart.ts:a:2 - error TS2322: invalid location\n",
        "cart.ts:1:2 - error TSx: invalid code\n",
        "# Subtest: parses cart.ts:12:2 - error TS2322: printed\n",
        "ok 1 - parses cart.ts:12:2 - error TS2322: printed\n",
        "✔ parses cart.ts:12:2 - error TS2322: printed",
    );
    let v = rows(log);
    assert_eq!(v.len(), 1);
    assert_eq!(v[0]["line"], 1);
    assert_eq!(v[0]["ecosystem"], "typescript");
}

#[test]
fn pytest_setup_error_requires_a_test_id() {
    let v = rows("ERROR tests/cart.py::test_rate - RuntimeError: unavailable\nERROR printed");
    assert_eq!(v.len(), 1);
    assert_eq!(v[0]["line"], 1);
    assert_eq!(v[0]["ecosystem"], "pytest");
}

#[test]
fn recency_and_exact_duplicates() {
    let current = "FAIL: latest";
    let earlier = (0..200)
        .map(|n| format!("FAIL: old {n}\n"))
        .collect::<String>();
    let text = format!("{current}\n{earlier}{current}\n{current}");
    let v = rows(&text);
    assert_eq!(v[0]["line"], 203);
    assert_eq!(v.iter().filter(|v| v["text"] == current).count(), 1);
    let keep = render(
        &[job(1, &text)],
        Limits {
            job_lines: 1,
            ..Limits::default()
        },
    )
    .unwrap();
    assert_eq!(decode(&keep)[0]["text"], current);
}
#[test]
fn passing_output_does_not_lead() {
    let mut pass = job(9, "FAIL: output sample");
    pass.failed = false;
    let failed = job(
        2,
        "not ok 3 - real\nnormal\nTypeError: printed\npanic: printed\nok 4 - catches bad input",
    );
    let v = decode(&render(&[pass, failed], Limits::default()).unwrap());
    assert_eq!(v.len(), 1);
    assert_eq!(v[0]["line"], 1);
    assert_eq!(v[0]["job"], 2);
}
#[test]
fn frame_survives_hostile_content_and_redaction() {
    let test = format!("FAIL: € \"}}]}} CI1 71 \\n\n{}\n", "Aa7Z".repeat(12));
    let v = rows(&test);
    assert_eq!(v.len(), 1);
    assert!(v[0]["text"].as_str().unwrap().contains("CI1 71"));
    assert_eq!(v[0]["after"], "[REDACTED]");
}
#[test]
fn total_after_combination_and_per_job_limits() {
    let text = "head\nFAIL: subtotal\ncontext\nFAIL: total\nend\n";
    let jobs = [job(3, text), job(2, text), job(1, text)];
    for total in (0..1000).step_by(7) {
        let lim = Limits {
            job_lines: 2,
            job_bytes: 260,
            total_lines: 5,
            total_bytes: total,
        };
        if let Some(block) = render(&jobs, lim) {
            assert!(block.bytes <= total);
            let v = decode(&block);
            let lines = |v: &Value| {
                1 + usize::from(v.get("after").is_some()) + usize::from(v.get("before").is_some())
            };
            assert!(v.iter().map(lines).sum::<usize>() <= 5);
            for id in 1..=3 {
                assert!(
                    v.iter()
                        .filter(|r| r["job"] == id)
                        .map(lines)
                        .sum::<usize>()
                        <= 2
                );
            }
        }
    }
    assert!(render(
        &jobs,
        Limits {
            job_bytes: 1,
            ..Limits::default()
        }
    )
    .is_none());
}
#[test]
fn unicode_and_wide_rows_are_bounded() {
    let v = rows(&format!(
        "{}\nFAIL: {}\nend",
        "a".repeat(2_000_000),
        "ç€".repeat(800)
    ));
    assert_eq!(v[0]["line"], 2);
    assert!(v[0]["text"].as_str().unwrap().len() <= 320);
    assert!(v[0].get("before").is_none());
}

#[test]
fn generic_job_exit_must_not_push_out_a_compiler_diagnostic() {
    let mut text = "src/main.go:7:1: undefined: subtotal\n".to_string();
    for n in 1..=20 {
        text.push_str(&format!("##[error]Process completed with exit code {n}.\n"));
    }
    let block = render(
        &[job(1, &text)],
        Limits {
            job_lines: 1,
            ..Limits::default()
        },
    )
    .unwrap();
    assert_eq!(decode(&block)[0]["line"], 1);
}
#[test]
fn go_in_a_test_title_cannot_override_the_real_test_marker() {
    let v = rows("not ok 3 - parses main.go:1:2: fixture");
    assert_eq!(v[0]["ecosystem"], "tap");
}
#[test]
fn generic_job_errors_are_kept_as_a_fallback() {
    let v = rows("setup\n##[error]The job has exceeded the time limit");
    assert_eq!(v[0]["ecosystem"], "ci");
}
#[test]
fn adjacent_failures_share_context_only_once() {
    let v = rows("FAIL: first\nrelated message\nFAIL: second");
    assert_eq!(
        v.iter()
            .flat_map(|r| [&r["before"], &r["after"]])
            .filter(|s| **s == "related message")
            .count(),
        1
    );
}
#[test]
fn only_a_confirmed_failed_test_promotes_a_rust_panic() {
    let text="test cart::tax ... FAILED\ncleanup\nthread 'cart::tax' (1234) panicked at src/lib.rs:1:20:\nexpected tax\nthread 'cart::tax_exempt' panicked at src/lib.rs:2:20:\nnot a failure\ntest cart::tax_exempt ... ok\n";
    let v = rows(text);
    assert_eq!(v.len(), 2);
    assert_eq!(v[0]["line"], 3);
    assert_eq!(v[0]["after"], "expected tax");
    assert_eq!(v[1]["line"], 1);
    assert_eq!(rows(&text.replace(" (1234)", ""))[0]["line"], 3);
    assert!(render(
        &[job(
            1,
            "thread 'passing' panicked at src/a.rs:1:1:\ntest passing ... ok"
        )],
        Limits::default()
    )
    .is_none());
}

#[test]
fn reversed_panic_order_matches_both_failed_tests_by_name() {
    let text = "test invoice ... FAILED\ntest invoice_net ... FAILED\n\n\
        thread 'invoice_net' (22) panicked at net.rs:9:2:\nnet assertion\n\
        thread 'invoice' panicked at gross.rs:5:2:\ngross assertion\n\
        thread 'invoice_old' panicked at sample.rs:7:2:\ntest invoice_old ... ok";
    let v = rows(text);
    assert_eq!(v.len(), 4);
    assert_eq!(v[0]["line"], 6);
    assert_eq!(v[0]["after"], "gross assertion");
    assert_eq!(v[1]["line"], 4);
    assert_eq!(v[1]["after"], "net assertion");
    assert_eq!(v[2]["line"], 2);
    assert_eq!(v[3]["line"], 1);
}

#[test]
fn pytest_failure_survives_a_successful_cleanup() {
    let v =
        rows("TypeError: fixture\nFAILED tests/bill.py::test_total - assert 1 == 2\ncleanup done");
    assert_eq!(v[0]["ecosystem"], "pytest");
    assert_eq!(v[0]["line"], 2);
}

#[test]
fn exact_serialized_boundary_is_repeatable_with_escaped_unicode() {
    let jobs = [job(2, &format!("FAIL: {}", "ç\"\\\t".repeat(60)))];
    let result = render(&jobs, Limits::default()).unwrap();
    let cap = result.bytes;
    let at = |n| {
        render(
            &jobs,
            Limits {
                total_bytes: n,
                ..Limits::default()
            },
        )
    };
    assert!(at(cap - 1).is_none());
    for _ in 0..5 {
        let block = at(cap).unwrap();
        assert_eq!(block.bytes, cap);
        assert_eq!(block.selected_lines, 1);
        assert_eq!(block.payload.to_string(), result.payload.to_string());
    }
    assert!(render(
        &jobs,
        Limits {
            job_bytes: cap - 1,
            ..Limits::default()
        }
    )
    .is_none());
}

fn failures(n: usize, reversed: bool) -> String {
    let mut log = (0..n)
        .map(|i| format!("test t{i} ... FAILED\n"))
        .collect::<String>();
    for k in 0..n {
        let i = if reversed { n - k - 1 } else { k };
        log.push_str(&format!("\n---- t{i} stdout ----\nthread 't{i}' (42) panicked at lib.rs:1:1:\nassertion for t{i}\n"));
    }
    log
}

#[test]
fn panic_details_come_before_redundant_status_lines() {
    for n in [6, 8, 12, 20] {
        let block = render(&[job(1, &failures(n, false))], Limits::default()).unwrap();
        assert_eq!(block.selected_lines, 12);
        let v = decode(&block);
        for (row, i) in v.iter().zip((0..n).rev()) {
            assert_eq!(row["after"], format!("assertion for t{i}"));
        }
        assert_eq!(v.len(), 6);
    }
}

#[test]
fn reverse_order_preserves_all_eight_matches_with_room() {
    let block = render(
        &[job(1, &failures(8, true))],
        Limits {
            job_lines: 16,
            ..Limits::default()
        },
    )
    .unwrap();
    let v = decode(&block);
    assert_eq!(v.iter().filter(|r| r["reason"] == "panic").count(), 8);
    assert_eq!(v[7]["after"], "assertion for t7");
}

#[test]
fn empty_runner_timestamps_never_count_as_neighbors() {
    let log =
        "2027-01-02T00:20:09.9502390Z \n2027-01-02T00:20:10Z FAIL: here\n2027-01-02T00:20:11Z ";
    let block = render(&[job(1, log)], Limits::default()).unwrap();
    assert_eq!(block.selected_lines, 1);
    assert_eq!(decode(&block)[0]["line"], 2);
}

#[test]
fn bom_and_gh_prefix_require_a_real_timestamp_before_stripping_columns() {
    let v=rows("\u{feff}error[E0308]: types\nbuild\tstep\t2027-01-02T00:20:10Z not ok 3 - bad\n# title\tstep\tnot ok 4 - printed");
    assert_eq!(v.len(), 2);
    assert_eq!(v[0]["text"], "not ok 3 - bad");
    assert_eq!(v[1]["text"], "error[E0308]: types");
}

#[test]
fn nocapture_and_should_panic_require_the_exact_failing_name() {
    let v=rows("thread 'ok' panicked at a.rs:1:1:\nexpected\ntest ok - should panic ... ok\nthread 'bad' panicked at b.rs:1:1:\nwrong message\ntest bad - should panic ... FAILED");
    assert_eq!(v[0]["reason"], "panic");
    assert_eq!(v[0]["after"], "wrong message");
    assert_eq!(v.iter().filter(|r| r["reason"] == "panic").count(), 1);
}

#[test]
fn result_failure_keeps_the_error_under_the_matching_stdout_header() {
    let v=rows("test probe ... FAILED\n---- probe stdout ----\nError: \"missing config\"\n---- other stdout ----\nError: \"printed\"");
    assert_eq!(v[0]["text"], "Error: \"missing config\"");
    assert_eq!(
        v.iter()
            .filter(|r| r["text"] == "Error: \"printed\"")
            .count(),
        0
    );
}

#[test]
fn uncoded_errors_format_diffs_and_script_failures_beat_exit_annotations() {
    for s in [
        "error: redundant closure",
        "Diff in C:\\src\\lib.rs:34:",
        "--- FAILED: factory-definition-check",
        "FAILED: lint",
    ] {
        assert_eq!(
            rows(&format!(
                "{s}\n##[error]Process completed with exit code 1."
            ))[0]["text"],
            s
        );
    }
    assert!(render(
        &[job(
            1,
            "Diff in prose:\n# error: printed\nok 1 - FAILED: example"
        )],
        Limits::default()
    )
    .is_none());
}

#[test]
fn script_summary_is_a_fallback_not_the_root_cause() {
    let text="error: redundant closure\n--- FAILED: cargo clippy\nFAILED: cargo clippy\n##[error]Process completed with exit code 1.";
    let v = rows(text);
    assert_eq!(v[0]["text"], "error: redundant closure");
    assert_eq!(v.len(), 1);
}

#[test]
fn passing_panics_cannot_evict_a_confirmed_failure() {
    let mut text = failures(1, false);
    for n in 0..30 {
        text.push_str(&format!("thread 'expected{n}' panicked at pass.rs:1:2:\nexpected\ntest expected{n} - should panic ... ok\n"));
    }
    assert_eq!(rows(&text)[0]["after"], "assertion for t0");
}

#[test]
fn panic_context_obeys_exact_byte_and_line_limits() {
    let jobs = [job(
        1,
        "test x ... FAILED\nthread 'x' panicked at src/a.rs:1:1:\nwrong \"price\"",
    )];
    for cap in (0..400).step_by(3) {
        if let Some(b) = render(
            &jobs,
            Limits {
                job_bytes: cap,
                total_bytes: cap,
                ..Limits::default()
            },
        ) {
            let v = decode(&b);
            assert!(b.bytes <= cap);
            assert_eq!(
                b.selected_lines,
                v.iter()
                    .map(|r| 1
                        + usize::from(r.get("after").is_some())
                        + usize::from(r.get("before").is_some()))
                    .sum::<usize>()
            );
            assert!(b.selected_lines <= 3);
        }
    }
}

#[test]
fn serial_nocapture_needs_a_matching_trace_and_a_failed_verdict() {
    let v=rows(concat!(
        "test bad - should panic ... \nthread 'bad' (42) panicked at lib.rs:1:1:\nwrong message\nFAILED\n",
        "test probe ... Error: \"missing value\"\nFAILED\n",
        "test expected - should panic ... \nthread 'expected' panicked at lib.rs:2:1:\nexpected\nok\n",
        "test other ... \nthread 'unrelated' panicked at lib.rs:3:1:\nignored\nFAILED\n"
    ));
    assert_eq!(v.len(), 2);
    assert_eq!(v[0]["text"], "test probe ... Error: \"missing value\"");
    assert_eq!(v[1]["after"], "wrong message");
}
