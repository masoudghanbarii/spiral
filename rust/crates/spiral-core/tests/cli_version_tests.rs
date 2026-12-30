//! spiral_core::cli_version (issue #5060).

use serde_json::json;
use spiral_core::cli_version::*;
use spiral_core::span::ItemRef;
use spiral_core::state::{fold, ItemState};

type Tested = Result<(), Box<dyn std::error::Error>>;

#[test]
fn only_a_positive_refusal_of_the_agents_own_is_read() {
    let error = |message: &str| json!({"type": "error", "error": {"message": message}}).to_string();
    let needs = |text: &str| refusal(text);
    let said = error("This model requires opencode 1.4.0 or newer, you have 1.2.0.");
    assert_eq!(needs(&said).as_deref(), Some("1.4.0"));
    assert_eq!(
        needs("Error: please upgrade opencode to 2.0.1").as_deref(),
        Some("2.0.1")
    );
    for quoted in [
        error("test failed: expected 'this model requires opencode 9.9.9' in output"),
        json!({"type": "tool_use", "output": "requires opencode 9.9.9"}).to_string(),
        json!({"type": "text", "part": {"text": "requires opencode 9.9.9"}}).to_string(),
        "log: requires opencode 9.9.9".to_string(),
        error("the package requires node 20.0.0"),
    ] {
        assert_eq!(needs(&quoted), None, "{quoted}");
    }
}

#[test]
fn versions_compare_by_number() {
    assert_eq!(version_in("opencode v1.10.2\n").as_deref(), Some("1.10.2"));
    assert!(older("1.9.0", "1.10.0"));
    assert!(!older("1.10.0", "1.10.0"));
    assert!(!older("unknown", "1.0.0"));
    // A development build is never parked.
    assert!(!older("0.0.0-main-202601010000", "1.0.0"));
}

#[test]
fn app_and_user_binaries_get_different_guidance() -> Tested {
    let item = ItemRef::parse("o/r#1")?;
    let card_for = |path: &str, home: &str| {
        let cli = CliInfo {
            path: path.into(),
            version: Some("1.0.0".into()),
            ownership: ownership(path, home),
        };
        let need = Need {
            required: "1.2.0",
            declared: Some("1.2.0"),
            cli: Some(&cli),
        };
        card(&[update_span(&item, 1, &need, "2026-01-01T00:00:00Z", "v")])
    };
    let app = card_for("/h/.spiral/bin/opencode", "/h/.spiral").ok_or("card")?;
    let brew =
        card_for("/opt/homebrew/Cellar/opencode/1/bin/opencode", "/h/.spiral").ok_or("card")?;
    assert_eq!(app.ownership, Ownership::App);
    assert_eq!(brew.ownership, Ownership::User);
    assert_ne!(app.steps, brew.steps);
    assert!(brew.steps[0].contains("brew upgrade opencode"));
    assert!(brew.steps.iter().any(|step| step.contains("new session")));
    Ok(())
}

#[test]
fn the_card_parks_the_item_expires_and_leaves_with_the_next_run() -> Tested {
    let item = ItemRef::parse("o/r#1")?;
    let need = Need {
        required: "1.2.0",
        declared: Some("1.2.0"),
        cli: None,
    };
    let span = update_span(&item, 1, &need, "2026-01-01T00:00:00Z", "v");
    let view = fold(std::slice::from_ref(&span));
    assert_eq!(view.state, Some(ItemState::Parked));
    let mut offer = card(std::slice::from_ref(&span)).ok_or("card")?;
    offer.recheck(Some("1.2.0"));
    assert!(!offer.stale);
    offer.recheck(Some("1.3.0"));
    assert!(offer.stale);
    assert_eq!(offer.steps.len(), 1);
    let mut started = span.clone();
    started.kind = "run_started".into();
    assert_eq!(card(&[span, started]), None);
    Ok(())
}

#[test]
fn another_park_ends_the_card_and_its_retry() -> Tested {
    let item = ItemRef::parse("o/r#1")?;
    let need = Need {
        required: "1.2.0",
        declared: None,
        cli: None,
    };
    let span = update_span(&item, 1, &need, "2026-01-01T00:00:00Z", "v");
    let mut parked = span.clone();
    parked.kind = "parked".into();
    let spans = [span, parked];
    assert_eq!(card(&spans), None);
    assert!(!spiral_core::retry::status(&spans).allowed);
    Ok(())
}
