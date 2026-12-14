//! spiral_core::merge_permissions — the merge step's token-scope gate
//! (issue #246).
//!
//! The builder's lifecycle ends in a merge, and the merge mutation is
//! issued under the GitHub token the daemon authenticates with. GitHub
//! App tokens enforce explicit permission scopes that go beyond what
//! the App's installation settings page might imply — a scope like
//! `actions:read` can be required by the merge path even when the App
//! appears to carry sufficient permissions elsewhere — and a missing
//! scope shows up as an opaque GraphQL field-access failure at merge
//! time, leaving the work item stuck with no honest diagnostic.
//!
//! This module is the gate that sits before the mutation: the token's
//! *effective* permissions are introspected through `gh` (the
//! installation endpoint `GET /installation`, whose `permissions`
//! object is the permission-name → access-level map the token really
//! carries), compared against the operator's required-scope manifest
//! (the factory definition's `[merge]` table), and a run whose token
//! misses a scope — or whose scopes cannot be proven at all — stops
//! before anything is attempted. The verdict rides a `permission_check`
//! span, so a permission failure is a distinct class on the item's
//! trail and the run scorecards, never readable as a code or test
//! failure.
//!
//! Four contracts the issue names live here by construction:
//!
//! - **fail before the mutation** — a denied run issues no GraphQL
//!   mutation, no raw-CLI workaround exists anywhere it is wired, and
//!   the structured diagnostic names every missing scope with its
//!   required access level;
//! - **operator-declared manifest** — the required scope set comes
//!   from the factory definition's `[merge]` table, whose presence is
//!   the gate's arming switch: absent, the gate runs nowhere and the
//!   runs behave exactly as before (the `[permissions]` table's
//!   posture, issue #157). Armed, a table without `required_scopes`
//!   falls back to the shipped default (`actions:read`,
//!   `contents:write`, `pull_requests:write`), and an operator's list
//!   replaces it whole (extend = list the default's members plus the
//!   new ones);
//! - **fail closed on the unprovable** — an introspection that
//!   cannot answer (a non-App token, a network failure) is an
//!   `unverified` verdict and stops the run too: "the merge worked
//!   before" is never a substitute for proof, and the pitfall of the
//!   silent field-access failure at merge time stays closed;
//! - **stable-channel code** — plain library code with no feature
//!   flag: the gate compiles and is exercised wherever the runner
//!   builds, and the regression tests run in the standard suite.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2). The span builder shares the runner's span shape
//! (source, routed item and run); the runner/dispatch edge owns every
//! append.

use crate::runner::runner_span;
use crate::span::{ItemRef, Span};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fmt;

// ------------------------------------------------------------- levels

/// The access level a scope requires (the manifest's) or carries (the
/// token's). GitHub's installation permissions speak lowercase
/// strings; `write` carries everything `read` does, so the comparison
/// is an order, not an equality.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// Read access: the token can see, not modify.
    Read,
    /// Write access: carries read.
    Write,
}

impl Level {
    /// `read`/`write`/`admin` parse; `admin` carries write (the
    /// elevated spellings the GitHub API answers carry it). Anything
    /// else — above all `none` — does not, so an absent or nulled
    /// permission is unreadable text, not a level.
    pub fn parse(text: &str) -> Option<Level> {
        match text.trim() {
            "read" => Some(Level::Read),
            "write" | "admin" => Some(Level::Write),
            _ => None,
        }
    }

    /// The lowercase spelling the spans and the diagnostics carry.
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Read => "read",
            Level::Write => "write",
        }
    }
}

// ---------------------------------------------------------- the manifest

/// One required scope: the GitHub permission `permission` must be
/// granted with at least `level` access. The manifest spells it the
/// way the installation permissions do — `actions:read`,
/// `contents:write`, `pull_requests:write`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RequiredScope {
    /// The GitHub permission name (`actions`, `contents`,
    /// `pull_requests`), lowercase, non-empty.
    pub permission: String,
    /// The minimum access level the merge path needs.
    pub level: Level,
}

