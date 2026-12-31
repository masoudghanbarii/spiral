//! The forecast and alert payloads over a real store and definition
//! (issues #5008 and #5240).

use std::path::Path;

use spiral_cli::watchouts::{alerts_payload, forecast_payload};

fn define(root: &Path, extra: &str, cap: u64) -> std::io::Result<()> {
    let dir = root.join("factory");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join("factory.toml"),
        format!(
            "schema = 1\ntrusted_authors = [\"a\"]\n[modes]\nverify = \"on\"\nrelease = \"shadow\"\n\
             rollback = \"shadow\"\nimprove = \"off\"\nintake = \"off\"\n[promotion]\nafter = 5\n\
             [budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = {cap}\n\
             [models]\nchain = [\"m\"]\n[release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n\
             [improve]\nmax_open = 3\ntrial_items = 10\n[frozen]\npaths = []\n{extra}"
        ),
    )?;
    std::fs::write(
        dir.join("invariants.toml"),
        "schema = 1\n[ceilings]\nretries_per_item = 5\nrun_minutes = 60\nruns_per_hour = 100\n\
         improve_max_open = 5\n[frozen]\npaths = []\n",
    )
}

#[test]
fn both_read_the_definition_afresh_and_refuse_bad_input() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempfile::tempdir()?;
    let (home, root) = (dir.path().join("home"), dir.path().join("repo"));
    define(&root, "", 10)?;
    let first = forecast_payload(&home, &root, None, 1_000)?;
    assert_eq!(first["allowance"], 10);
    assert_eq!(first["sufficient"], false);
    assert_eq!(
        alerts_payload(&home, &root, 1_000)?["alerts"],
        serde_json::json!([])
    );
    define(&root, "[[alert]]\nname = \"relay\"\n", 7)?;
    assert_eq!(
        forecast_payload(&home, &root, Some("15"), 1_000)?["allowance"],
        7
    );
    let alerts = alerts_payload(&home, &root, 1_000)?;
    assert_eq!(alerts["alerts"][0]["state"], "ok");
    assert_eq!(alerts["alerts"][0]["window_minutes"], 30);
    assert!(forecast_payload(&home, &root, Some("1"), 1_000).is_err());
    // A fleet day that cannot be read is an error, never a quiet rule.
    std::fs::create_dir_all(home.join("traces/_fleet/2026-12-30.jsonl"))?;
    assert!(alerts_payload(&home, &root, 1_000).is_err());
    define(
        &root,
        "[[alert]]\nname = \"r\"\nfire_percent = 10\nclear_percent = 10\n",
        7,
    )?;
    assert!(alerts_payload(&home, &root, 1_000).is_err());
    Ok(())
}
