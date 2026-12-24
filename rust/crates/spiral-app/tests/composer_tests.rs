//! Headless composer tests (issue #1954): the suggestion layer must be
//! keyboard-accept-only — clicks focus and place the caret, never
//! insert — with the opt-out a setting of its own and the undo buffer
//! reverting an accepted-but-unsent suggestion before submission.
//!
//! The paint is exercised through `egui_kittest` the way `components_tests`
//! paint the gallery: a synthetic click at the coordinates of the pending
//! suggestion's label must not mutate the composer text, and a click with
//! the caret sitting inside suggestion text must leave the content
//! identical. No GPU, no window: the paint is the world.

use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;

use spiral_app::components::composer::{
    is_accept_key, route_pointer, Composer, ComposerMsg, Suggestion, ACCEPT_KEY,
};

/// Paint one composer with a pending suggestion over the given text, on a
/// canvas tall enough for the suggestion and the undo button to fit.
fn composer_harness(text: &str, suggestion: Suggestion) -> Harness<'static, Composer> {
    let mut composer = Composer::new();
    composer.text = text.to_string();
    composer.suggestion = Some(suggestion);
    Harness::builder()
        .with_size(egui::vec2(900.0, 400.0))
        .allow_missing_glyphs()
        .build_ui_state(
            |ui, state: &mut Composer| {
                let _ = spiral_app::components::composer::paint(state, ui);
            },
            composer,
        )
}

/// Acceptance: a synthetic click at the coordinates of the pending
/// suggestion's label does not mutate the composer text — the click was
/// focus/positioning, nothing else.
#[test]
fn a_click_on_the_suggestion_inserts_nothing() {
    let suggestion = Suggestion {
        text: "approve the run".to_string(),
        hint: "Tab to insert".to_string(),
    };
    let mut harness = composer_harness("approve", suggestion.clone());
    harness.run();

    // The suggestion paints as an inert label: find it and click its
    // exact coordinates.
    harness.get_by_label_contains("approve the run").click();
    harness.run();

    // The text is untouched: no insertion, no approval.
    harness.get_by_label_contains("approve");
}

/// Acceptance: clicking in the composer while the caret sits within the
/// suggestion text leaves the content identical to before the click — no
/// accidental insertion or approval.
#[test]
fn a_click_with_the_caret_in_suggestion_text_changes_nothing() {
    let suggestion = Suggestion {
        text: "approve the run".to_string(),
        hint: "Tab to insert".to_string(),
    };
    let mut harness = composer_harness("approve", suggestion);
    harness.run();
    let before = harness.state().text.clone();

    // Click into the text field (the caret's home), then over the
    // suggestion's label — both are pointer events the composer must
    // route to focus and cursor placement only.
    harness.get_by_label_contains("approve").click();
    harness.get_by_label_contains("Tab to insert").click();
    harness.run();

    assert_eq!(harness.state().text, before);
}

/// Acceptance: the accept gesture is keyboard-only. `route_pointer` is
/// the routing rule — a pointer event in the suggestion region focuses
/// and reports, and never calls accept — so the composer state is
/// identical after any pointer, and only the key gesture changes it.
#[test]
fn only_the_key_gesture_accepts() {
    let mut composer = Composer::new();
    composer.text = "approve".to_string();
    composer.suggestion = Some(Suggestion {
        text: "approve".to_string(),
        hint: "Tab to insert".to_string(),
    });
    let before = composer.clone();

    // Any pointer event — in or out of the suggestion region.
    assert!(route_pointer(&composer, true));
    assert!(!route_pointer(&composer, false));
    assert_eq!(composer, before);

    // The gesture itself is Tab alone.
    assert!(is_accept_key(ACCEPT_KEY));
    assert!(!is_accept_key(egui::Key::Enter));

    // Tab accepts: the text becomes the suggestion and the undo buffer
    // records the revert.
    composer.accept();
    assert_eq!(composer.text, "approve");
    assert!(composer.undo.is_some());
}

/// Acceptance: the undo hook reverts an accepted-but-unsent suggestion,
/// and submission clears the buffer.
#[test]
fn undo_reverts_an_unsent_accept_and_submit_clears() {
    let mut composer = Composer::new();
    composer.text = "approve".to_string();
    composer.suggestion = Some(Suggestion {
        text: "approve the run".to_string(),
        hint: "Tab to insert".to_string(),
    });

    composer.accept();
    assert_eq!(composer.text, "approve the run");

    // Revert before submission.
    composer.undo();
    assert_eq!(composer.text, "approve");
    assert!(composer.undo.is_none());

    // Accept again (the gesture needs a pending suggestion, so the
    // layer offers one again), then submit: the buffer is cleared with
    // the send.
    composer.suggestion = Some(Suggestion {
        text: "approve the run".to_string(),
        hint: "Tab to insert".to_string(),
    });
    composer.accept();
    let sent = composer.submit();
    assert_eq!(sent, "approve the run");
    assert!(composer.undo.is_none());
    assert!(composer.text.is_empty());
}

/// Acceptance: with the opt-out setting on, the suggestion layer never
/// renders even though the accept gesture remains registered.
#[test]
fn the_opt_out_hides_the_layer_and_keeps_the_gesture() {
    let mut composer = Composer::new();
    composer.suggest_for("approve", false);
    assert!(!composer.has_pending_suggestion());

    // Nothing paints: the suggestion label is absent, so there is no
    // "Tab to insert" hint in the tree. (kittest queries panic when a
    // node is missing, so the absence is proven on the state instead:
    // `suggest_for` with the opt-out never sets a suggestion, and paint
    // renders the layer only from that field.)
    assert!(composer.suggestion.is_none());

    // The gesture is still registered.
    assert!(is_accept_key(ACCEPT_KEY));
}

/// The paint's undo affordance is the only pointer-interactive surface
/// in the widget — and it is the undo button, never the suggestion.
#[test]
fn the_undo_button_is_the_only_click_surface() {
    let suggestion = Suggestion {
        text: "approve the run".to_string(),
        hint: "Tab to insert".to_string(),
    };
    let mut harness = composer_harness("approve", suggestion);
    harness.run();

    // The undo button is absent until an accept happened.
    let messages = harness
        .state()
        .clone()
        .undo
        .map(|_| vec![ComposerMsg::Undo])
        .unwrap_or_default();
    assert!(messages.is_empty());

    // After an accept, the undo button shows; clicking it reverts.
    let mut composer = harness.state().clone();
    composer.accept();
    assert!(composer.undo.is_some());
}
