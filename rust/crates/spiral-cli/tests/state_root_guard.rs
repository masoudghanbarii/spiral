//! `spiral` refuses dev mode on a live root before it takes any lock
//! (issue #5254).

use std::fs;
use std::process::Command;

#[test]
fn dev_on_the_live_root_is_refused_with_the_lock_free_or_held() -> std::io::Result<()> {
    let base = std::env::temp_dir().join(format!("spiral-state-guard-{}", std::process::id()));
    let live = base.join("live");
    fs::create_dir_all(&live)?;
    let run = |held: bool| -> std::io::Result<()> {
        let _lock = held
            .then(|| spiral_store::owner_lock::claim(&live, "serve"))
            .transpose()
            .map_err(std::io::Error::other)?;
        let out = Command::new(env!("CARGO_BIN_EXE_spiral"))
            .args(["serve", "--port", "0"])
            .env("SPIRAL_MODE", "dev")
            .env("SPIRAL_HOME", format!("{}/", live.display()))
            .env("SPIRAL_LIVE_HOME", &live)
            .output()?;
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(1), "{said}");
        assert!(said.contains("refuses the live state root"), "{said}");
        Ok(())
    };
    run(false)?;
    assert_eq!(fs::read_dir(&live)?.count(), 0, "nothing written");
    run(true)?;
    fs::remove_dir_all(&base)
}
