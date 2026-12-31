//! Dev and live state roots (issue #5254).

use spiral_store::state_root::{check, default_root, mode_of, same_dir, Mode};
use std::path::{Path, PathBuf};

const HOME: &str = "/home/u";

fn live() -> String {
    default_root(Mode::Live, Some(HOME)).display().to_string()
}

fn dev(configured: Option<&str>, live_home: Option<&str>) -> Result<(), String> {
    check(
        Some("dev"),
        configured,
        live_home,
        Some(HOME),
        Path::new("/work"),
    )
}

#[test]
fn dev_refuses_every_spelling_of_a_live_root() {
    let tail = live().replacen(HOME, "~", 1);
    for root in [
        live(),
        format!("{}/", live()),
        format!("{}//./x/..", live()),
        tail.clone(),
        format!("{tail}/"),
    ] {
        assert!(dev(Some(&root), None).is_err(), "{root}");
    }
    assert!(dev(Some("/srv/live"), Some("/srv/live/")).is_err());
    assert!(dev(Some("live"), Some("/work/live")).is_err());
}

#[test]
fn dev_takes_its_own_root_and_live_is_never_checked() -> Result<(), String> {
    dev(None, None)?;
    dev(Some(""), None)?;
    dev(Some("/srv/dev"), Some("/srv/live"))?;
    check(None, Some(&live()), None, Some(HOME), Path::new("/"))?;
    check(
        Some("live"),
        Some(&live()),
        None,
        Some(HOME),
        Path::new("/"),
    )?;
    assert_ne!(default_root(Mode::Dev, Some(HOME)), PathBuf::from(live()));
    assert!(mode_of(Some("Dev ")).is_err(), "a typo is never live");
    Ok(())
}

#[test]
fn a_symlink_to_the_live_root_is_the_live_root() -> std::io::Result<()> {
    let base = std::env::temp_dir().join(format!("spiral-state-root-{}", std::process::id()));
    let (real, link) = (base.join("live"), base.join("link"));
    std::fs::create_dir_all(&real)?;
    std::os::unix::fs::symlink(&real, &link)?;
    let same = same_dir(
        &link.display().to_string(),
        &real.display().to_string(),
        None,
        &base,
    );
    std::fs::remove_dir_all(&base)?;
    assert!(same);
    Ok(())
}
