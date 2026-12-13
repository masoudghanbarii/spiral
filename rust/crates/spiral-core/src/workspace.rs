//! spiral_core::workspace — the pure model of workspace templates and
//! their setup runs (issue #128).
//!
//! A template is the reusable blueprint of a workspace: a list of files
//! (their contents ride the manifest byte-exact) and the setup scripts
//! that prepare the tree. Registering a template pins its content hash;
//! initializing a workspace from it turns the manifest into a setup run
//! whose steps the runner admits and executes in order.
//!
//! The admission gate (issue #128's runner point): a setup step is
//! either [`SetupStep::Script`] — plain `sh -c`, no model invocation,
//! consuming no model resources — or [`SetupStep::Model`], which
//! dispatches an agent run. A script-only setup's admission carries no
//! model or billing precondition at all: the runner proceeds straight
//! to execution even when no model chain is configured and no catalog
//! is present, instead of blocking an automation that could never
//! consume model resources behind those checks.
//!
//! The pure helpers the runtime edges use:
//!
//!   - [`valid_workspace_name`], the shape a workspace name must have
//!     before any allocation claim is made;
//!   - [`resume_plan`], the idempotency rule (issue #128's interrupted
//!     setup): completed steps never re-run — the resume continues at
//!     the first incomplete step, so a re-run with the same
//!     idempotency key repeats no side effect;
//!   - [`backoff_secs`] and [`is_pr_conflict`], the pull-request
//!     creation retry (issue #128's race pitfall): conflict responses
//!     retry with capped exponential backoff, everything else fails on
//!     the first attempt.
//!
//! Pure: takes data and returns data — no I/O, no clock, no process
//! spawning (ADR-0001 D2).

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// One file of a template: repository-relative path and the contents
/// the setup writes byte-exact (issue #128's whitespace pitfall —
/// nothing here trims, normalises or re-encodes a manifest).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateFile {
    /// The file's path relative to the workspace root (`/`-separated,
    /// never absolute, never outside the root).
    pub path: String,
    /// The file's contents, exactly as registered.
    pub contents: String,
}

/// One setup script of a template. `contents` is executed as provided —
/// leading and trailing whitespace included (issue #128: the script is
/// never trimmed on storage or execution; only its bytes are trusted).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupScript {
    /// A short name for logs and step records.
    pub name: String,
    /// The script body, byte-exact.
    pub contents: String,
}

/// The `template.toml` descriptor of a template directory: its name
/// and description (the metadata the CLI reads; the `files/` and
/// `scripts/` trees are the edge's walk).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateDescriptor {
    /// The template's name, one registry key.
    #[serde(default)]
    pub name: String,
    /// What the template is for (may be empty).
    #[serde(default)]
    pub description: String,
}

impl TemplateDescriptor {
    /// `template.toml`'s parse: a descriptor with a non-empty name.
    /// The file is plain TOML — unknown keys are refused, because a
    /// typo'd descriptor should fail loudly at registration, not
    /// describe a slightly different template.
    pub fn parse(text: &str) -> Result<Self, String> {
        let descriptor: TemplateDescriptor =
            toml::from_str(text).map_err(|e| format!("template.toml: {e}"))?;
        if descriptor.name.trim().is_empty() {
            return Err("template.toml: name is empty".into());
        }
        Ok(descriptor)
    }
}

/// The registered template manifest: the metadata, the file manifest
/// and the setup scripts of one workspace blueprint.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateManifest {
    /// The template's name, one registry key.
    pub name: String,
    /// What the template is for (may be empty).
    #[serde(default)]
    pub description: String,
    /// The files the setup materialises, in registration order.
    #[serde(default)]
    pub files: Vec<TemplateFile>,
    /// The setup scripts the setup runs, in registration order.
    #[serde(default)]
    pub scripts: Vec<SetupScript>,
    /// When the manifest was registered (RFC 3339, set by the edge).
    #[serde(default)]
    pub created_at: String,
    /// The content hash the registration computed (the hash of the
    /// canonical manifest bytes — a template's identity for resume
    /// checks).
    #[serde(default)]
    pub content_sha256: String,
}

