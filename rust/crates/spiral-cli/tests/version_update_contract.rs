//! `spiral --version` and `spiral update --check` (issue #20, ADR-0001
//! D16). The real binary answers `--version` with the crate version when
//! the release build did not stamp `SPIRAL_VERSION`; the `--check` JSON
//! is the [`spiral_cli::update::check`] contract, tested against an
//! in-memory fake so no test touches the network.

use std::process::{Command, Output};

fn run_spiral(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(args)
        .env_remove("SPIRAL_VERSION")
        .output()
        .expect("spiral binary runs")
}

#[test]
fn version_prints_the_crate_version_when_no_build_stamp_was_set() {
    let output = run_spiral(&["--version"]);
    assert!(output.status.success(), "exit 0");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), spiral_cli::update::version_string());
    // without the stamp (how CI builds), the crate version is the answer
    assert_eq!(
        spiral_cli::update::version_string(),
        env!("CARGO_PKG_VERSION")
    );
}

#[test]
fn v_is_the_same_version_answer() {
    let output = run_spiral(&["-V"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), "1.0.0");
}

#[test]
fn unknown_update_flag_is_a_usage_error() {
    let output = run_spiral(&["update", "--latest"]);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn check_prints_current_latest_update_available() {
    use spiral_exec::github::{FakeGitHub, Release};

    let gh = FakeGitHub::new().with_releases(
        spiral_cli::update::UPDATE_REPO,
        vec![Release::new("v0.2.0", "2026-12-11T09:00:00Z", None)],
    );
    let json =
        spiral_cli::update::check(&gh, spiral_cli::update::UPDATE_REPO, "0.1.0").expect("gh reads");
    let keys = json.as_object().expect("a JSON object");
    let names: Vec<&String> = keys.keys().collect();
    assert_eq!(
        names,
        vec!["current", "latest", "update_available"],
        "the contract key order"
    );
    assert_eq!(json["current"], "0.1.0");
    assert_eq!(json["latest"], "0.2.0");
    assert_eq!(json["update_available"], true);
}

#[test]
fn check_with_no_release_says_already_latest() {
    use spiral_exec::github::FakeGitHub;

    let gh = FakeGitHub::new();
    let json = spiral_cli::update::check(&gh, "octo/quiet", "1.2.3").expect("gh reads");
    assert_eq!(json["latest"], "1.2.3");
    assert_eq!(json["update_available"], false);
}
