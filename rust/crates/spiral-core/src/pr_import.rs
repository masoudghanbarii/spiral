//! spiral_core::pr_import — pull-request import with line owner
//! selection (issue #196).
//!
//! Items that arrive as pull requests instead of issues never had a
//! routing face: the definition names the lines (`[[target]]`) but
//! nothing mapped a PR onto one, so PR routing stayed manual. This
//! module is the pure half of the import both edges share (the CLI's
//! `spiral pr import` and the daemon's `POST /api/pr_import`):
//!
//!   - [`PrCandidate`], one open pull request as the import sees it;
//!   - [`select_line`], the owner's selection: the line the PR routes
//!     onto is named explicitly (or defaulted only when the definition
//!     declares exactly one line) and is validated to EXIST — a
//!     typo'd line is a named rejection, never a silent reroute;
//!   - [`ImportPlan`], the chosen mapping: the work item the trace
//!     store folds (`owner/repo#<pr>`), the line it carries and the
//!     rendered line-automation id stamp;
//!   - [`import_queued_span`], the import as a D4 span: a `queued`
//!     span carrying the line identity and the import attribution, so
//!     the state fold already understands it — the item enters at
//!     [`crate::state::ItemState::Queued`] exactly as the intake's own
//!     enqueues do.
//!
//! Pure: takes data and returns data — no I/O, no clock; time is
//! passed in (ADR-0001 D2).

use crate::factory::{render_line_template, Factory, Target};
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// One open pull request, as the fetch presents it. The identity is
/// the PR number under its repo — the work item the trace folds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PrCandidate {
    /// The pull request number.
    pub number: u64,
    /// The repository, `owner/name`.
    pub repo: String,
    /// The head branch the PR builds from.
    pub branch: String,
    /// The head SHA (pinned at import: the item's own record).
    pub head_sha: String,
    /// The title, display only.
    pub title: String,
    /// The author login.
    pub author: String,
}

/// Why an import refused its mapping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum ImportError {
    /// The owner chose a line the definition does not declare — the
    /// available lines ride the error, so every surface answers with
    /// the same choice list.
    UnknownLine { chosen: String, lines: Vec<String> },
    /// No line was named and the definition declares several — the
    /// owner's selection is the point, so an ambiguous definition
    /// never picks on its own. The lines ride the error.
    NoLineChosen { lines: Vec<String> },
    /// The chosen line's parameterized automation id could not render
    /// (a `{{parameter}}` the line does not supply). The stamp is
    /// refused, never half-rendered.
    UnrenderedAutomationId { message: String },
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportError::UnknownLine { chosen, lines } => {
                write!(
                    f,
                    "line {chosen:?} is not declared in the factory definition (lines: {})",
                    lines.join(", ")
                )
            }
            ImportError::NoLineChosen { lines } => write!(
                f,
                "no line named and the definition declares {} — choose one explicitly
                 (lines: {})",
                lines.len(),
                lines.join(", ")
            ),
            ImportError::UnrenderedAutomationId { message } => {
                write!(f, "line automation id: {message}")
            }
        }
    }
}

/// The import's plan: the chosen mapping, stamped (issue #196).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportPlan {
    /// The work item the trace store folds: `owner/repo#<pr>`, the
    /// item ref spelling every later span (run, verdict, merge) keeps.
    pub item: crate::span::ItemRef,
    /// The line (the definition's `owner/name` target) the PR routes
    /// onto — the owner's selection.
    pub line: String,
    /// The line's rendered automation id, the per-line stamp the
    /// parameterized template resolves to. `None` when the line stamps
    /// no automation id (the template is optional).
    pub line_automation_id: Option<String>,
}

/// The lines the definition declares, in file order — the choice list
/// every selection surface shows.
pub fn declared_lines(factory: &Factory) -> Vec<String> {
    factory
        .target
        .iter()
        .map(|target| target.repo.clone())
        .collect()
}

