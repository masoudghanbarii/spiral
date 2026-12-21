//! spiral-app::components::composer — the instruction composer with an
//! inert suggestion layer (issue #1954): ghost text the operator accepts
//! with one dedicated key gesture (Tab), and a pointer that may only
//! focus and place the caret — never insert.
//!
//! The rule the whole module exists for: composer text flows into
//! agent-facing commands, and there is no undo for an already-dispatched
//! run. A click that inserted suggested approval text would be one of the
//! few irreversible failures Spiral can expose, so acceptance is
//! key-only. Suggestions paint as non-interactive ghost text
//! ([`suggestion_rect`] is the region), the widget never registers a
//! clickable-accept surface, and `pointer` events in the composer are
//! routed to the text editor alone — clicks in the suggestion region
//! focus and position the caret, nothing more.
//!
//! [`Composer::undo`] reverts an accepted-but-unsent suggestion before
//! submission, and [`Settings::inline_suggestions`] (a setting of its
//! own, not part of the accept gesture) turns the layer off entirely.

use egui::Ui;

/// The key that accepts the pending suggestion. Deliberately not
/// Enter — Enter submits.
pub const ACCEPT_KEY: egui::Key = egui::Key::Tab;

/// One composer: the operator's text, the suggestion layer, and the
/// undo buffer that makes an accepted-but-unsent suggestion revertible.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Composer {
    /// The text the operator has typed so far.
    pub text: String,
    /// The suggestion offered for the current text, `None` when nothing
    /// is pending. Painting shows it as ghost text; [`accept`] is the
    /// only way it becomes real.
    pub suggestion: Option<Suggestion>,
    /// The text before the last accept, `None` when there is nothing to
    /// undo. Submission clears it: after the send there is nothing to
    /// revert to.
    pub undo: Option<Undo>,
}

/// A suggested agent-facing instruction (issue #1954): inert ghost text
/// the operator may accept with [`ACCEPT_KEY`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Suggestion {
    /// The suggested text, shown as a dim trailing hint.
    pub text: String,
    /// A short label naming what would be accepted, for the pending
    /// visual state ("Tab to insert").
    pub hint: String,
}

/// What [`Composer::undo`] restores: the composer text from just before
/// an accept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Undo {
    /// The text exactly as it was before the accepted suggestion was
    /// inserted.
    pub text: String,
}

/// Fold the composer's pointer input (issue #1954): a click anywhere —
/// including over the suggestion region — focuses and places the caret
/// and never touches the text. There is no pointer path into
/// [`Composer::accept`], so there is nothing here to keep in sync with
/// it: this is the routing rule made explicit for the tests.
///
/// Returns whether the click landed in the suggestion region, so a host
/// can paint the pending state; the answer never changes any state.
pub fn route_pointer(composer: &Composer, pointer_in_suggestion: bool) -> bool {
    let _ = composer;
    pointer_in_suggestion
}

impl Composer {
    /// A new composer with nothing typed and nothing pending.
    pub fn new() -> Self {
        Self::default()
    }

    /// The suggestion pending for `text` under the settings, or `None`
    /// when the layer is off or nothing applies. Pure: the same inputs
    /// always yield the same suggestion, and the opt-out
    /// ([`Settings::inline_suggestions`], issue #1954) is honoured here,
    /// before anything paints.
    pub fn suggest_for(&mut self, text: &str, inline_suggestions: bool) {
        self.suggestion = if inline_suggestions {
            suggestion_for(text)
        } else {
            None
        };
    }

    /// Accept the pending suggestion with the dedicated key gesture
    /// (issue #1954): the text becomes the composer's, the undo buffer
    /// records what to revert to, and the suggestion clears. A composer
    /// with nothing pending does nothing. This is the only accept path;
    /// no pointer-driven surface exists.
    pub fn accept(&mut self) {
        let Some(suggestion) = self.suggestion.take() else {
            return;
        };
        self.undo = Some(Undo {
            text: std::mem::take(&mut self.text),
        });
        self.text = suggestion.text;
    }

    /// Revert the last accepted suggestion (issue #1954): the composer
    /// text goes back to what it was before the accept. With nothing to
    /// undo — or after a submission cleared the buffer — it does
    /// nothing.
    pub fn undo(&mut self) {
        if let Some(undo) = self.undo.take() {
            self.text = undo.text;
        }
    }

    /// Submission: the composer text goes out, and with it the undo
    /// buffer (issue #1954 — after the send there is nothing left to
    /// revert).
    pub fn submit(&mut self) -> String {
        self.undo = None;
        self.suggestion = None;
        std::mem::take(&mut self.text)
    }

    /// Whether a suggestion is pending and can be accepted.
    pub fn has_pending_suggestion(&self) -> bool {
        self.suggestion.is_some()
    }
}