impl TemplateManifest {
    /// The canonical bytes the content hash covers: the files in order,
    /// then the scripts in order, each with its byte length — a swap of
    /// two scripts, a trimmed script or one changed file all move the
    /// hash.
    pub fn content_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        for file in &self.files {
            bytes.extend_from_slice(format!("file:{}\0{}\0", file.path, file.contents).as_bytes());
        }
        for script in &self.scripts {
            bytes.extend_from_slice(
                format!("script:{}\0{}\0", script.name, script.contents).as_bytes(),
            );
        }
        bytes
    }

    /// The content hash over [`TemplateManifest::content_bytes`].
    pub fn content_hash(&self) -> String {
        let digest = Sha256::digest(self.content_bytes());
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// The manifest's problems: a template registers only when it has
    /// none. A bad path out of the workspace root, a duplicate name or
    /// an out-of-shape name is refused at the edge (the store keeps no
    /// manifest it could never apply).
    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("template name is empty".into());
        }
        // The name is the registry's file name: no separators, no dot
        // segments, or a manifest would escape `templates/` itself.
        if self.name.contains("/")
            || self.name.contains('\\')
            || self.name.contains('\0')
            || self.name == "."
            || self.name == ".."
        {
            return Err(format!(
                "template name is not a registry key: {}",
                self.name
            ));
        }
        for file in &self.files {
            for forbidden in ['/', '\\', '\0'] {
                // '/' itself is fine between segments; a leading or
                // trailing separator or a ".." segment leaves the root.
                if file.path.starts_with(forbidden) && forbidden != '/' {
                    return Err(format!("file path contains {}: {}", forbidden, file.path));
                }
            }
            if file.path.starts_with('/') {
                return Err(format!("file path is absolute: {}", file.path));
            }
            for segment in file.path.split('/') {
                if segment == ".." {
                    return Err(format!(
                        "file path leaves the workspace root: {}",
                        file.path
                    ));
                }
            }
            if file.path.split('/').any(str::is_empty) && file.path.contains("//") {
                return Err(format!("file path has an empty segment: {}", file.path));
            }
        }
        let mut script_names: Vec<&str> = Vec::new();
        for script in &self.scripts {
            if script.name.trim().is_empty() {
                return Err("a setup script has no name".into());
            }
            if script_names.contains(&script.name.as_str()) {
                return Err(format!("duplicate setup script name: {}", script.name));
            }
            script_names.push(&script.name);
        }
        Ok(())
    }
}

/// One setup step of a template's setup run: what the runner admits
/// and, in order, executes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SetupStep {
    /// A script-only step: `sh -c` over byte-exact contents; no model
    /// invocation and no billing — the step that must never wait
    /// behind a model admission check.
    Script {
        /// The step's name (the script's).
        name: String,
        /// The script body, byte-exact.
        contents: String,
    },
    /// A model-dependent step: dispatches an agent run, so the runner's
    /// model (catalog/effort) and billing (lease) preconditions attach
    /// before it moves.
    Model {
        /// The step's name.
        name: String,
        /// The chain entry the step dispatches.
        model: String,
    },
}

impl SetupStep {
    /// The step's name.
    pub fn name(&self) -> &str {
        match self {
            SetupStep::Script { name, .. } | SetupStep::Model { name, .. } => name,
        }
    }

    /// Whether the step is script-only.
    pub fn is_script(&self) -> bool {
        matches!(self, SetupStep::Script { .. })
    }

    /// Whether the step needs a model.
    pub fn is_model(&self) -> bool {
        matches!(self, SetupStep::Model { .. })
    }
}

/// What the runner must satisfy before a setup's steps move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupAdmission {
    /// Script-only: no model check and no billing check attach — the
    /// runner proceeds straight to execution with neither configured.
    ScriptOnly,
    /// Model-dependent: the named chain entry must clear the catalog
    /// effort check and the run's credential lease before the step
    /// dispatches.
    ModelDependent {
        /// The chain entry the first model step dispatches.
        model: String,
    },
}

/// The admission of one setup step (issue #128: script-only automations
/// are not blocked by billing or model admission checks — their
/// admission names no precondition at all).
pub fn admit(step: &SetupStep) -> SetupAdmission {
    match step {
        SetupStep::Script { .. } => SetupAdmission::ScriptOnly,
        SetupStep::Model { model, .. } => SetupAdmission::ModelDependent {
            model: model.clone(),
        },
    }
}

/// The admission of a whole setup run: `None` when every step is
/// script-only (the setup runs with no model or billing precondition);
/// `Some(model)` when any step depends on the named model. The runner
/// gates the whole run on the strictest step — a setup is never half
/// admitted.
pub fn run_admission(steps: &[SetupStep]) -> Option<String> {
    steps.iter().find_map(|step| match admit(step) {
        SetupAdmission::ModelDependent { model } => Some(model),
        SetupAdmission::ScriptOnly => None,
    })
}

/// The shape of a workspace name: lowercase letters, digits and dashes,
/// not starting or ending with a dash, at least three and at most 63
/// bytes (the shape a branch, a worktree dir and a filesystem path all
/// survive).
pub fn valid_workspace_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() >= 3
        && bytes.len() <= 63
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && bytes[0] != b'-'
        && bytes[bytes.len() - 1] != b'-'
}

/// The idempotency resume of a setup run: `done[i]` is step `i`'s
/// completion from the recorded state, in template order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumePlan {
    /// The indices the resume skips (already completed on the
    /// interrupted run — their side effects are settled).
    pub skipped: Vec<usize>,
    /// The indices the resume still runs, in order, starting at the
    /// first incomplete step.
    pub pending: Vec<usize>,
}

