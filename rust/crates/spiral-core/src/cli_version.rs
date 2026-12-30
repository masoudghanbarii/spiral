//! spiral_core::cli_version - agent CLI version gating (issue #5060): which
//! version a run resolved, whether a model or the factory refuses it, and
//! the update card shown instead of the provider's raw refusal.
//!
//! Pure: takes data and returns data - no I/O, no clock (ADR-0001 D2).

use crate::span::{span_id, ItemRef, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The span that parks a work item until its agent CLI is updated.
pub const UPDATE_KIND: &str = "cli_update_required";

/// Who installed the resolved binary, and so who updates it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ownership {
    /// A copy under the Spiral home or inside an app bundle.
    App,
    /// The person's own install.
    User,
}

/// The CLI a run resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliInfo {
    /// The real binary, links and version-manager shims followed.
    pub path: String,
    /// `None` when `--version` named none.
    pub version: Option<String>,
    pub ownership: Ownership,
}

/// The ownership of an already resolved binary path.
#[must_use]
pub fn ownership(real_path: &str, spiral_home: &str) -> Ownership {
    let under_home =
        !spiral_home.is_empty() && std::path::Path::new(real_path).starts_with(spiral_home);
    if under_home || real_path.contains(".app/Contents/") {
        Ownership::App
    } else {
        Ownership::User
    }
}

/// The first `major.minor.patch` in `text`.
#[must_use]
pub fn version_in(text: &str) -> Option<String> {
    versions(text).next().map(|(_, word)| word)
}

fn versions(text: &str) -> impl Iterator<Item = ([u64; 3], String)> + '_ {
    text.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .filter_map(|word| {
            let word = word.trim_matches('.');
            let mut parts = word.split('.').map(|part| part.parse::<u64>().ok());
            let triple = [parts.next()??, parts.next()??, parts.next()??];
            parts.next().is_none().then(|| (triple, word.to_string()))
        })
}

/// Whether `resolved` is below `required`; false when either is unreadable,
/// or when `resolved` is a development build (`0.0.0-...`).
#[must_use]
pub fn older(resolved: &str, required: &str) -> bool {
    match (versions(resolved).next(), versions(required).next()) {
        (Some((have, _)), Some((need, _))) => have != [0, 0, 0] && have < need,
        _ => false,
    }
}

/// The version an agent's own transcript says it must have. Only the
/// agent's error events and its own `Error:` lines are read, never tool
/// output or replies, and a refusal quoted inside another error is not one.
#[must_use]
pub fn refusal(transcript: &str) -> Option<String> {
    transcript.lines().rev().find_map(|line| {
        let message = match serde_json::from_str::<Value>(line) {
            Ok(event) if event["type"] == "error" => event["error"]["message"]
                .as_str()
                .or_else(|| event["error"]["data"]["message"].as_str())?
                .to_string(),
            Ok(_) => return None,
            Err(_) => line
                .trim()
                .strip_prefix("Error:")
                .or_else(|| line.trim().strip_prefix("error:"))?
                .to_string(),
        };
        required_by(&message)
    })
}

fn required_by(message: &str) -> Option<String> {
    let lower = message.to_ascii_lowercase();
    let cli = ["opencode", "cli version", "client version"];
    let phrases = [
        "requires",
        "please upgrade",
        "please update",
        "is too old",
        "no longer supported",
    ];
    let at = phrases
        .iter()
        .filter_map(|phrase| lower.find(phrase))
        .min()?;
    let quoted = ['"', '\'', '`'].iter().any(|mark| {
        lower
            .get(..at)
            .is_some_and(|head| head.matches(*mark).count() % 2 == 1)
    });
    if quoted || !cli.iter().any(|name| lower.contains(name)) {
        return None;
    }
    // "0.1.0 is too old, 0.3.0 is required": the newest one named.
    versions(&lower).max().map(|(_, word)| word)
}