impl RequiredScope {
    /// `actions:read` → [`RequiredScope`]. Whitespace is trimmed;
    /// an empty permission, a second `:` or an unreadable level is a
    /// parse error naming the text — the configuration path (the
    /// factory check) shows it to the operator, the run never sees a
    /// half-parsed manifest.
    pub fn parse(text: &str) -> Result<RequiredScope, String> {
        let text = text.trim();
        let Some((permission, level)) = text.split_once(':') else {
            return Err(format!(
                "{text:?} is not a scope of the `permission:level` vocabulary"
            ));
        };
        let permission = permission.trim().to_string();
        if permission.is_empty() {
            return Err(format!("{text:?} names an empty permission"));
        }
        if permission.contains(':') {
            return Err(format!("{text:?} carries more than one `:`"));
        }
        let level = Level::parse(level)
            .ok_or_else(|| format!("{text:?} names no `read` or `write` level"))?;
        Ok(RequiredScope { permission, level })
    }
}

impl fmt::Display for RequiredScope {
    /// The canonical manifest spelling: `permission:level`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.permission, self.level.as_str())
    }
}

/// The required-scope manifest of the merge operation (issue #246):
/// every permission the merge GraphQL mutation's path needs, in the
/// factory's declared order. The manifest the runner holds is
/// resolved — the texts already parsed; a definition whose scopes
/// parse not is refused at the factory load (`validate`), never at a
/// run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeScopes {
    /// The required scopes, in the manifest's order.
    pub scopes: Vec<RequiredScope>,
}

impl MergeScopes {
    /// The shipped default manifest (issue #246 step 2): the scopes
    /// the merge mutation's path is known to need — CI statuses read
    /// (`actions:read`), the branch write (`contents:write`) and the
    /// merge itself (`pull_requests:write`).
    pub fn default_manifest() -> MergeScopes {
        MergeScopes {
            scopes: vec![
                RequiredScope {
                    permission: "actions".into(),
                    level: Level::Read,
                },
                RequiredScope {
                    permission: "contents".into(),
                    level: Level::Write,
                },
                RequiredScope {
                    permission: "pull_requests".into(),
                    level: Level::Write,
                },
            ],
        }
    }

    /// Parse the manifest's texts (the factory's
    /// `merge.required_scopes`), in order. An empty list is a valid
    /// manifest — the gate stays armed and requires nothing, but the
    /// token still must prove itself. Duplicate permissions parse
    /// too: the first entry wins and later ones for another
    /// permission name are only ever different names (a duplicated
    /// name is a validation error, see [`validation_errors`]).
    pub fn parse(texts: &[String]) -> Result<MergeScopes, String> {
        let mut scopes = Vec::with_capacity(texts.len());
        for text in texts {
            scopes.push(RequiredScope::parse(text)?);
        }
        Ok(MergeScopes { scopes })
    }

    /// The manifest's texts, for the span attrs and the diagnostics.
    pub fn texts(&self) -> Vec<String> {
        self.scopes.iter().map(RequiredScope::to_string).collect()
    }
}

/// The `[merge]` table of `factory.toml` (issue #246): the operator's
/// declaration of what the GitHub App installation provides and what
/// the merge step needs. Its presence is the gate's arming switch —
/// absent is the default, the gate runs nowhere and the runs behave
/// exactly as before (the `[permissions]` table's posture, issue
/// #157).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeManifest {
    /// The required scope texts. Absent: the shipped default manifest
    /// applies. Present: the operator's list replaces it whole — the
    /// extend spelling lists the default's members plus the new ones.
    /// An explicit empty list requires nothing, but the token still
    /// must be introspectable: "verified sufficient" is the only pass,
    /// "not verified" is never one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_scopes: Option<Vec<String>>,
}

impl MergeManifest {
    /// The manifest the gate holds: the operator's list when the
    /// factory carries one, the shipped default otherwise.
    pub fn effective(&self) -> Result<MergeScopes, String> {
        match &self.required_scopes {
            None => Ok(MergeScopes::default_manifest()),
            Some(texts) => MergeScopes::parse(texts),
        }
    }
}

