//! `spiral factory line` end to end (issue #3995).

use std::process::{Command, Output};

fn line(args: &[&str]) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["factory", "line"])
        .args(args)
        .output()
}

#[test]
fn a_file_is_checked_and_the_schema_printed() -> std::io::Result<()> {
    let sample = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../spiral-core/src/factory_line/samples/standard-ship.yaml"
    );
    let good = line(&["check", "--file", sample])?;
    assert_eq!(good.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&good.stdout).contains("\"changes-requested\""));

    let home = tempfile::tempdir()?;
    let broken = home.path().join("spiral.factory.yaml");
    std::fs::write(
        &broken,
        "version: 1\nname: x\nsteps:\n  - id: a\n    block: b\n",
    )?;
    let bad = line(&["check", "--file", &broken.to_string_lossy()])?;
    assert_eq!(bad.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad.stdout).contains("line 4: There is no block `b`."));

    let missing = line(&["check", "--file", "nowhere.yaml"])?;
    assert_eq!(missing.status.code(), Some(2));
    let schema = line(&["schema"])?;
    let published = include_str!("../../../../schemas/spiral.factory.v1.json");
    assert_eq!(String::from_utf8_lossy(&schema.stdout), published);
    Ok(())
}