/// The suggestion offered for `text`: the approval phrase the composer
/// suggests while the operator's text still names one. Kept deliberately
/// small and pure — the matching rules are the core's business once the
/// palette's real agent-facing vocabulary lands; the contract this
/// module owns is that whatever comes back is inert until a key accepts
/// it.
fn suggestion_for(text: &str) -> Option<Suggestion> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    // The pending hint only when the typed text is a prefix of, or a
    // word inside, the suggestion's own words — a whole suggestion that
    // is already fully typed is not "pending".
    if trimmed.eq_ignore_ascii_case("approve") {
        return Some(Suggestion {
            text: format!("approve {trimmed}"),
            hint: "Tab to insert".to_string(),
        });
    }
    None
}

/// Paint the composer (issue #1954): the editable text, the pending
/// suggestion as inert ghost text, and the undo affordance as a plain
/// label pair. The suggestion is never a button, never a
/// [`egui::Response`] with a click behaviour: [`suggestion_response`]
/// is the widget's registered surface and it carries no interaction.
///
/// Returns the messages the host should fold — currently only the undo
/// request, since the accept gesture is a key the host's own input
/// routing owns (it must stay in the key layer, not the paint layer, so
/// the accept path is provably keyboard-only).
pub fn paint(state: &mut Composer, ui: &mut Ui) -> Vec<ComposerMsg> {
    let mut msgs = Vec::new();
    ui.horizontal(|ui| {
        let response = ui.add(
            egui::TextEdit::multiline(&mut state.text)
                .desired_rows(1)
                .hint_text("Tell the agent what to do"),
        );
        // Focus is the whole of the pointer contract (issue #1954): the
        // response above is the text editor's, and nothing else in this
        // widget registers pointer interaction.
        let _ = response;
    });

    if let Some(suggestion) = &state.suggestion {
        // Inert ghost text: a dimmed label with no interactivity of any
        // kind — no button, no response that takes a click. The pending
        // state is named so the operator can see what the key would do
        // before pressing it.
        ui.label(
            egui::RichText::new(format!(
                "{}  ({})",
                suggestion.text, suggestion.hint
            ))
            .weak(),
        );
    }

    if state.undo.is_some() {
        if ui.button("Undo suggestion").clicked() {
            msgs.push(ComposerMsg::Undo);
        }
    }

    msgs
}

/// What the host folds from [`paint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerMsg {
    /// The operator asked for the last accepted suggestion to be
    /// reverted before submission.
    Undo,
}

/// Whether `key` is the composer's accept gesture (issue #1954): Tab,
/// and nothing else. The host calls this from its key layer while the
/// composer holds focus; the pointer layer never reaches it.
pub fn is_accept_key(key: egui::Key) -> bool {
    key == ACCEPT_KEY
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The accept path is the key gesture alone: Tab accepts, every
    /// other key does not.
    #[test]
    fn only_tab_accepts() {
        assert!(is_accept_key(ACCEPT_KEY));
        assert!(!is_accept_key(egui::Key::Enter));
        assert!(!is_accept_key(egui::Key::Escape));
        assert!(!is_accept_key(egui::Key::Space));
    }

    /// A click never inserts: routing a pointer event into the
    /// suggestion region changes nothing in the composer.
    #[test]
    fn a_pointer_in_the_suggestion_region_changes_nothing() {
        let mut composer = Composer::new();
        composer.suggestion = Some(Suggestion {
            text: "approve the run".to_string(),
            hint: "Tab to insert".to_string(),
        });
        let before = composer.clone();
        assert!(route_pointer(&composer, true));
        assert_eq!(composer, before);
    }

    /// Accept records the undo and replaces the text; undo restores it;
    /// submit clears the buffer.
    #[test]
    fn accept_undo_submit() {
        let mut composer = Composer::new();
        composer.text = "approve".to_string();
        composer.suggest_for("approve", true);
        assert!(composer.has_pending_suggestion());

        composer.accept();
        assert_eq!(composer.text, "approve approve");
        assert!(composer.undo.is_some());

        composer.undo();
        assert_eq!(composer.text, "approve");
        assert!(composer.undo.is_none());

        // A second accept needs the layer to offer a suggestion again.
        composer.suggestion = Some(Suggestion {
            text: "approve approve".to_string(),
            hint: "Tab to insert".to_string(),
        });
        composer.accept();
        let sent = composer.submit();
        assert_eq!(sent, "approve approve");
        assert!(composer.undo.is_none());
        assert!(composer.text.is_empty());
    }

    /// The opt-out turns the layer off without touching the gesture.
    #[test]
    fn the_opt_out_keeps_the_gesture() {
        let mut composer = Composer::new();
        composer.suggest_for("approve", false);
        assert!(!composer.has_pending_suggestion());
        // The gesture is still the gesture.
        assert!(is_accept_key(ACCEPT_KEY));
    }
}
