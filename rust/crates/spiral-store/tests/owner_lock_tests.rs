//! The data-folder owner lock (issue #5304).

use spiral_store::owner_lock::claim;
use std::path::PathBuf;

fn home(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("spiral-owner-lock-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn a_live_owner_keeps_its_role_and_no_other() -> Result<(), String> {
    let home = home("live");
    let first = claim(&home, "serve")?;
    let why = claim(&home, "serve").err().unwrap_or_default();
    let pid = format!("(process {})", std::process::id());
    assert!(
        why.contains("already works for") && why.contains(&pid),
        "{why}"
    );
    let _run = claim(&home, "run")?;
    drop(first);
    let _next = claim(&home, "serve")?;
    Ok(())
}

#[test]
fn a_record_left_by_a_dead_owner_does_not_block() -> std::io::Result<()> {
    let home = home("dead");
    std::fs::create_dir_all(&home)?;
    let file = home.join("owner-run.lock");
    std::fs::write(&file, "4294967295\n")?;
    let held = claim(&home, "run");
    assert!(held.is_ok(), "{held:?}");
    assert_eq!(
        std::fs::read_to_string(&file)?.trim(),
        std::process::id().to_string()
    );
    Ok(())
}

#[test]
fn a_folder_that_cannot_be_locked_is_refused() -> std::io::Result<()> {
    let home = home("unknown");
    std::fs::create_dir_all(home.join("owner-intake.lock"))?;
    let why = claim(&home, "intake").err().unwrap_or_default();
    assert!(why.starts_with("cannot lock"), "{why}");
    Ok(())
}