/// The `[merge]` table's validation errors (wired from
/// `crate::factory::validate`, issue #157's shape): the manifest, when
/// present, must resolve — every scope text a `permission:level`
/// token, no duplicated permission. The absent table has nothing to
/// check. Pure.
pub fn validation_errors(manifest: Option<&MergeManifest>) -> Vec<String> {
    let Some(manifest) = manifest else {
        return Vec::new();
    };
    let scopes = match manifest.effective() {
        Ok(scopes) => scopes,
        Err(e) => return vec![format!("factory.toml: merge.required_scopes: {e}")],
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut errors = Vec::new();
    for scope in &scopes.scopes {
        if !seen.insert(scope.permission.clone()) {
            errors.push(format!(
                "factory.toml: merge.required_scopes carries {} twice — one entry per \
                 permission",
                scope.permission
            ));
        }
    }
    errors
}

// ------------------------------------------------------ the token side

/// The token's effective permissions (issue #246): the map the
/// GitHub App installation endpoint answers — permission name →
/// access level. A permission the map does not name is one the token
/// does not carry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenPermissions {
    /// The permission → level map, as the endpoint answered it.
    pub levels: BTreeMap<String, Level>,
}

impl TokenPermissions {
    /// Parse the introspection answer (issue #246 step 1): GitHub's
    /// `GET /installation` shape — an object whose `permissions`
    /// member is the permission-name → access-level map (`{"id", …,
    /// "permissions": {"contents": "write", …}}`); a bare map
    /// answers too, so the test fakes and future callers can hand
    /// the map directly. Levels parse [`Level::parse`]; a `none`
    /// value is the API's "not granted" and reads as absent.
    pub fn parse(answer: &Value) -> Result<TokenPermissions, String> {
        let Some(object) = answer.as_object() else {
            return Err(
                "the introspection answer parses not as an installation object".to_string(),
            );
        };
        let table = match object.get("permissions") {
            Some(Value::Object(map)) => map,
            Some(_) => {
                return Err("the answer's `permissions` is not an object".to_string());
            }
            None => {
                // A bare permission map: every member a string level.
                if object.values().all(Value::is_string) {
                    object
                } else {
                    return Err("the answer carries no `permissions` map".to_string());
                }
            }
        };
        let mut levels = BTreeMap::new();
        for (permission, value) in table {
            let Some(text) = value.as_str() else {
                return Err(format!("the `{permission}` permission reads no level text"));
            };
            let text = text.trim();
            if text == "none" {
                continue; // the API's "not granted": the token lacks it
            }
            let level = Level::parse(text).ok_or_else(|| {
                format!("the `{permission}` permission reads {text:?}, no `read` or `write` level")
            })?;
            levels.insert(permission.clone(), level);
        }
        Ok(TokenPermissions { levels })
    }
}

// ------------------------------------------------------------- the check

/// One missing scope of a denied check: the permission the merge path
/// needs, the level it needs it at, and what the token actually
/// carries (None: the token does not carry the permission at all).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingScope {
    /// The permission whose grant is missing.
    pub permission: String,
    /// The level the merge path requires.
    pub required: Level,
    /// The level the token actually carries; `None` when it carries
    /// the permission not at all.
    pub actual: Option<Level>,
}

impl fmt::Display for MissingScope {
    /// The structured diagnostic's per-scope line (issue #246):
    /// names the permission, the required level and the token's
    /// actual state.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.actual {
            None => write!(
                f,
                "`{}` requires {}, the token does not carry it",
                self.permission,
                self.required.as_str()
            ),
            Some(actual) => write!(
                f,
                "`{}` requires {}, the token carries {}",
                self.permission,
                self.required.as_str(),
                actual.as_str()
            ),
        }
    }
}

/// The verdict of the merge step's token-scope check (issue #246):
/// the mutation issues only on [`Check::Allow`] — every other verdict
/// aborts before the mutation exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    /// The token carries every required scope at its required level.
    Allow,
    /// The token misses required scopes; each is named with its
    /// required level. The merge aborts.
    Denied {
        /// The missing scopes, in the manifest's order.
        missing: Vec<MissingScope>,
    },
    /// The token's permissions could not be proven — the
    /// introspection failed or its answer read wrong (a non-App
    /// token, a network failure). Fail closed: the merge aborts, the
    /// reason rides the span.
    Unverified {
        /// The introspection failure's reason (gh's own message,
        /// trimmed of nothing here — the caller never redacts an
        /// error that names no secret).
        reason: String,
    },
}

impl Check {
    /// Whether the mutation may issue: `true` only for
    /// [`Check::Allow`].
    pub fn is_allow(&self) -> bool {
        matches!(self, Check::Allow)
    }

