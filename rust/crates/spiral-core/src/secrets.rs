//! spiral_core::secrets — the pure vocabulary for secrets-directory
//! hardening state (issue #3154).
//!
//! The daemon stores and delivers per-run credentials inside a dedicated
//! directory whose DACL grants access only to the current user and
//! `SYSTEM`, with inheritance disabled. Every hardening outcome is
//! recorded as a `secrets_hardened` span; the state fold, the run
//! scorecards and the dashboard's daemon info panel read that state from
//! the trace rather than assuming protection exists.
//!
//! Pure: types, span construction and attribute reading only — no I/O.

use crate::span::{span_id, ItemRef, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// The span kind emitted when secrets-directory hardening is checked or
/// a secret is delivered from a hardened directory.
pub const HARDENING_SPAN_KIND: &str = "secrets_hardened";

/// The hardening outcome of the secrets directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum HardeningState {
    /// DACL grants current user and SYSTEM only; inheritance disabled.
    Protected,
    /// Volume (FAT/exFAT) has no ACL support: distinct warning state;
    /// secret writes are refused, never reported as protected.
    WarningNoAcl,
    /// Hardening failed (or native binding unavailable): startup blocks.
    Failed,
    /// No hardening span has been recorded yet.
    #[default]
    NotChecked,
}

impl HardeningState {
    pub fn as_str(self) -> &'static str {
        match self {
            HardeningState::Protected => "protected",
            HardeningState::WarningNoAcl => "warning_no_acl",
            HardeningState::Failed => "failed",
            HardeningState::NotChecked => "not_checked",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "protected" => Some(HardeningState::Protected),
            "warning_no_acl" | "warning_no_acls" | "no_acl_warning" => {
                Some(HardeningState::WarningNoAcl)
            }
            "failed" => Some(HardeningState::Failed),
            "not_checked" => Some(HardeningState::NotChecked),
            _ => None,
        }
    }

    /// Short label for the dashboard and scorecard line — words, never
    /// colour alone.
    pub fn label(self) -> &'static str {
        match self {
            HardeningState::Protected => "protected",
            HardeningState::WarningNoAcl => "warning: volume has no ACLs (writes refused)",
            HardeningState::Failed => "failed",
            HardeningState::NotChecked => "not checked",
        }
    }
}

impl std::fmt::Display for HardeningState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One recorded hardening outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretsHardening {
    pub state: HardeningState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub inheritance_disabled: bool,
    /// The only principals granted by the DACL (current user + SYSTEM).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub principals: Vec<String>,
}

impl SecretsHardening {
    pub fn protected(principals: Vec<String>) -> Self {
        Self {
            state: HardeningState::Protected,
            detail: None,
            inheritance_disabled: true,
            principals,
        }
    }

    pub fn warning_no_acl(detail: impl Into<String>) -> Self {
        Self {
            state: HardeningState::WarningNoAcl,
            detail: Some(detail.into()),
            inheritance_disabled: false,
            principals: Vec::new(),
        }
    }

    pub fn failed(detail: impl Into<String>) -> Self {
        Self {
            state: HardeningState::Failed,
            detail: Some(detail.into()),
            inheritance_disabled: false,
            principals: Vec::new(),
        }
    }

    pub fn label(&self) -> String {
        self.state.label().to_string()
    }

    /// Read the hardening state off a `secrets_hardened` span.
    pub fn from_span(span: &Span) -> Option<Self> {
        if span.kind != HARDENING_SPAN_KIND {
            return None;
        }
        Self::from_value(span.attrs.get("hardening"))
            .or_else(|| Self::from_value(Some(&Value::Object(span.attrs.clone()))))
    }

    /// Read a hardening record from either a `SecretsHardening` object or
    /// a flat map carrying `state` / `secrets_hardening_state`.
    pub fn from_value(value: Option<&Value>) -> Option<Self> {
        let value = value?;
        if value.is_null() {
            return None;
        }
        if let Ok(parsed) = serde_json::from_value::<SecretsHardening>(value.clone()) {
            return Some(parsed);
        }
        if let Some(name) = value.as_str() {
            return HardeningState::from_name(name).map(|state| Self {
                state,
                detail: None,
                inheritance_disabled: state == HardeningState::Protected,
                principals: Vec::new(),
            });
        }
        let state_name = value
            .get("state")
            .or_else(|| value.get("secrets_hardening_state"))
            .and_then(Value::as_str)?;
        let state = HardeningState::from_name(state_name)?;
        Some(Self {
            state,
            detail: value
                .get("detail")
                .and_then(Value::as_str)
                .map(str::to_string),
            inheritance_disabled: value
                .get("inheritance_disabled")
                .and_then(Value::as_bool)
                .unwrap_or(state == HardeningState::Protected),
            principals: value
                .get("principals")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
        })
    }
}

/// Build the per-run (or fleet-level, when `item` is `None`) hardening
/// span for the trace store.
pub fn hardening_span(
    item: Option<ItemRef>,
    run: Option<u64>,
    ts: &str,
    factory: &str,
    hardening: &SecretsHardening,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("hardening".to_string(), json!(hardening));
    attrs.insert("state".to_string(), json!(hardening.state.as_str()));
    if let Some(detail) = &hardening.detail {
        attrs.insert("detail".to_string(), json!(detail));
    }
    let raw = format!(
        "{ts}:{:?}:{run:?}:{:?}:{}",
        item.as_ref().map(ToString::to_string),
        hardening.state,
        hardening.detail.as_deref().unwrap_or("")
    );
    Span::new(
        span_id("daemon", &raw),
        ts.to_string(),
        item,
        run,
        Stage::Build,
        HARDENING_SPAN_KIND,
        "daemon",
        factory.to_string(),
        attrs,
    )
}

/// The newest hardening record in a sequence of daemon log entries (JSON
/// values shaped like `{"kind": "secrets_hardened", "hardening": {...}}`
/// or carrying `secrets_hardening` on the `started` line).
pub fn latest_in_entries<'a, I>(entries: I) -> Option<SecretsHardening>
where
    I: IntoIterator<Item = &'a Value>,
{
    let mut found: Option<SecretsHardening> = None;
    for entry in entries {
        if entry.get("kind").and_then(Value::as_str) == Some(HARDENING_SPAN_KIND) {
            if let Some(h) = SecretsHardening::from_value(
                entry
                    .get("hardening")
                    .or_else(|| entry.get("secrets_hardening")),
            )
            .or_else(|| SecretsHardening::from_value(Some(entry)))
            {
                found = Some(h);
            }
        } else if entry.get("kind").and_then(Value::as_str) == Some("started") {
            if let Some(h) = SecretsHardening::from_value(entry.get("secrets_hardening")) {
                found = Some(h);
            }
        }
    }
    found
}