/// Resolve the owner's line selection (issue #196): `choice` names the
/// line by its `owner/name`; the definition must declare exactly that
/// target. `None` defaults only when the definition declares exactly
/// one line — one line, one answer; several lines need an owner's
/// pick, and the refusal names them all.
pub fn select_line<'a>(
    factory: &'a Factory,
    choice: Option<&str>,
) -> Result<&'a Target, ImportError> {
    let lines = declared_lines(factory);
    match choice {
        Some(chosen) => factory
            .target
            .iter()
            .find(|target| target.repo == chosen)
            .ok_or(ImportError::UnknownLine {
                chosen: chosen.to_string(),
                lines,
            }),
        None => {
            if lines.len() == 1 {
                Ok(&factory.target[0])
            } else {
                Err(ImportError::NoLineChosen { lines })
            }
        }
    }
}

/// Plan the import of one pull request onto the owner's chosen line
/// (issue #196): the item ref, the line, and the rendered automation
/// id — every refusal above is a named [`ImportError`], never a
/// default route. The rendering is the parameterization pitfall's
/// answer: the same template on two lines resolves through each
/// line's own `line` parameter, so two lines sharing one automation
/// configuration stamp two distinct ids.
pub fn plan_import(
    factory: &Factory,
    candidate: &PrCandidate,
    chosen_line: Option<&str>,
) -> Result<ImportPlan, ImportError> {
    let target = select_line(factory, chosen_line)?;
    let mut params: BTreeMap<String, String> = BTreeMap::new();
    params.insert("pr".to_string(), candidate.number.to_string());
    params.insert("branch".to_string(), candidate.branch.clone());
    let line_automation_id = match &target.line_automation_id {
        Some(template) => {
            params.insert("line".to_string(), target.repo.clone());
            Some(
                render_line_template(template, &params)
                    .map_err(|message| ImportError::UnrenderedAutomationId { message })?,
            )
        }
        None => None,
    };
    Ok(ImportPlan {
        item: crate::span::ItemRef {
            owner: owner_part(&candidate.repo).to_string(),
            repo: repo_part(&candidate.repo).to_string(),
            issue: candidate.number,
        },
        line: target.repo.clone(),
        line_automation_id,
    })
}

/// The `owner` half of an `owner/name` slug (validated upstream).
fn owner_part(repo: &str) -> &str {
    repo.split('/').next().unwrap_or(repo)
}

/// The `name` half of an `owner/name` slug (validated upstream).
fn repo_part(repo: &str) -> &str {
    repo.split('/').next_back().unwrap_or(repo)
}

/// The import's attribution (issue #106's fields on the span): the
/// import channel is the stable identity, the PR author the creator,
/// the PR itself the origin (the canonical item spelling).
fn apply_attribution(span: &mut crate::span::Span, candidate: &PrCandidate) {
    span.source_identity = Some("pr-import".to_string());
    span.source_label = Some("pr import".to_string());
    span.creator_identity = Some(candidate.author.clone());
}