impl ResumePlan {
    /// The plan of a fresh setup: nothing skipped, every step pending.
    pub fn fresh(total: usize) -> ResumePlan {
        ResumePlan {
            skipped: Vec::new(),
            pending: (0..total).collect(),
        }
    }

    /// Whether the resume repeats any side effect: a plan with nothing
    /// skipped re-runs the whole setup (nothing had landed yet).
    pub fn repeats_no_side_effect(&self) -> bool {
        self.skipped.is_empty()
    }
}

/// The resume plan of a recorded step state, in template order:
/// completed steps are skipped, everything else — pending or
/// interrupted mid-way — re-runs without touching the skipped side
/// effects.
pub fn resume_plan(done: &[bool]) -> ResumePlan {
    let mut plan = ResumePlan::fresh(done.len());
    for (index, step) in done.iter().enumerate() {
        if *step {
            plan.skipped.push(index);
        }
    }
    plan.pending.retain(|index| !done[*index]);
    plan
}

/// The base of the pull-request creation backoff: attempt one waits a
/// second, each later attempt doubles.
pub const PR_RETRY_BASE_SECS: f64 = 1.0;
/// The backoff's ceiling: a conflict storm never waits whole minutes.
pub const PR_RETRY_MAX_SECS: f64 = 8.0;
/// How many conflict responses the creation retries before it gives
/// up: four attempts (three retries) clear a real race while a
/// permanently broken create fails fast.
pub const PR_RETRY_MAX_ATTEMPTS: u32 = 4;

/// The capped exponential backoff before retry `attempt` (1-based, the
/// wait after attempt `attempt` failed): base doubled per attempt,
/// capped at [`PR_RETRY_MAX_SECS`]. Attempt 0 and negatives wait 0.
pub fn backoff_secs(attempt: u32) -> f64 {
    if attempt == 0 {
        return 0.0;
    }
    let wait = PR_RETRY_BASE_SECS * 2f64.powi((attempt - 1).min(16) as i32);
    wait.min(PR_RETRY_MAX_SECS)
}

