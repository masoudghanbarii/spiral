//! A killed `gh` call and a refused one read differently (issue #4897).
//! One test only: it rewrites `PATH` to stand a fake `gh` in.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use spiral_exec::github::{GhCli, GhError, GitHub};

#[test]
fn a_timeout_is_typed_and_carries_no_stderr_or_arguments() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = std::env::temp_dir().join(format!("spiral-gh-timeout-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let gh = dir.join("gh");
    std::fs::write(
        &gh,
        "#!/bin/sh\necho SENTINEL-STDERR >&2\ncase \"$*\" in *hang*) exec sleep 30;; esac\nexit 1\n",
    )?;
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755))?;
    let path = std::env::var("PATH")?;
    std::env::set_var("PATH", format!("{}:{path}", dir.display()));

    let slow = GhCli::with_timeout(Duration::from_secs(1)).pr("o/hang-SENTINEL-ARG", 1);
    let refused = GhCli::new().pr("o/refused", 1);
    std::fs::remove_dir_all(&dir)?;

    let Err(slow) = slow else {
        return Err("the hanging call succeeded".into());
    };
    assert_eq!(slow, GhError::TimedOut { seconds: 1 });
    assert!(!format!("{slow} {slow:?}").contains("SENTINEL"), "{slow:?}");

    let Err(refused) = refused else {
        return Err("the refused call succeeded".into());
    };
    assert!(matches!(refused, GhError::Failed { .. }), "{refused:?}");
    assert_ne!(slow.to_string(), refused.to_string());
    Ok(())
}