/// The import as a D4 span (issue #196): a `queued` span — the state
/// fold's own enqueue spelling — carrying the line identity
/// (`attrs.line`, `attrs.line_automation_id`), the PR facts
/// (`pr`, `branch`, `head_sha`, `title`, `author`) and the import's
/// attribution. The fold accepts a work item seeded from a PR
/// unchanged: it enters at `Queued` exactly as the intake's enqueues
/// do, with the line stamp riding the first span so every later
/// surface (the fleet view, the API) reads where the item came from.
pub fn import_queued_span(
    plan: &ImportPlan,
    candidate: &PrCandidate,
    ts: &str,
    factory: &str,
) -> crate::span::Span {
    let mut attrs = Map::new();
    attrs.insert("pr".into(), Value::from(candidate.number));
    attrs.insert("branch".into(), Value::String(candidate.branch.clone()));
    attrs.insert("head_sha".into(), Value::String(candidate.head_sha.clone()));
    attrs.insert("author".into(), Value::String(candidate.author.clone()));
    attrs.insert("line".into(), Value::String(plan.line.clone()));
    if let Some(stamp) = &plan.line_automation_id {
        attrs.insert("line_automation_id".into(), Value::String(stamp.clone()));
    }
    let mut span = crate::span::Span::new(
        crate::span::span_id(
            "spiral",
            &format!(
                "import|{}|{}|{}",
                candidate.repo, candidate.number, candidate.head_sha
            ),
        ),
        ts.to_string(),
        Some(plan.item.clone()),
        None,
        crate::span::Stage::Intake,
        "queued",
        "spiral",
        factory,
        attrs,
    );
    span.origin_ticket = Some(plan.item.to_string());
    apply_attribution(&mut span, candidate);
    span
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A two-target definition both lines shared (pitfall a, issue
    /// #196): two lines, one parameterized line-automation-id template
    /// between them — the exact shape where a literal id would misroute
    /// the second line's work onto the first line's automations.
    fn two_line_factory() -> Factory {
        Factory::parse(
            "schema = 1\ntrusted_authors = [\"a\"]\n\
             [modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\n\
             improve = \"shadow\"\nintake = \"off\"\n\
             [promotion]\nafter = 5\n\
             [budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n\
             [models]\nchain = [\"m1\"]\n\
             [release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n\
             [improve]\nmax_open = 3\ntrial_items = 10\nmin_count = 1\nwindow_items = 30\n\
             every_hours = 24\n\
             [frozen]\npaths = []\n\
             [[target]]\nrepo = \"octo/alpha\"\ndefault_branch = \"main\"\n\
             release = \"tag\"\ncd = false\n\
             line_automation_id = \"build-{{line}}-{{pr}}\"\n\
             [[target]]\nrepo = \"octo/beta\"\ndefault_branch = \"main\"\n\
             release = \"tag\"\ncd = false\n\
             line_automation_id = \"build-{{line}}-{{pr}}\"\n",
        )
        .expect("the two-line test factory parses")
    }

    /// A one-target definition with no automation id at all.
    fn one_line_factory() -> Factory {
        Factory::parse(
            "schema = 1\ntrusted_authors = [\"a\"]\n\
             [modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\n\
             improve = \"shadow\"\nintake = \"off\"\n\
             [promotion]\nafter = 5\n\
             [budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n\
             [models]\nchain = [\"m1\"]\n\
             [release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n\
             [improve]\nmax_open = 3\ntrial_items = 10\nmin_count = 1\nwindow_items = 30\n\
             every_hours = 24\n\
             [frozen]\npaths = []\n\
             [[target]]\nrepo = \"octo/solo\"\ndefault_branch = \"main\"\n\
             release = \"tag\"\ncd = false\n",
        )
        .expect("the one-line test factory parses")
    }

    fn candidate(number: u64) -> PrCandidate {
        PrCandidate {
            number,
            repo: "octo/alpha".into(),
            branch: "feature/x".into(),
            head_sha: "abc123".into(),
            title: "the change".into(),
            author: "octocat".into(),
        }
    }

    #[test]
    fn selection_defaults_only_when_the_definition_declares_one_line() {
        // One line: the definition answers itself.
        let solo = one_line_factory();
        let target = select_line(&solo, None).expect("one line needs no pick");
        assert_eq!(target.repo, "octo/solo");

        // Two lines: no default — the owner's pick is the point.
        let both = two_line_factory();
        let error = select_line(&both, None).expect_err("two lines are ambiguous");
        assert!(
            matches!(error, ImportError::NoLineChosen { ref lines }
                if lines == &vec!["octo/alpha".to_string(), "octo/beta".to_string()]),
            "the ambiguity names the choice list: {error}"
        );

        // A typo is a refusal with the same list — never a reroute.
        let error = select_line(&both, Some("octo/wrong")).expect_err("unknown line");
        assert!(matches!(error, ImportError::UnknownLine { .. }), "{error}");
    }

    /// Pitfall a (issue #196): two lines SHARING one automation
    /// configuration (the same parameterized template) route to distinct
    /// lines through their own parameters — the ids render differently
    /// per line, so no automation misroutes onto the other line.
    #[test]
    fn two_lines_sharing_one_automation_config_route_distinctly() {
        let both = two_line_factory();
        let alpha = plan_import(&both, &candidate(9), Some("octo/alpha")).expect("alpha plans");
        let beta_pr = PrCandidate {
            repo: "octo/beta".into(),
            ..candidate(9)
        };
        let beta = plan_import(&both, &beta_pr, Some("octo/beta")).expect("beta plans");

        // Distinct lines and distinct stamps from one shared template.
        assert_eq!(alpha.line, "octo/alpha");
        assert_eq!(beta.line, "octo/beta");
        assert_eq!(
            alpha.line_automation_id.as_deref(),
            Some("build-octo/alpha-9")
        );
        assert_eq!(
            beta.line_automation_id.as_deref(),
            Some("build-octo/beta-9")
        );
        assert_ne!(alpha.line_automation_id, beta.line_automation_id);

        // The item refs fold under the PR's own repo.
        assert_eq!(alpha.item.to_string(), "octo/alpha#9");
        assert_eq!(beta.item.to_string(), "octo/beta#9");
    }

    /// An automation id whose placeholder does not resolve is a named
    /// refusal — never a half-rendered stamp.
    #[test]
    fn an_unrenderable_template_refuses_the_stamp() {
        let solo = one_line_factory();
        let _ = solo; // the factory shape is checked by parse above
        let mut both = two_line_factory();
        both.target[0].line_automation_id = Some(String::from("build-{{nope}}"));
        let error = plan_import(&both, &candidate(9), Some("octo/alpha"))
            .expect_err("{{nope}} does not render");
        assert!(
            matches!(error, ImportError::UnrenderedAutomationId { .. }),
            "the unrenderable stamp is refused by name: {error}"
        );
    }

    /// The import lands as a `queued` span (the fold's own enqueue
    /// spelling) with the line stamp and the import attribution riding
    /// it — an imported item enters at Queued exactly as the intake's
    /// events do.
    #[test]
    fn the_import_lands_a_queued_span_carrying_the_line_stamp() {
        let both = two_line_factory();
        let plan = plan_import(&both, &candidate(9), Some("octo/alpha")).expect("plans");
        let span = import_queued_span(&plan, &candidate(9), "2026-01-05T00:00:00Z", "fac1");

        assert_eq!(span.kind, "queued");
        assert_eq!(span.stage, crate::span::Stage::Intake);
        assert_eq!(span.ts, "2026-01-05T00:00:00Z");
        assert_eq!(span.factory, "fac1");
        assert_eq!(
            span.item.as_ref().map(|item| item.to_string()).as_deref(),
            Some("octo/alpha#9")
        );
        assert_eq!(span.attrs["pr"], serde_json::json!(9));
        assert_eq!(span.attrs["branch"], serde_json::json!("feature/x"));
        assert_eq!(span.attrs["head_sha"], serde_json::json!("abc123"));
        assert_eq!(span.attrs["author"], serde_json::json!("octocat"));
        assert_eq!(span.attrs["line"], serde_json::json!("octo/alpha"));
        assert_eq!(
            span.attrs["line_automation_id"],
            serde_json::json!("build-octo/alpha-9")
        );
        // The import attribution (issue #106's fields): the channel is
        // the import, the PR author the creator, the PR the origin.
        assert_eq!(span.source_identity.as_deref(), Some("pr-import"));
        assert_eq!(span.source_label.as_deref(), Some("pr import"));
        assert_eq!(span.creator_identity.as_deref(), Some("octocat"));
        assert_eq!(span.origin_ticket.as_deref(), Some("octo/alpha#9"));

        // A line without a template stamps no automation id at all.
        let solo = one_line_factory();
        let pr = PrCandidate {
            repo: "octo/solo".into(),
            ..candidate(9)
        };
        let plain = plan_import(&solo, &pr, None).expect("plans");
        let span = import_queued_span(&plain, &pr, "", "");
        assert!(span.attrs.get("line_automation_id").is_none());
    }
}
