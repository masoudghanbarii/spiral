//! The providers' API keys on the Spiral Agent tab (#4959, S3). A key goes to
//! the keychain, where the `claude` or `codex` agent reads it when it is
//! chosen; no file holds it and the page never shows it.

use gpui::prelude::*;
use gpui::{div, rgb};
use spiral_exec::connect::vault::Vault;
use spiral_exec::harness;

use super::Cursor;
use crate::kit::press::Feel;
use crate::kit::{compact_button, text_box, ButtonKind};
use crate::look::px;
use crate::shell::{acts, OnAction, SearchText, ShellAction};
use crate::theme::{
    CONTROL_LINE, CONTROL_SIZE, ERROR, LABEL_SIZE, RADIUS_MD, SECTION_TITLE_LINE,
    SECTION_TITLE_SIZE, SPACE_S2, TEXT, TEXT_MUTED, TITLE_WEIGHT,
};

/// Whose key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Anthropic,
    OpenAi,
}

impl Provider {
    pub const ALL: [Provider; 2] = [Provider::Anthropic, Provider::OpenAi];
    /// The order the frame has the fields in.
    pub const SHOWN: [Provider; 2] = [Provider::OpenAi, Provider::Anthropic];

    /// What the frame prints in the empty field.
    fn shape(self) -> &'static str {
        match self {
            Provider::Anthropic => "sk-ant- \u{2026}",
            Provider::OpenAi => "sk- \u{2026}",
        }
    }

    /// The agent that reads this key.
    fn agent(self) -> &'static str {
        match self {
            Provider::Anthropic => "claude",
            Provider::OpenAi => "codex",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Provider::Anthropic => "Anthropic API key",
            Provider::OpenAi => "OpenAI API key",
        }
    }

    pub fn at(self) -> usize {
        match self {
            Provider::Anthropic => 0,
            Provider::OpenAi => 1,
        }
    }

    /// Whether a key is kept.
    pub fn saved(self, vault: &dyn Vault) -> Result<bool, String> {
        Ok(harness::key_of(vault, self.agent())?.is_some())
    }

    /// Keep `key`, or with `None` take the kept one away.
    pub fn keep(self, vault: &dyn Vault, key: Option<&str>) -> Result<(), String> {
        let key = key.map(str::trim);
        if key.is_some_and(|key| key.is_empty() || key.contains(char::is_whitespace)) {
            return Err("This is not a key.".into());
        }
        harness::keep_key(vault, self.agent(), key)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    /// Write the key.
    Type(Provider),
    Save(Provider),
    Remove(Provider),
}

/// What the two fields show.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct View {
    /// Already masked: a picture of the window holds no key.
    pub fields: [SearchText; 2],
    pub saved: [bool; 2],
    /// Why the keychain did not answer.
    pub error: Option<String>,
    /// The answer is still on its way.
    pub asking: bool,
}

/// `text` as dots, its caret where it was.
pub fn masked(mut text: SearchText) -> SearchText {
    text.text = "•".repeat(text.text.chars().count());
    text
}

fn button(
    id: (&'static str, usize),
    label: &'static str,
    kind: ButtonKind,
    act: Act,
    cursor: &Cursor,
    on: &OnAction,
) -> impl IntoElement {
    let tip = match act {
        Act::Remove(_) => "Take the key out of the keychain",
        _ => "Keep the key in the keychain",
    };
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .child(super::listed::hint(
            id,
            tip,
            cursor.ring(
                ShellAction::Key(act),
                acts(
                    id,
                    on,
                    ShellAction::Key(act),
                    Feel::Fitted(RADIUS_MD),
                    compact_button(label.into(), kind, 14.0, 7.0),
                ),
            ),
        ))
}

pub(super) fn section(view: &View, cursor: &Cursor, on: &OnAction) -> impl IntoElement {
    let note = |words: &'static str| {
        div()
            .text_size(px(LABEL_SIZE))
            .line_height(px(16.0))
            .text_color(rgb(TEXT_MUTED))
            .child(words)
    };
    div()
        .flex()
        .flex_col()
        .gap(px(SPACE_S2))
        .mt(px(26.0))
        .child(
            div()
                .font_weight(gpui::FontWeight(TITLE_WEIGHT as f32))
                .text_size(px(SECTION_TITLE_SIZE))
                .line_height(px(SECTION_TITLE_LINE))
                .child("Custom Inference"),
        )
        .child(note(
            "Kept in this computer's keychain. The claude and codex agents use them when you choose one; without a key they use their own sign-in.",
        ))
        .when(view.asking, |section| {
            section.child(note("Waiting for the keychain…"))
        })
        .children(view.error.clone().map(|why| {
            div()
                .text_size(px(LABEL_SIZE))
                .text_color(rgb(ERROR))
                .child(why)
        }))
        .children(Provider::SHOWN.map(|provider| {
            let at = provider.at();
            let saved = view.saved[at];
            let empty = if saved { "Saved in the keychain" } else { provider.shape() };
            let field = &view.fields[at];
            div()
                .flex()
                .flex_col()
                .gap(px(SPACE_S2))
                .child(
                    div()
                        .text_size(px(CONTROL_SIZE))
                        .line_height(px(CONTROL_LINE))
                        .child(provider.name()),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(SPACE_S2))
                        .child(div().flex_1().min_w(px(0.0)).child(super::listed::hint(
                            ("key-tip", at),
                            "Write or paste the key; Enter saves it",
                            cursor.ring(ShellAction::Key(Act::Type(provider)), acts(
                                ("key-field", at),
                                on,
                                ShellAction::Key(Act::Type(provider)),
                                Feel::Field,
                                text_box("".into()).child(
                                    div()
                                        .line_height(px(16.0))
                                        .text_color(rgb(TEXT))
                                        .when(field.text.is_empty(), |line| {
                                            line.debug_selector(move || format!("key-empty-{at}"))
                                        })
                                        .child(field.element(empty, true)),
                                ),
                            )),
                        )))
                        .child(button(("key-save", at), "Save", ButtonKind::Primary, Act::Save(provider), cursor, on))
                        .when(saved, |row| {
                            row.child(button(("key-remove", at), "Remove", ButtonKind::Secondary, Act::Remove(provider), cursor, on))
                        }),
                )
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_exec::connect::vault::Memory;

    #[test]
    fn a_key_is_kept_for_its_agent_and_taken_away() {
        let vault = Memory::default();
        assert_eq!(Provider::Anthropic.saved(&vault), Ok(false));
        assert!(Provider::Anthropic.keep(&vault, Some(" ")).is_err());
        assert!(Provider::Anthropic.keep(&vault, Some("two words")).is_err());
        assert!(Provider::Anthropic.keep(&vault, Some(" sk-test ")).is_ok());
        assert_eq!(
            harness::key_of(&vault, "claude"),
            Ok(Some("sk-test".to_string()))
        );
        assert_eq!(Provider::OpenAi.saved(&vault), Ok(false));
        assert!(Provider::Anthropic.keep(&vault, None).is_ok());
        assert_eq!(Provider::Anthropic.saved(&vault), Ok(false));
    }
}
