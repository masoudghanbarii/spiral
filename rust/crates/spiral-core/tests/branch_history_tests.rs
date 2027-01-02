//! The recorded base branch is history (issue #4687): a run that recorded
//! none, or the word `HEAD`, does not show an earlier run's.

use spiral_core::serde_json::{json, Map, Value};
use spiral_core::span::{ItemRef, Span, Stage};
use spiral_core::state::fold;

fn started(run: u64, branch: Option<&str>) -> Result<Span, Box<dyn std::error::Error>> {
    let mut attrs: Map<String, Value> = Map::new();
    if let Some(branch) = branch {
        attrs.insert("base_branch".into(), json!(branch));
    }
    Ok(Span::new(
        format!("run_started:o/r#1:{run}"),
        format!("2026-12-28T00:00:0{run}Z"),
        Some(ItemRef::parse("o/r#1")?),
        Some(run),
        Stage::Run,
        "run_started",
        "test",
        "v1",
        attrs,
    ))
}

#[test]
fn a_run_without_a_branch_does_not_show_an_earlier_ones() -> Result<(), Box<dyn std::error::Error>>
{
    let named = started(1, Some("main"))?;
    let base = |spans: &[Span]| fold(spans).base_branch;
    assert_eq!(base(std::slice::from_ref(&named)).as_deref(), Some("main"));
    assert_eq!(base(&[named.clone(), started(2, None)?]), None);
    assert_eq!(base(&[named, started(2, Some("HEAD"))?]), None);
    Ok(())
}
