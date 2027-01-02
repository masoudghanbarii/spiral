//! Token and item totals read one way (issue #5075): the dashboard's
//! `compactCount` answers what `compact_count` answers, and every total
//! goes through it. The script half is run by node where the machine has it.

use spiral_core::run_log::compact_count;

const EDGES: [(u64, &str); 13] = [
    (0, "0"),
    (999, "999"),
    (1000, "1.0k"),
    (1049, "1.0k"),
    (1050, "1.1k"),
    (1150, "1.2k"),
    (999_949, "999.9k"),
    (999_950, "1.0M"),
    (1_150_000, "1.2M"),
    (999_949_999, "999.9M"),
    (999_950_000, "1.0B"),
    (1_150_000_000, "1.2B"),
    (2_000_000_000_000, "2000.0B"),
];

#[test]
fn counts_round_half_up_at_every_suffix() {
    for (count, said) in EDGES {
        assert_eq!(compact_count(count), said, "{count}");
    }
    assert_eq!(compact_count(u64::MAX), "18446744073.7B");
}

#[test]
fn the_dashboard_says_a_count_as_the_desktop_does() {
    let page = spiral_cli::page::PAGE;
    for total in [
        "compactCount(t.input+t.cached_input)",
        "compactCount(t.output+t.reasoning)",
        "compactCount(c.final_context_fill)",
        "compactCount(c.peak_context_fill)",
        "compactCount(cards.length)+' finished runs",
        "compactCount(d.queue_drops.length)",
        "compactCount(cols[stage].length)",
    ] {
        assert!(page.contains(total), "the page misses {total}");
    }
    let helper = page
        .lines()
        .find(|line| line.starts_with("const compactCount="))
        .unwrap_or_default();
    let counts: Vec<String> = EDGES.iter().map(|(count, _)| count.to_string()).collect();
    let script = format!(
        "{helper}\nprocess.stdout.write([{}].map(compactCount).join(' '))",
        counts.join(",")
    );
    match std::process::Command::new("node")
        .arg("-e")
        .arg(script)
        .output()
    {
        Ok(out) => {
            let said: Vec<&str> = EDGES.iter().map(|(_, said)| *said).collect();
            assert_eq!(String::from_utf8_lossy(&out.stdout), said.join(" "));
        }
        Err(_) => eprintln!("node is not installed: the script check was skipped"),
    }
}