/// What a run that could not use its CLI records.
pub struct Need<'a> {
    pub required: &'a str,
    /// The factory's own minimum when the run was decided.
    pub declared: Option<&'a str>,
    pub cli: Option<&'a CliInfo>,
}

/// The operator-facing sentence; never the provider's words.
#[must_use]
pub fn note(required: &str, resolved: Option<&str>) -> String {
    format!(
        "Update the agent CLI to {required} or newer (this run resolved {}).",
        resolved.unwrap_or("an unknown version")
    )
}

#[must_use]
pub fn update_span(
    item: &ItemRef,
    run: u64,
    need: &Need<'_>,
    ts: &str,
    factory_version: &str,
) -> Span {
    let resolved = need.cli.and_then(|cli| cli.version.as_deref());
    let mut attrs = serde_json::Map::new();
    attrs.insert("required".into(), json!(need.required));
    attrs.insert("declared".into(), json!(need.declared));
    attrs.insert("resolved".into(), json!(resolved));
    if let Some(cli) = need.cli {
        attrs.insert("cli_path".into(), json!(cli.path));
        attrs.insert("ownership".into(), json!(cli.ownership));
    }
    attrs.insert("note".into(), json!(note(need.required, resolved)));
    Span::new(
        span_id("spiral", &format!("{UPDATE_KIND}:{item}:{run}")),
        ts.to_string(),
        Some(item.clone()),
        Some(run),
        Stage::Build,
        UPDATE_KIND,
        "spiral",
        factory_version,
        attrs,
    )
}

/// The update card of one work item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Card {
    pub required: String,
    pub resolved: Option<String>,
    pub ownership: Ownership,
    /// The factory's minimum when the run was decided.
    pub declared: Option<String>,
    /// That minimum has changed since: this offer is void.
    pub stale: bool,
    pub steps: Vec<String>,
}

impl Card {
    /// Checks the offer against the factory's minimum as it reads now,
    /// and withdraws the steps of one that changed.
    pub fn recheck(&mut self, declared: Option<&str>) {
        if declared != self.declared.as_deref() {
            self.stale = true;
            self.steps =
                vec!["The factory's minimum version changed: retry the work item.".to_string()];
        }
    }
}

/// The card of the item's latest run, `None` once a later run started or
/// the item was parked for another reason. While it is `Some`, the parked
/// item may be retried.
#[must_use]
pub fn card(spans: &[Span]) -> Option<Card> {
    let span = spans.iter().rev().find(|span| {
        [
            UPDATE_KIND,
            "run_started",
            "parked",
            "run_denied",
            "plugin_denied",
        ]
        .contains(&span.kind.as_str())
    })?;
    if span.kind != UPDATE_KIND {
        return None;
    }
    let text = |key: &str| span.attrs.get(key).and_then(Value::as_str);
    let required = text("required")?.to_string();
    let ownership = match text("ownership") {
        Some("app") => Ownership::App,
        _ => Ownership::User,
    };
    let steps = steps(ownership, text("cli_path").unwrap_or_default(), &required);
    Some(Card {
        declared: text("declared").map(str::to_string),
        stale: false,
        required,
        resolved: text("resolved").map(str::to_string),
        ownership,
        steps,
    })
}

fn steps(ownership: Ownership, path: &str, required: &str) -> Vec<String> {
    let update = match ownership {
        Ownership::App => "Update the Spiral app, which ships this copy of the CLI.".into(),
        Ownership::User => {
            let command = if path.contains("/Cellar/") {
                "brew upgrade opencode"
            } else if path.contains("/mise/") {
                "mise upgrade opencode"
            } else if path.contains("/.asdf/") {
                "asdf install opencode latest"
            } else if path.contains("/node_modules/") {
                "npm install -g opencode-ai@latest"
            } else {
                "opencode upgrade"
            };
            format!("Run `{command}` to get {required} or newer.")
        }
    };
    vec![
        update,
        "Start a new session: an open one keeps the old version.".to_string(),
        "Retry the work item.".to_string(),
    ]
}
