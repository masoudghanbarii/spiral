//! What a failed `spiral serve` start says (issue #5246), run with a quoted
//! `~` in SPIRAL_HOME (issue #5223).

use std::path::Path;
use std::process::{Command, Output};

type Outcome = Result<(), Box<dyn std::error::Error>>;

fn serve(dir: &Path, args: &[&str]) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .arg("serve")
        .args(args)
        .current_dir(dir)
        .env("HOME", dir.join("user"))
        .env("SPIRAL_HOME", "~/data")
        .env_remove("AGENT_DASHBOARD_PORT")
        .env_remove("AGENT_DASHBOARD_BIND")
        .output()
}

#[test]
fn a_failed_start_says_one_plain_line_and_uses_the_expanded_home() -> Outcome {
    let dir = std::env::temp_dir().join(format!("spiral-5246-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    for (args, code) in [(["--port", "70000"], 1), (["--bind", "0.0.0.0"], 2)] {
        let out = serve(&dir, &args)?;
        let said = String::from_utf8(out.stderr)?;
        assert_eq!(out.status.code(), Some(code), "{said}");
        assert_eq!(said.lines().count(), 1, "{said}");
        assert!(said.starts_with("spiral serve: "), "{said}");
        for internal in ["Error", "Errno", "ForeignBind", "panicked", " at "] {
            assert!(!said.contains(internal), "{internal}: {said}");
        }
    }
    assert!(dir.join("user/data").is_dir());
    assert!(!dir.join("~").exists());
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}