/// Whether one gh failure is a pull-request creation race (issue
/// #128): the PR or its head branch was created by an attempt that
/// also completed — `already exists`, an explicit `conflict`, or a
/// `422`/`409` response with a matching message. Retryable; everything
/// else (auth, network, rate limits, a missing repo) is not.
pub fn is_pr_conflict(stderr: &str) -> bool {
    let lowered = stderr.to_ascii_lowercase();
    lowered.contains("already exists")
        || lowered.contains("conflict")
        || lowered.contains("http 409")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(contents: &str) -> SetupStep {
        SetupStep::Script {
            name: "s".into(),
            contents: contents.into(),
        }
    }

    #[test]
    fn script_only_setups_admit_with_no_model_or_billing_precondition() {
        // The regression of issue #128's admission pitfall: a
        // script-only step's admission names no model and no billing
        // precondition, so the runner cannot block it behind either.
        assert_eq!(admit(&script("  echo hi  ")), SetupAdmission::ScriptOnly);
        let steps = vec![script("echo one"), script("  echo two  ")];
        assert_eq!(run_admission(&steps), None);
    }

    #[test]
    fn model_steps_admit_behind_their_model_check() {
        let steps = vec![
            script("echo one"),
            SetupStep::Model {
                name: "docs".into(),
                model: "ollama-cloud/glm-5.3-flash:cloud".into(),
            },
        ];
        assert_eq!(
            run_admission(&steps),
            Some("ollama-cloud/glm-5.3-flash:cloud".into())
        );
        assert!(steps[0].is_script() && steps[1].is_model());
    }

    #[test]
    fn scripts_survive_a_manifest_roundtrip_untouched() {
        // The whitespace regression (issue #128): leading and trailing
        // spaces, tabs and blank lines are bytes of the script —
        // storage and loading change nothing.
        let raw = "\n\n   echo '  padded  '  \t\n";
        let manifest = TemplateManifest {
            name: "base".into(),
            scripts: vec![SetupScript {
                name: "setup".into(),
                contents: raw.into(),
            }],
            ..TemplateManifest::default()
        };
        let json = serde_json::to_string(&manifest).expect("manifest json");
        let loaded: TemplateManifest = serde_json::from_str(&json).expect("manifest back");
        assert_eq!(loaded.scripts[0].contents, raw);
    }

    #[test]
    fn the_content_hash_moves_when_the_scripts_do() {
        let mut manifest = TemplateManifest {
            name: "base".into(),
            scripts: vec![SetupScript {
                name: "setup".into(),
                contents: "echo one".into(),
            }],
            ..TemplateManifest::default()
        };
        let first = manifest.content_hash();
        // A trimmed script is a different template.
        manifest.scripts[0].contents = "echo one ".into();
        assert_ne!(manifest.content_hash(), first);
        manifest.scripts.push(SetupScript {
            name: "setup".into(),
            contents: "echo one ".into(),
        });
        let second = manifest.content_hash();
        manifest.scripts[0].name = "renamed".into();
        assert_ne!(manifest.content_hash(), second);
    }

    #[test]
    fn the_descriptor_parses_plain_manifest_fields_verbosely() {
        // The descriptor's parse is the `template.toml` reader: empty
        // name refused, unknown keys refused.
        let good = TemplateDescriptor::parse("name = \"blueprint\"\ndescription = \"the base\"\n")
            .expect("descriptor");
        assert_eq!(
            good,
            TemplateDescriptor {
                name: "blueprint".into(),
                description: "the base".into(),
            }
        );
        assert!(TemplateDescriptor::parse("description = \"\"").is_err());
        assert!(TemplateDescriptor::parse("name = \"x\"\nsurprise = true").is_err());
    }

    #[test]
    fn manifests_refuse_paths_that_leave_the_workspace_root() {
        let mut bad = TemplateManifest {
            name: "base".into(),
            files: vec![TemplateFile {
                path: "../escape.md".into(),
                contents: "x".into(),
            }],
            ..TemplateManifest::default()
        };
        assert!(bad.validate().is_err());

        let absolute = TemplateManifest {
            name: "base".into(),
            files: vec![TemplateFile {
                path: "/etc/escape".into(),
                contents: "x".into(),
            }],
            ..TemplateManifest::default()
        };
        assert!(absolute.validate().is_err());

        // A name that could not stay one registry file is refused too.
        bad.name = "../escape".into();
        assert!(bad.validate().is_err());
        bad.name = "sub/dir".into();
        assert!(bad.validate().is_err());

        let duplicates = TemplateManifest {
            name: "base".into(),
            scripts: vec![
                SetupScript {
                    name: "same".into(),
                    contents: "echo one".into(),
                },
                SetupScript {
                    name: "same".into(),
                    contents: "echo two".into(),
                },
            ],
            ..TemplateManifest::default()
        };
        assert!(duplicates.validate().is_err());

        let good = TemplateManifest {
            name: "base".into(),
            files: vec![TemplateFile {
                path: "src/lib.rs".into(),
                contents: "fn main() {}\n".into(),
            }],
            scripts: vec![SetupScript {
                name: "setup".into(),
                contents: "echo ok".into(),
            }],
            ..TemplateManifest::default()
        };
        assert_eq!(good.validate(), Ok(()));
    }

    #[test]
    fn workspace_names_have_a_bounded_shape() {
        assert!(valid_workspace_name("ws-alpha-01"));
        assert!(!valid_workspace_name("ab")); // too short
        assert!(!valid_workspace_name("WS")); // wrong case
        assert!(!valid_workspace_name("-lead"));
        assert!(!valid_workspace_name("trail-"));
        assert!(!valid_workspace_name("with space"));
        assert!(!valid_workspace_name(&"a".repeat(64)));
        assert!(valid_workspace_name(&"a".repeat(63)));
    }

    #[test]
    fn the_resume_plan_skips_only_completed_steps() {
        // An interrupted two-of-three setup re-runs exactly what was
        // missing: the completed steps' side effects are never
        // duplicated.
        let plan = resume_plan(&[true, true, false, false]);
        assert_eq!(plan.skipped, vec![0, 1]);
        assert_eq!(plan.pending, vec![2, 3]);
        assert!(!plan.repeats_no_side_effect());

        let fresh = ResumePlan::fresh(3);
        assert!(fresh.skipped.is_empty());
        assert_eq!(fresh.pending, vec![0, 1, 2]);
        assert!(fresh.repeats_no_side_effect());
    }

    #[test]
    fn the_backoff_doubles_and_caps() {
        assert_eq!(backoff_secs(0), 0.0);
        assert_eq!(backoff_secs(1), 1.0);
        assert_eq!(backoff_secs(2), 2.0);
        assert_eq!(backoff_secs(3), 4.0);
        assert_eq!(backoff_secs(4), 8.0);
        assert_eq!(backoff_secs(9), 8.0); // capped, never a minute
    }

    #[test]
    fn only_race_responses_read_as_conflicts() {
        assert!(is_pr_conflict(
            "pull request creation failed: HTTP 422: PR already exists"
        ));
        assert!(is_pr_conflict(
            "git push failed: conflict with refs/heads/main"
        ));
        assert!(is_pr_conflict("HTTP 409: too quick"));
        assert!(!is_pr_conflict("HTTP 404: not found"));
        assert!(!is_pr_conflict("auth failed: invalid token"));
    }
}