    /// The verdict's spelling for the span attrs: `allow`, `deny`
    /// (missing scopes) or `unverified` (no proof).
    pub fn verdict(&self) -> &'static str {
        match self {
            Check::Allow => "allow",
            Check::Denied { .. } => "deny",
            Check::Unverified { .. } => "unverified",
        }
    }

    /// The missing scopes' manifest texts, for the span attrs — each
    /// as the `permission:required-level` spelling the manifest
    /// declares; a non-deny check carries none.
    pub fn missing_texts(&self) -> Vec<String> {
        match self {
            Check::Denied { missing } => missing
                .iter()
                .map(|scope| {
                    RequiredScope {
                        permission: scope.permission.clone(),
                        level: scope.required,
                    }
                    .to_string()
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The structured diagnostic (issue #246 step 3): names every
    /// missing scope with its required access level — or, unverified,
    /// why the token could not be proven. `None` for the allow verdict.
    pub fn diagnostic(&self) -> Option<String> {
        match self {
            Check::Allow => None,
            Check::Denied { missing } => {
                let list: Vec<String> = missing.iter().map(MissingScope::to_string).collect();
                let scopes: Vec<String> = missing
                    .iter()
                    .map(|scope| scope.permission.clone())
                    .collect();
                Some(format!(
                    "Merge aborted before the GraphQL mutation (issue #246): the merge step's \
                     required scopes are not granted to the GitHub token — {}. The run stopped \
                     here: nothing was attempted, nothing was pushed, no merge was issued. Grant \
                     {} to the App installation, then requeue the item. The verdict rides the \
                     `permission_check` span on this item's trail.",
                    list.join("; "),
                    scopes.join(", "),
                ))
            }
            Check::Unverified { reason } => Some(format!(
                "Merge aborted before the GraphQL mutation (issue #246): the merge step's \
                 required scopes could not be verified — the token's effective permissions \
                 (gh api /installation) answered no: {reason}. The run stopped here: nothing \
                 was attempted, nothing was pushed, no merge was issued. The verdict rides the \
                 `permission_check` span on this item's trail."
            )),
        }
    }
}

/// The gate itself (issue #246 steps 1–3): compare the token's
/// effective permissions against the manifest, in manifest order, and
/// answer the verdict. `write` carries `read`; anything lower, absent
/// or unreadable is a missing scope. The never-silent contract: an
/// unprovable token is [`Check::Unverified`], never an allow.
pub fn check(manifest: &MergeScopes, effective: &TokenPermissions) -> Check {
    let mut missing = Vec::new();
    for scope in &manifest.scopes {
        let actual = effective.levels.get(&scope.permission).copied();
        match actual {
            Some(actual) if actual >= scope.level => {}
            actual => missing.push(MissingScope {
                permission: scope.permission.clone(),
                required: scope.level,
                actual,
            }),
        }
    }
    if missing.is_empty() {
        Check::Allow
    } else {
        Check::Denied { missing }
    }
}

// ----------------------------------------------------------------- spans

/// The span kind the gate's verdict rides (issue #246 step 4): a
/// distinct class on the item's trail, readable separately from the
/// code and test failures on the run scorecards.
pub const PERMISSION_CHECK: &str = "permission_check";

/// The `permission_check` span (issue #246 step 4): the merge step's
/// token-scope verdict, routed like `run_started` (`repo`/`issue` →
/// the item, `run` → the run) and stamped at the merge stage. `attrs`
/// keep `verdict` (`allow`/`deny`/`unverified`), `required` (the
/// manifest texts, as declared), `missing` (the missing permissions)
/// and `reason` (the unverified reason) — the structured diagnostic
/// the fold, the scorecards and the dashboard surface as the class.
pub fn permission_check_span(
    item: &ItemRef,
    run: u64,
    verdict: &Check,
    manifest: &MergeScopes,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("verdict".into(), json!(verdict.verdict()));
    attrs.insert("scopes".into(), json!(manifest.texts()));
    let missing = verdict.missing_texts();
    attrs.insert("missing".into(), json!(missing));
    if let Check::Unverified { reason } = verdict {
        attrs.insert("reason".into(), json!(reason));
    }
    let kind = PERMISSION_CHECK;
    let mut span = runner_span(
        format!("{kind}:{item}:{run}", item = item, run = run),
        ts,
        Some(item.clone()),
        Some(run),
        kind,
        attrs,
        factory_version,
    );
    // The gate's spans ride the merge stage: the check IS the merge
    // step's precondition, and the scorecards read its class from
    // here.
    span.stage = crate::span::Stage::Merge;
    span
}
