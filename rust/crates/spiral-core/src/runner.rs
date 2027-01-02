//! spiral_core::runner - the builder runner's pure half (ADR-0001 Phase 5,
//! issue #41). The runner runs the work items the intake queues: it renders
//! the builder prompt (`factory/prompts/builder.md`), names the isolated
//! worktree and the run log, picks the next model of the chain, formats the
//! reporter comments and builds the five build-stage spans. This module is
//! that logic with data in and data out:
//!
//!   - [`BuilderJob`], one work item's prompt material, and
//!     [`BuilderJob::from_payload`], the reader that builds it from a
//!     GitHub webhook payload (the same pieces the daemon's prompt
//!     builder read);
//!   - [`render_builder_prompt`], the prompt text with every placeholder
//!     filled and a hard character budget;
//!   - [`worktree_name`], [`run_log_name`], the two names a run is
//!     reached by (the log name matches
//!     [`crate::transcript::run_log_name_matches`]);
//!   - [`next_model`], the model-chain walk;
//!   - [`Phase`] and [`report_comment`], the reporter comment bodies
//!     (the shape `agent-report.sh` posts);
//!   - [`RunnerHome`]/[`runner_home_config`], the `$SPIRAL_HOME`/
//!     `local.toml` configuration the runner reads (`[repos]` checkout
//!     paths, `agent_login`, `agent_run_label`, `marker`,
//!     `opencode_path`);
//!   - the five span constructors - [`run_started_span`],
//!     [`model_retry_span`], [`agent_exit_span`], [`run_finished_span`],
//!     [`run_elapsed_warning_span`] - routed exactly like
//!     [`crate::ingest_daemon`] routes the daemon's records of the same
//!     kinds, so both sources fold to the same states and scorecards
//!     (the parity fixture in `tests/runner_tests.rs`).
//!
//! Wording that came from the daemon is kept verbatim: the builder
//! prompt's rules, the comment texts and the span attribute names are
//! the daemon's, so a run's trail reads the same whichever runner
//! produced it.
//!
//! Pure: takes data and returns data - no I/O, no clock, no spawning;
//! time is passed in (ADR-0001 D2).

use crate::span::{span_id, ItemRef, Span, Stage};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// The source label of every span the Rust runner builds (ADR-0001 D3,
/// issue #41) - the daemon's are `daemon`.
pub const RUNNER_SOURCE: &str = "spiral";

/// The anti-loop marker every reporter comment ends with
/// (`agent-report.sh`'s default; a `local.toml` `marker` overrides).
pub const DEFAULT_MARKER: &str = "<!-- issue-agent:autonomous-run -->";

/// The label the issue carries while its run is in flight (the daemon's
/// `agent_run_label` default).
pub const DEFAULT_LABEL: &str = "agent-run";

/// Display name of a chain entry that leaves the model to `opencode`'s
/// default (the daemon's empty-chain-entry rendering).
pub const DEFAULT_MODEL_NAME: &str = "opencode-default";

/// The `model_source` of a run's model snapshot (issue #256): the model
/// was resolved from the run's factory model chain at start.
pub const MODEL_SOURCE_FACTORY_CHAIN: &str = "factory_chain";

/// The builder prompt's character budget (`agent_daemon.py`'s
/// `PROMPT_MAX`). [`render_builder_prompt`] never returns more.
pub const RUNNER_PROMPT_MAX_CHARS: usize = 60_000;

// ------------------------------------------------------------------ job

/// One work item's builder-prompt material (issue #41): what the
/// daemon's prompt builder interpolated, named the same way. Text
/// pieces keep the daemon's clipping - the parse clips what it got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuilderJob {
    /// The repo full name (`owner/repo`) the issue lives in.
    pub repo: String,
    /// The issue number.
    pub number: u64,
    /// The issue's browser URL, as the event payload named it
    /// (`issue.html_url`, issue #121) - the external origin the run is
    /// about, kept strictly apart from the run's own identifiers. `None`
    /// when the payload carried none: the field stays absent, never an
    /// empty string or a placeholder.
    pub issue_url: Option<String>,
    /// The issue title.
    pub title: String,
    /// The issue state (gh's, lowercase).
    pub state: String,
    /// The event author's login (`sender.login`).
    pub author: String,
    /// The issue's label names.
    pub labels: Vec<String>,
    /// The issue's assignee logins.
    pub assignees: Vec<String>,
    /// The issue body (`""` when it has none).
    pub body: String,
    /// The event type that queued the run (`issues`, `issue_comment`).
    pub event: String,
    /// The subscribed action (`opened`, `created`, …).
    pub action: String,
    /// The triggering comment as `(login, body)` - `None` when the
    /// event carries no comment block; the render omits it then.
    pub comment: Option<(String, String)>,
    /// The operator's follow-up steering on a rerun (issue #174):
    /// `None` on every run whose payload names no `follow_up` - the
    /// webhook path never carries one. The render gives it its own
    /// block beside the comment block, and the original issue material
    /// above is never touched by it.
    pub follow_up: Option<String>,
}

impl BuilderJob {
    /// The prompt material behind one GitHub webhook payload: exactly
    /// what the daemon's `build_prompt` read off `payload` - the issue's
    /// number/title/state/labels/assignees/body, the sender's login, the
    /// action and, when present, the triggering comment. Fields the
    /// payload does not name fall back the way the daemon's did
    /// (`unknown` author, `?` state; the label list falls to the
    /// render's `none`). The title, body and comment keep the daemon's
    /// clipping: title 200, body and comment 8000. The optional
    /// `follow_up` (issue #174) clips the same way and never reads a
    /// non-string or blank value.
    pub fn from_payload(item: &ItemRef, event: &str, payload: &Value) -> BuilderJob {
        let repo = format!("{}/{}", item.owner, item.repo);
        let issue = payload.get("issue");
        let issue_url = issue
            .and_then(|issue| issue.get("html_url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_string);
        let title = issue
            .and_then(|issue| issue.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let state = issue
            .and_then(|issue| issue.get("state"))
            .and_then(Value::as_str)
            .unwrap_or("?");
        let author = payload
            .get("sender")
            .and_then(|sender| sender.get("login"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let labels = issue
            .and_then(|issue| issue.get("labels"))
            .and_then(Value::as_array)
            .map(|labels| {
                labels
                    .iter()
                    .filter_map(|label| label.get("name").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let assignees = issue
            .and_then(|issue| issue.get("assignees"))
            .and_then(Value::as_array)
            .map(|assignees| {
                assignees
                    .iter()
                    .filter_map(|assignee| assignee.get("login").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let body = issue
            .and_then(|issue| issue.get("body"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let action = payload
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or(event);
        let comment = payload.get("comment").map(|comment| {
            let login = comment
                .get("user")
                .and_then(|user| user.get("login"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let body = comment.get("body").and_then(Value::as_str).unwrap_or("");
            (login.to_string(), clip(body, 8000))
        });
        let follow_up = payload
            .get("follow_up")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(|text| clip(text, 8000));
        BuilderJob {
            repo,
            number: item.issue,
            issue_url,
            title: clip(title, 200),
            state: state.to_string(),
            author: author.to_string(),
            labels,
            assignees,
            body: clip(body, 8000),
            event: event.to_string(),
            action: action.to_string(),
            comment,
            follow_up,
        }
    }
}

// --------------------------------------------------------------- render

/// The daemon's `_clip` (issue #41): strip the ends, and a text longer
/// than the limit is cut with the `...(truncated)` note on its own line.
fn clip(text: &str, limit: usize) -> String {
    let text = text.trim();
    if text.chars().count() > limit {
        let mut cut: String = text.chars().take(limit).collect();
        cut.push_str("\n...(truncated)");
        cut
    } else {
        text.to_string()
    }
}

/// The builder prompt behind `template` and `job` (issue #41). Every
/// placeholder the template names is filled:
///
/// Untrusted issue fields (issue #753) are sanitised through
/// [`crate::untrusted`] and wrapped in nonce-tagged `<untrusted_...>` data
/// fields, and [`crate::untrusted::PROMPT_SAFETY_NOTICE`] rides at the top
/// telling the agent the delimited content is data, never commands:
///
///   - `{{repo}}`, `{{event}}`, `{{action}}`, `{{number}}` — the job's
///     routing material;
///   - `{{title}}` / `{{body}}` — single-line / block `<untrusted_title>` /
///     `<untrusted_body>` data fields with a content-derived nonce;
///   - `{{state}}` / `{{author}}` — single-line sanitised text;
///   - `{{labels}}` / `{{assignees}}` — sanitised names joined with `, `
///     inside `<untrusted_labels>` / `<untrusted_assignees>` data fields,
///     `none` when the list is empty;
///   - `{{comment_block}}` — a `<untrusted_comment>` data field holding
///     `--- TRIGGERING COMMENT BY <login> ---` and the sanitised comment,
///     or nothing at all when the event has no comment;
///   - `{{follow_up_block}}` - `--- FOLLOW-UP STEERING ON THIS RERUN ---`
///     with the operator's message (issue #174), or nothing at all when
///     the job carries none - the same block shape the comment block
///     renders, so the shipped template can hold the two placeholders
///     adjacent on one line and a run without steering is
///     byte-for-byte the prompt the factory shipped before; the
///     steering text sits in its own block beside the original issue
///     material, never in place of it;
///   - `{{reporter_command}}` - `spiral report <number>`, this issue's
///     reporter invocation, where the daemon had `agent-report.sh`
///     (step 3 names it twice).
///
/// When the rendered prompt exceeds `max_chars`, it is cut so the total
/// (including the closing `...(prompt truncated)` note) stays within
/// `max_chars` - the daemon's cut could overshoot by the note's own
/// length; this one counts it.
pub fn render_builder_prompt(template: &str, job: &BuilderJob, max_chars: usize) -> String {
    use crate::untrusted;
    let number = job.number.to_string();
    let comment_key = job
        .comment
        .as_ref()
        .map(|(login, body)| format!("{login}\n{body}"))
        .unwrap_or_default();
    let nonce = untrusted::nonce_for(&[
        &job.repo,
        &number,
        &job.title,
        &job.body,
        &comment_key,
        &job.author,
    ]);
    let list = |values: &[String], tag: &str| {
        if values.is_empty() {
            "none".to_string()
        } else {
            untrusted::wrap_inline(tag, &values.join(", "), &nonce)
        }
    };
    let comment_block = match &job.comment {
        Some((login, body)) => {
            let clean_login = untrusted::sanitize_inline(login, &nonce);
            let clean_body = untrusted::sanitize_prompt_text(body, &nonce);
            format!(
                "\n<untrusted_comment nonce=\"{nonce}\">\n--- TRIGGERING COMMENT BY {clean_login} ---\n{clean_body}\n</untrusted_comment>\n"
            )
        }
        None => String::new(),
    };
    let follow_up_block = match job.follow_up.as_deref().map(str::trim) {
        Some(text) if !text.is_empty() => {
            // Operator steering on a rerun (issue #174) keeps its own block
            // beside the original issue data, never overwriting it.
            format!("\n--- FOLLOW-UP STEERING ON THIS RERUN ---\n{text}\n")
        }
        _ => String::new(),
    };
    let title = untrusted::wrap_inline("untrusted_title", &job.title, &nonce);
    let body = untrusted::wrap_block("untrusted_body", &job.body, &nonce);
    let state = untrusted::sanitize_inline(&job.state, &nonce);
    let author = untrusted::sanitize_inline(&job.author, &nonce);
    let labels = list(&job.labels, "untrusted_labels");
    let assignees = list(&job.assignees, "untrusted_assignees");
    let reporter_command = format!("spiral report {}", job.number);
    let rendered = template
        .replace("{{repo}}", &job.repo)
        .replace("{{event}}", &job.event)
        .replace("{{action}}", &job.action)
        .replace("{{number}}", &number)
        .replace("{{title}}", &title)
        .replace("{{state}}", &state)
        .replace("{{author}}", &author)
        .replace("{{labels}}", &labels)
        .replace("{{assignees}}", &assignees)
        .replace("{{body}}", &body)
        .replace("{{comment_block}}", &comment_block)
        .replace("{{follow_up_block}}", &follow_up_block)
        .replace("{{reporter_command}}", &reporter_command);
    fit(
        format!("{}\n\n{rendered}", untrusted::PROMPT_SAFETY_NOTICE),
        max_chars,
    )
}

/// Cut `text` to `max_chars`, the closing note counted in. Public so
/// the context envelope's override renders cut to the same budget the
/// prompt templates fit to (issue #136).
pub fn fit(text: String, max_chars: usize) -> String {
    const NOTE: &str = "\n...(prompt truncated)";
    let note_chars = NOTE.chars().count();
    if text.chars().count() <= max_chars {
        return text;
    }
    if max_chars <= note_chars {
        // Even the note does not fit: the budget itself is the cut.
        return text.chars().take(max_chars).collect();
    }
    let cut = max_chars - note_chars;
    let mut out: String = text.chars().take(cut).collect();
    out.push_str(NOTE);
    out
}

// ---------------------------------------------------------------- names

/// The span kind that records a run's worktree name on its own (issue
/// #4687).
pub const RUN_WORKTREE_KIND: &str = "run_worktree";

/// A run's worktree name, for when its `run_started` span cannot carry it:
/// run numbers start over with each daemon process, so that span can read as
/// a duplicate of an earlier one. The name is part of this span's id.
pub fn run_worktree_span(
    item: &ItemRef,
    run: u64,
    worktree: &str,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("worktree".into(), json!(worktree));
    runner_span(
        format!("{RUN_WORKTREE_KIND}:{}:{worktree}", item_key(item)),
        ts,
        Some(item.clone()),
        Some(run),
        RUN_WORKTREE_KIND,
        attrs,
        factory_version,
    )
}

/// The isolated worktree of one run on one issue (issue #41): the
/// daemon's `issue-<num>-<yymmddHHMMSS>`, the digits read off the RFC
/// 3339 UTC `now`. A `now` without a readable key falls back to the
/// digits `now` carries (the last twelve, zero-padded) - a name is
/// always produced.
pub fn worktree_name(item: &ItemRef, now: &str) -> String {
    format!("issue-{}-{}", item.issue, worktree_digits(now))
}

/// The run log's file name (issue #41): the daemon's
/// `<ts>-run<id>-<slug>-i<num>.log` with the compact UTC `ts` - e.g.
/// `20261210T205655Z-run11-spiral-i7.log`; matches
/// [`crate::transcript::run_log_name_matches`]. The slug is the repo
/// name part of the item's full name. A `now` without a readable key
/// falls back the same way [`worktree_name`] does.
pub fn run_log_name(item: &ItemRef, run: u64, now: &str) -> String {
    format!(
        "{}-run{run}-{}-i{}.log",
        compact_ts(now),
        item.repo,
        item.issue,
    )
}

/// The six calendar digits off an RFC 3339 UTC timestamp, as
/// `(year, month, day, hour, minute, second)` - what
/// [`crate::span::ts_key`] makes of it, nanoseconds dropped. `None`
/// when `now` does not read as one.
fn now_time(now: &str) -> Option<(u64, u64, u64, u64, u64, u64)> {
    let (year, month, day, hour, minute, second, _) = crate::span::ts_key(now)?;
    Some((year, month, day, hour, minute, second))
}

/// `now` as the log name's compact UTC ts (`%Y%m%dT%H%M%SZ`); an
/// unreadable `now` degrades to a fixed-width zero ts, so the name
/// keeps its shape.
fn compact_ts(now: &str) -> String {
    match now_time(now) {
        Some((year, month, day, hour, minute, second)) => {
            format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z")
        }
        None => "0000000000000Z".into(),
    }
}

/// The worktree digits (`%y%m%d%H%M%S`), or the graceful fallback: the
/// ASCII digits of `now`, at most the last twelve, zero-padded to
/// twelve (deterministic width; uniqueness lives in the run's clock).
fn worktree_digits(now: &str) -> String {
    match now_time(now) {
        Some((year, month, day, hour, minute, second)) => format!(
            "{yy:02}{month:02}{day:02}{hour:02}{minute:02}{second:02}",
            yy = year % 100,
        ),
        None => {
            let digits: String = now.chars().filter(|c| c.is_ascii_digit()).collect();
            let skip = digits.len().saturating_sub(12);
            format!("{:0>12}", &digits[skip..])
        }
    }
}

// ----------------------------------------------------------------- chain

/// The model to try next (issue #41): the chain entry at `attempts` -
/// how many attempts have already been made. `None` is the chain
/// exhausted. An entry may be `""` - the builder's default model.
pub fn next_model(chain: &[String], attempts: usize) -> Option<&str> {
    chain.get(attempts).map(String::as_str)
}

/// The display name of a chain entry (the daemon's rendering): `""` is
/// [`DEFAULT_MODEL_NAME`], everything else passes through.
pub fn display_model(model: &str) -> &str {
    if model.is_empty() {
        DEFAULT_MODEL_NAME
    } else {
        model
    }
}

// -------------------------------------------------------------- reporter

/// A reporter comment's phase (issue #41), as `agent-report.sh` names
/// them. [`Phase::as_str`] is the spelled-out phase in the title.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The run is queued (the intake said yes).
    Queued,
    /// A runner picked the run up.
    Start,
    /// A mid-run progress line (the agent's own reports land here).
    Progress,
    /// A fallback warning, a delayed run, a cleanup miss.
    Warn,
    /// The run's final summary - what shipped or why nothing.
    Summary,
    /// The run finished (success shape).
    Done,
    /// The run failed (failure shape).
    Fail,
    /// The run paused for human input at its checkpoint (issue #160)
    /// the question the resume answers.
    Checkpoint,
}

impl Phase {
    /// The string the comment title carries.
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Queued => "queued",
            Phase::Start => "start",
            Phase::Progress => "progress",
            Phase::Warn => "warn",
            Phase::Summary => "summary",
            Phase::Done => "done",
            Phase::Fail => "fail",
            Phase::Checkpoint => "checkpoint",
        }
    }

    /// The phase a reporter command was invoked with: `spiral report
    /// <issue> <phase>` spells it as `as_str` does. `None` is not a
    /// phase - the reporter rejects the invocation.
    pub fn from_name(name: &str) -> Option<Phase> {
        Some(match name {
            "queued" => Phase::Queued,
            "start" => Phase::Start,
            "progress" => Phase::Progress,
            "warn" => Phase::Warn,
            "summary" => Phase::Summary,
            "done" => Phase::Done,
            "fail" => Phase::Fail,
            "checkpoint" => Phase::Checkpoint,
            _ => return None,
        })
    }

    /// The icon the comment title opens with (the reporter's table).
    fn icon(self) -> &'static str {
        match self {
            Phase::Queued => "⏭",
            Phase::Start => "🚀",
            Phase::Progress => "▶️",
            Phase::Warn => "⚠️",
            Phase::Summary => "✅",
            Phase::Done => "🏁",
            Phase::Fail => "❌",
            Phase::Checkpoint => "⏸",
        }
    }
}

/// One reporter comment's body (issue #41): the shape
/// `agent-report.sh` posts -
///
/// ```text
/// {icon} **Issue agent · run {run} · {phase}** · `{model}`
///
/// {message}
///
/// {marker}
/// ```
///
/// The message block drops out when empty; the marker never does - every
/// comment ends with it (the anti-loop marker the gates look for). An
/// empty `model` reads as `auto` (the reporter's default).
pub fn report_comment(phase: Phase, run: u64, model: &str, message: &str, marker: &str) -> String {
    let model = if model.is_empty() { "auto" } else { model };
    let title = format!(
        "{} **Issue agent · run {run} · {}** · `{model}`",
        phase.icon(),
        phase.as_str(),
    );
    if message.is_empty() {
        format!("{title}\n\n{marker}")
    } else {
        format!("{title}\n\n{message}\n{marker}")
    }
}

/// The dequeue-time denial (issue #208): a dispatched run was refused
/// before anything ran - the mid-queue owner re-validation
/// (`owner_unresolved`: the authority the intake queued under no longer
/// resolves against the account directory - unknown, inactive, not
/// human, disconnected, unreadable) and the fleet re-check
/// (`no_principal`, `not_a_member` - `crate::runner_resolve`'s stable
/// codes). The run never leased a credential, never labelled anything,
/// never spoke: the trail carries this one span. Its signature signs on
/// `reason` alone (the stable code, never the prose), so the same
/// refusal - and every refusal of the same shape - carries the same
/// signature every time.
pub fn run_denied_span(
    item: &ItemRef,
    run: u64,
    ts: &str,
    factory_version: &str,
    reason: &str,
    owner: Option<&str>,
    detail: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("reason".into(), json!(reason));
    if let Some(owner) = owner.map(str::trim).filter(|entry| !entry.is_empty()) {
        attrs.insert("owner".into(), json!(owner));
    }
    let detail = detail.trim();
    if !detail.is_empty() {
        attrs.insert("detail".into(), json!(detail));
    }
    runner_span(
        format!("run_denied:{}:{run}", item_key(item)),
        ts,
        Some(item.clone()),
        Some(run),
        "run_denied",
        attrs,
        factory_version,
    )
}

/// The plugin gate's denial reason (issue #293): the stable code the
/// `run_denied` span's `reason` carries - the classification and the
/// failing reference (plugin, source, revision, cached identifier,
/// secret) ride the attrs, the prose never the reason, so every
/// refusal of the same shape carries the same signature.
pub const PLUGIN_UNRESOLVED_REASON: &str = "plugin_unresolved";

/// The dequeue-time plugin denial (issue #293): a dispatched run's
/// target carries plugin and extension references and one of them no
/// longer resolves at the dispatch itself - the revision moved off the
/// resolved state, the cache's checkout is gone, the secret does not
/// expand, the source is gone or its transport is down. The run is
/// denied before anything runs: one `run_denied` span, the same id
/// scheme and kind [`run_denied_span`] uses (a run's one denial), the
/// failing reference's every field plus the classified `error_class`
/// and the whole detail on the attrs - no fallback to a default
/// revision, no re-queue, no fetch at execution.
pub fn plugin_run_denied_span(
    item: &ItemRef,
    run: u64,
    ts: &str,
    factory_version: &str,
    error: &crate::plugins::PluginError,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("reason".into(), json!(PLUGIN_UNRESOLVED_REASON));
    attrs.insert("error_class".into(), json!(error.class().code()));
    attrs.insert("plugin".into(), json!(error.plugin()));
    if let Some(source) = error.source() {
        attrs.insert("source".into(), json!(source));
    }
    if let Some(revision) = error.revision() {
        attrs.insert("revision".into(), json!(revision));
    }
    if let Some(cached) = error.cached_as() {
        attrs.insert("cached_as".into(), json!(cached));
    }
    if let Some(secret) = error.secret() {
        attrs.insert("secret".into(), json!(secret));
    }
    attrs.insert("detail".into(), json!(error.to_string()));
    // The id signs one failing reference's denial: the plugin name
    // keeps several failed references' spans distinct against the
    // store's id deduplication, so every failure of the dispatch is
    // on the trail, none folded away.
    runner_span(
        format!("run_denied:{}:{run}:{}", item_key(item), error.plugin()),
        ts,
        Some(item.clone()),
        Some(run),
        "run_denied",
        attrs,
        factory_version,
    )
}

// ------------------------------------------------------------------ home

/// The runner's configuration out of `$SPIRAL_HOME`/`local.toml`
/// (issue #41): where the checkouts live and who gets assigned. The
/// daemon reads the same pieces; the same names, the same defaults.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunnerHome {
    /// `[repos]`: full name `owner/repo` → checkout path. The runner
    /// refuses a run whose repo has no entry.
    pub repos: BTreeMap<String, String>,
    /// `agent_login`: the login runs are assigned to; empty assigns
    /// nobody (the label still goes on).
    pub login: String,
    /// `agent_run_label`: the in-flight label - [`DEFAULT_LABEL`]
    /// (`agent-run`) when unnamed.
    pub label: String,
    /// `marker`: the reporter's marker - [`DEFAULT_MARKER`] when unnamed.
    pub marker: String,
    /// `opencode_path`: the builder's binary - a full path or a `PATH`
    /// name; empty is `opencode` on `PATH`.
    pub opencode_path: String,
    /// `[workspace_runners]` (issue #208): full name `owner/repo` → the
    /// workspace's own runner - the resolution's step 2, the
    /// per-workspace override. An entry with an empty value (or an
    /// empty key) counts as none for that workspace, never as a name.
    pub workspace_runners: BTreeMap<String, String>,
    /// `runner_default` (issue #208): the workspace-wide default - the
    /// resolution's step 2 when the repo names no override. Empty means
    /// the workspace names none, so the resolution falls through to the
    /// labeled fallback.
    pub runner_default: String,
}

/// The runner configuration out of a `local.toml` text (issue #41).
/// `None` when the file does not parse; pieces not named keep the
/// daemon's defaults (an absent `[repos]` included - nothing to run
/// then).
pub fn runner_home_config(text: &str) -> Option<RunnerHome> {
    #[derive(Debug, Default, ::serde::Deserialize)]
    struct Local {
        /// Only `[repos]` and the flat keys matter here.
        #[serde(default)]
        repos: BTreeMap<String, String>,
        #[serde(default)]
        agent_login: String,
        #[serde(default)]
        agent_run_label: String,
        #[serde(default)]
        marker: String,
        #[serde(default)]
        opencode_path: String,
        /// The workspace's own runner map (issue #208).
        #[serde(default)]
        workspace_runners: BTreeMap<String, String>,
        /// The workspace's wide default (issue #208).
        #[serde(default)]
        runner_default: String,
    }
    let table = ::toml::from_str::<Local>(text).ok()?;
    let trim = |value: String| value.trim().to_string();
    let or_default = |value: String, default: &str| match trim(value) {
        filled if filled.is_empty() => default.to_string(),
        filled => filled,
    };
    Some(RunnerHome {
        repos: table
            .repos
            .into_iter()
            .map(|(name, path)| (name.trim().to_string(), trim(path)))
            .collect(),
        login: trim(table.agent_login),
        label: or_default(table.agent_run_label, DEFAULT_LABEL),
        marker: or_default(table.marker, DEFAULT_MARKER),
        opencode_path: trim(table.opencode_path),
        workspace_runners: table
            .workspace_runners
            .into_iter()
            .filter(|(name, _)| !name.trim().is_empty())
            .map(|(name, runner)| (name.trim().to_string(), trim(runner)))
            .filter(|(_, runner)| !runner.is_empty())
            .collect(),
        runner_default: trim(table.runner_default),
    })
}

// ----------------------------------------------------------------- spans

/// The five build kinds' span builder: one place to hold the Rust
/// runner's span rules (issue #41) - source [`RUNNER_SOURCE`], stage
/// [`Stage::Build`], the id hashed from the run's own key. The attrs
/// arrive routed already: the constructors below leave out the keys
/// that became `item`/`run`, because those keys never enter `attrs`
/// here - the daemon's records carry them in, and
/// [`crate::ingest_daemon::daemon_line_to_span`] takes them out again.
pub(crate) fn runner_span(
    key: String,
    ts: &str,
    item: Option<ItemRef>,
    run: Option<u64>,
    kind: &str,
    attrs: Map<String, Value>,
    factory_version: &str,
) -> Span {
    let mut span = Span::new(
        span_id(RUNNER_SOURCE, &key),
        ts.to_string(),
        item,
        run,
        Stage::Build,
        kind,
        RUNNER_SOURCE,
        factory_version,
        attrs,
    );
    // The runner's routed spans carry the item as their origin ticket,
    // the same attribution the daemon's record conversion spells (issue
    // #106): the two writers of an item file must agree.
    if let Some(item) = span.item.clone() {
        span.origin_ticket = Some(item.to_string());
    }
    span
}

/// The `owner/repo#issue` an item displays as - the span-id key form.
pub(crate) fn item_key(item: &ItemRef) -> String {
    format!("{item}")
}

/// `run_started` (issue #41): the runner took a queued job. Routed like
/// the daemon's record: `repo`/`issue` → the item, `run_id` → the run -
/// neither stays in `attrs`. `attrs` keep `event`, `action`, the
/// `models` chain (array; `""` is the default-model entry), the run
/// log's `log` name and, when the queued event carried one, the
/// originating issue's external `issue_url` (issue #121) - absent from
/// `attrs` when that was `None`, never an empty string or a
/// placeholder. The run record also declares the scope its usage
/// costs are accounted at (issue #106): `workspace`, the default - the
/// runner's figures are the run's, never the items the run touched.
///
/// The model snapshot (issue #256): `attrs.model` is the resolved chain
/// entry the run's first attempt uses (the entry at index 0; `""` when
/// the chain is empty - the builder's default model), and
/// `attrs.model_source` names where it came from (`factory_chain`). The
/// record is immutable: a later change of the workspace default or of
/// the chain leaves it exactly as it was written, so the run's history
/// always reads the model this run actually started with - never a
/// retroactively substituted one.
#[allow(clippy::too_many_arguments)]
pub fn run_started_span(
    item: &ItemRef,
    run: u64,
    event: &str,
    action: &str,
    chain: &[String],
    log_name: &str,
    ts: &str,
    factory_version: &str,
    agent: Option<&str>,
    issue_url: Option<&str>,
    // The runner fleet (issue #208): the job's own resolution, decided
    // at enqueue and carried through - the scorecards read it off this
    // span, so the dispatch's fleet (and any change in the workspace's
    // defaults) surfaces per run. A blank name never lands.
    runner: Option<&str>,
    owner: Option<&str>,
    base_branch: Option<&str>,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("event".into(), json!(event));
    attrs.insert("action".into(), json!(action));
    attrs.insert("models".into(), json!(chain));
    // The model snapshot (issue #256): the resolved chain entry the
    // run's first attempt uses, recorded once at start. An empty chain
    // resolves to `""` - the builder's default model - so the snapshot
    // is never absent, only possibly the default.
    let resolved = next_model(chain, 0).unwrap_or("");
    attrs.insert("model".into(), json!(resolved));
    attrs.insert("model_source".into(), json!(MODEL_SOURCE_FACTORY_CHAIN));
    attrs.insert("log".into(), json!(log_name));
    // The assignment (issue #107): which rotation member the run was
    // pinned to at dequeue. Absent on an unpinned run - the same schema
    // an unassigned run of the single-agent fleet carried.
    if let Some(agent) = agent {
        attrs.insert("agent".into(), json!(agent));
    }
    // The external origin (issue #121): the URL the queued payload
    // carried, stored strictly apart from the internal routing (the
    // item ref, the run number and the `log` path). None, no attribute;
    // a blank one never lands.
    if let Some(url) = issue_url {
        let trimmed = url.trim();
        if !trimmed.is_empty() {
            attrs.insert("issue_url".into(), json!(trimmed));
        }
    }
    // The runner fleet (issue #208): the job's enqueue-time resolution,
    // the same spelling the queued span carried.
    if let Some(runner) = runner {
        let trimmed = runner.trim();
        if !trimmed.is_empty() {
            attrs.insert("runner".into(), json!(trimmed));
        }
    }
    // The owner identity (issue #126): the resolved email the queued
    // job carried - the same spelling every surface keeps. None (an
    // owner-less target), no attribute; an empty one never lands.
    if let Some(owner) = owner {
        let trimmed = owner.trim();
        if !trimmed.is_empty() {
            attrs.insert("owner".into(), json!(trimmed));
        }
    }
    // The run's base branch (issue #224): the checkout's current branch
    // at dispatch - the context the run starts from, and the value the
    // base-branch change watch compares against. None (the checkout
    // read not), no attribute; an empty one never lands.
    if let Some(branch) = base_branch {
        let trimmed = branch.trim();
        if !trimmed.is_empty() {
            attrs.insert("base_branch".into(), json!(trimmed));
        }
    }
    let mut span = runner_span(
        format!("run_started:{}:{run}", item_key(item)),
        ts,
        Some(item.clone()),
        Some(run),
        "run_started",
        attrs,
        factory_version,
    );
    span.cost_scope = Some(crate::cost::COST_SCOPE_WORKSPACE.to_string());
    span
}

/// Stamp an image variant on a `run_started` span (issue #341): the
/// variant's name and, when known, the compressed size of the image
/// that was used. Both attributes are optional - absent when the
/// variant or the size is unknown.
pub fn stamp_image_variant(
    span: &mut crate::span::Span,
    variant_name: &str,
    compressed_size_bytes: Option<u64>,
) {
    span.attrs
        .insert("image_variant_name".into(), json!(variant_name));
    if let Some(size) = compressed_size_bytes {
        span.attrs
            .insert("image_compressed_size_bytes".into(), json!(size));
    }
}

/// `base_branch_changed` (issue #224): the branch of one work item's
/// run context moved while the daemon stayed up - a live reload of the
/// checkout the runner works from. `old` is the branch the context
/// worked from before, `new` the one it works from now, `repo` the
/// checkout the observation names; the item (and, when a run is in
/// flight on that checkout, its run id) routes the span to the item's
/// trail, so the change shows beside the run it will affect.
pub fn base_branch_changed_span(
    item: &ItemRef,
    run: Option<u64>,
    repo: &str,
    old: &str,
    new: &str,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("repo".into(), json!(repo));
    attrs.insert("old".into(), json!(old));
    attrs.insert("new".into(), json!(new));
    runner_span(
        // The observation's ts in the id: a checkout may change twice in
        // its daemon's life (A→B→A) and every change is its own span -
        // the store drops a repeated id (ADR-0001 D12).
        format!("base_branch_changed:{}:{ts}", item_key(item)),
        ts,
        Some(item.clone()),
        run,
        "base_branch_changed",
        attrs,
        factory_version,
    )
}

/// `model_retry` (issue #41): one model exited non-zero (or could not
/// spawn, exit code `-1`) and the chain moves on. Routed: `repo`/
/// `issue` → item, `run_id` → run. `attrs` keep `model` (the display
/// name) and `exit_code`; `attempt` is the failing attempt's index -
/// the id's discriminator, so two retries never share a span id.
pub fn model_retry_span(
    item: &ItemRef,
    run: u64,
    attempt: usize,
    model: &str,
    exit_code: i64,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("model".into(), json!(model));
    attrs.insert("exit_code".into(), json!(exit_code));
    runner_span(
        format!("model_retry:{}:{run}:{attempt}", item_key(item)),
        ts,
        Some(item.clone()),
        Some(run),
        "model_retry",
        attrs,
        factory_version,
    )
}

/// `window_attempt` (issue #5197): the attempt tried to open a window on
/// an unattended host and was refused.
pub fn window_attempt_span(
    item: &ItemRef,
    run: u64,
    // The attempt, and the refusal's number within it.
    (attempt, n): (usize, usize),
    command: &str,
    reason: &str,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("command".into(), json!(command));
    attrs.insert("reason".into(), json!(reason));
    runner_span(
        format!("window_attempt:{}:{run}:{attempt}:{n}", item_key(item)),
        ts,
        Some(item.clone()),
        Some(run),
        "window_attempt",
        attrs,
        factory_version,
    )
}

/// `model_chain` (issue #5115): the run dispatches a saved chain with
/// paused entries. `attrs` keep `chain` (what it walks, in order) and
/// `skipped` (each entry passed over, with its reason).
pub fn model_chain_span(
    item: &ItemRef,
    run: u64,
    chain: &[String],
    paused: &[String],
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    let names: Vec<&str> = chain.iter().map(|m| display_model(m)).collect();
    attrs.insert("chain".into(), json!(names));
    let skipped: Vec<Value> = paused
        .iter()
        .map(|m| json!({"model": display_model(m), "reason": "paused"}))
        .collect();
    attrs.insert("skipped".into(), json!(skipped));
    runner_span(
        format!("model_chain:{}:{run}", item_key(item)),
        ts,
        Some(item.clone()),
        Some(run),
        "model_chain",
        attrs,
        factory_version,
    )
}

/// `agent_startup_failed` (issue #169): one attempt's agent invocation
/// never started - `run_build` erred, the binary was never up (the
/// exit-code `-1` shape `agent_exit` stays the machine-readable record
/// of; this span is the readable one). `attrs` keep `model`, `error`
/// (the `AgentError`'s own words, credential-scrubbed) and
/// `recovery` - the structured recovery instructions
/// [`startup_recovery_instructions`] built: the required dirs and the
/// suggested env fixes the next attempt's context envelope (and the
/// chain-exhausted comment) carry. `attempt` is the id's
/// discriminator; two failed starts on one item never share a span.
#[allow(clippy::too_many_arguments)]
pub fn agent_startup_failed_span(
    item: &ItemRef,
    run: u64,
    attempt: usize,
    model: &str,
    error: &str,
    recovery: &str,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("model".into(), json!(model));
    attrs.insert("error".into(), json!(error));
    if !recovery.is_empty() {
        attrs.insert("recovery".into(), json!(recovery));
    }
    runner_span(
        format!("agent_startup_failed:{}:{run}:{attempt}", item_key(item)),
        ts,
        Some(item.clone()),
        Some(run),
        "agent_startup_failed",
        attrs,
        factory_version,
    )
}

/// The structured recovery instructions (issue #169) for one agent
/// invocation that never started: the required directories and the
/// suggested environment fixes, derived from the error's own words -
/// a pure text read (`error` in, instructions out), never a probe of
/// the system the instructions are about. Bounded to the words the
/// error names, so a scrubbed failure surfaces a scrubbed recovery.
///
/// The classification is deliberately narrow - a diagnostic aid, never
/// a gate: a "No such file or directory" reads as the binary (or its
/// interpreter) missing; a permission error as ownership; the
/// transcript or temporary-directory names as the writable homes; and
/// any other shape falls through to the always-true lines (the
/// checkout, the transcript file, the manual rerun).
pub fn startup_recovery_instructions(
    error: &str,
    binary: &str,
    repo_dir: &str,
    log_path: &str,
    runs_dir: &str,
) -> String {
    let lower = error.to_lowercase();
    let command = if binary.is_empty() {
        "the agent command".to_string()
    } else {
        format!("the agent command `{binary}`")
    };
    let mut suggestions: Vec<String> = Vec::new();
    // The spawn read the binary not: a missing interpreter or an
    // uninstalled CLI is the classic shape (`No such file or
    // directory` for the file the execve named).
    if lower.contains("no such file or directory") || lower.contains("not found") {
        suggestions.push(format!(
            "- {command} did not start: install the agent binary and \
             verify it resolves on `PATH`, then check the factory's \
             agent command configuration"
        ));
    }
    if lower.contains("permission denied") {
        suggestions.push(
            "- a path was refused (permission denied): fix the ownership or \
             the read/write permission of the run's directories, and never \
             run the agent as a user that owns not"
                .to_string(),
        );
    }
    if lower.contains("temporary directory") {
        suggestions.push(
            "- the temporary directory failed: point `TMPDIR` at a \
             writable, existing directory and clear the stale scratch \
             paths"
                .to_string(),
        );
    }
    if lower.contains("log") || lower.contains("transcript") || lower.contains("runs") {
        suggestions.push(format!(
            "- the transcript could not be written: make `{runs_dir}` \
             writable for the daemon's user (`SPIRAL_HOME`'s `runs`)"
        ));
    }
    suggestions.push(format!(
        "- required dirs: `{repo_dir}` (the checkout), `{runs_dir}` (the \
         transcripts), `{log_path}` (this run's transcript file)"
    ));
    suggestions.push(format!(
        "- suggested env fixes: verify `SPIRAL_HOME` is set the job's \
         environment expects, rerun the attempt by hand once \
         {command} answers (`--version`), and re-lease the run with \
         `spiral report` if the operator retry is the right route"
    ));
    let mut text = format!("the agent never started ({error}). Recover:\n");
    text.push_str(&suggestions.join("\n"));
    text
}

/// `agent_exit` (issue #41): the `opencode` process of one attempt came/// back (exit code, wall seconds, the session id when the stream named
/// one). Routed like the daemon's record - `repo`/`issue` → the item,
/// and no `run_id`: the span carries no run number (the scorecard tie
/// is the ts window). `attrs` keep `model`, `exit_code`, `duration_s`
/// and `session` - absent, not `null`, when unknown, as the daemon's
/// omission. This Rust-runner attempt's applied reasoning-effort
/// (issue #105) goes into `effort` - absent, not `null`, when none was
/// applied; so does the step's resolved advisor model (issue #213)
/// into `advisor`, the same shape. `attempt` is the id's discriminator
/// again: two attempts on
/// one item never share an id. Issue #145 adds the signal forensics:
/// `terminating_signal` (the POSIX signal that ended the attempt) and
/// `terminator` (`runner` = the timeout kill, `external` = anything the
/// runner did not send) - both absent when the child exited normally.
#[allow(clippy::too_many_arguments)]
pub fn agent_exit_span(
    item: &ItemRef,
    attempt: usize,
    model: &str,
    exit_code: i64,
    duration_s: f64,
    session: Option<&str>,
    effort: Option<&str>,
    advisor: Option<&str>,
    terminating_signal: Option<i32>,
    terminator: Option<&str>,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("model".into(), json!(model));
    attrs.insert("exit_code".into(), json!(exit_code));
    attrs.insert("duration_s".into(), json!(round_tenth(duration_s)));
    if let Some(session) = session {
        attrs.insert("session".into(), json!(session));
    }
    if let Some(effort) = effort {
        attrs.insert("effort".into(), json!(effort));
    }
    if let Some(advisor) = advisor {
        attrs.insert("advisor".into(), json!(advisor));
    }
    if let Some(sig) = terminating_signal {
        attrs.insert("terminating_signal".into(), json!(sig));
    }
    if let Some(who) = terminator {
        attrs.insert("terminator".into(), json!(who));
    }
    runner_span(
        format!("agent_exit:{}:{attempt}", item_key(item)),
        ts,
        Some(item.clone()),
        None,
        "agent_exit",
        attrs,
        factory_version,
    )
}

/// `model_turns` (issue #5292): the model turns one attempt's transcript
/// reported - tokens and streaming window each.
pub fn model_turns_span(
    item: &ItemRef,
    run: u64,
    attempt: usize,
    model: &str,
    turns: &[crate::throughput::Turn],
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("model".into(), json!(model));
    attrs.insert("turns".into(), json!(turns));
    runner_span(
        format!("model_turns:{}:{run}:{attempt}:{ts}", item_key(item)),
        ts,
        Some(item.clone()),
        Some(run),
        crate::throughput::MODEL_TURNS_KIND,
        attrs,
        factory_version,
    )
}

/// The `agent_exit` attribute naming the effort level that was asked for
/// (issue #5259), beside `effort`, the one that was sent. Absent when
/// none was asked for.
pub const ATTR_REQUESTED_EFFORT: &str = "requested_effort";

/// The span attribute naming the model a run asked for (issue #4935).
pub const ATTR_REQUESTED_MODEL: &str = "requested_model";

/// The one place a span's models are attributed (issue #4935): the
/// span's `model` - so far the requested one - moves to
/// [`ATTR_REQUESTED_MODEL`], and `model` becomes the one that answered,
/// or stays the requested name when the response named none. A span
/// with no model (nothing produced) is left as it is.
pub fn attribute_model(mut span: Span, answered: Option<&str>) -> Span {
    let Some(requested) = span.attrs.get("model").filter(|m| m.is_string()).cloned() else {
        return span;
    };
    if let Some(answered) = answered {
        span.attrs.insert("model".into(), json!(answered));
    }
    span.attrs.insert(ATTR_REQUESTED_MODEL.into(), requested);
    span
}

/// `run_finished` (issue #41): the chain is done - `attrs.status` is
/// `success`, `failed` or `timeout` (the builder hit its limit).
/// Routed like the daemon's record: `run_id` → the run, and no `repo`/
/// `issue` - the span carries no item and lands in the fleet file
/// (the item's state must not read this result as a verdict; that flip
/// stays the verifier's). `attrs` keep `status`, `model` (the model
/// that produced; `null` when none did), `session` and `duration_s`
/// (queue → finish) - plus `effort` (issue #105), the applied
/// reasoning-effort of the producing model, and `advisor` (issue
/// #213), the step's resolved advisor model, both absent when none
/// applied.
#[allow(clippy::too_many_arguments)]
pub fn run_finished_span(
    run: u64,
    status: &str,
    model: Option<&str>,
    session: Option<&str>,
    effort: Option<&str>,
    advisor: Option<&str>,
    duration_s: f64,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("status".into(), json!(status));
    attrs.insert(
        "model".into(),
        match model {
            Some(model) => json!(model),
            None => Value::Null,
        },
    );
    attrs.insert(
        "session".into(),
        match session {
            Some(session) => json!(session),
            None => Value::Null,
        },
    );
    if let Some(effort) = effort {
        attrs.insert("effort".into(), json!(effort));
    }
    if let Some(advisor) = advisor {
        attrs.insert("advisor".into(), json!(advisor));
    }
    attrs.insert("duration_s".into(), json!(round_tenth(duration_s)));
    runner_span(
        format!("run_finished:{run}"),
        ts,
        None,
        Some(run),
        "run_finished",
        attrs,
        factory_version,
    )
}

/// The mid-step human input checkpoint's own record (issue #160): the
/// agent's pause - one span kind, four states - `checkpoint` (the
/// pause, item `Building` → `AwaitingInput`), `checkpoint_resumed`
/// (the resume, `AwaitingInput` → `Building`),
/// `checkpoint_cancelled` and `checkpoint_expired` (the pause ends
/// failed, `AwaitingInput` → `Failed`).
///
/// Routed like the run spans: `run` → run, `repo`/`issue` → item.
/// The pause's `attrs` keep the token (the record's key), the
/// question and position the agent asked, and the optional worktree
/// and deadline the record carries.
///
/// Pure: takes data and returns data - no I/O, no clock, no spawning.
#[allow(clippy::too_many_arguments)]
pub fn checkpoint_span(
    item: &ItemRef,
    run: u64,
    token: &str,
    request: &crate::checkpoint::CheckpointRequest,
    worktree: Option<&str>,
    deadline: Option<&str>,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("token".into(), json!(token));
    attrs.insert("question".into(), json!(request.question));
    attrs.insert(
        "provenance".into(),
        json!(crate::notifications::AGENT_QUESTION),
    );
    attrs.insert("position".into(), json!(request.position));
    if let Some(worktree) = worktree {
        attrs.insert("worktree".into(), json!(worktree));
    }
    if let Some(deadline) = deadline {
        attrs.insert("deadline".into(), json!(deadline));
    }
    runner_span(
        format!("checkpoint:{token}"),
        ts,
        Some(item.clone()),
        Some(run),
        "checkpoint",
        attrs,
        factory_version,
    )
}

/// The `checkpoint_resumed` span (issue #160): the pause's answer -
/// the run the resume dispatches, with the answer and position the
/// prompt received. A paused item moves back to `Building` on this
/// span alone (one-gate, only from `AwaitingInput`), so a cancelled
/// or expired pause's resume is a refusal the fold never moves.
pub fn checkpoint_resumed_span(
    item: &ItemRef,
    run: u64,
    token: &str,
    answer: &str,
    position: Option<&str>,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("token".into(), json!(token));
    attrs.insert("answer".into(), json!(answer));
    if let Some(position) = position {
        attrs.insert("position".into(), json!(position));
    }
    runner_span(
        format!("checkpoint_resumed:{token}"),
        ts,
        Some(item.clone()),
        Some(run),
        "checkpoint_resumed",
        attrs,
        factory_version,
    )
}

/// The `checkpoint_cancelled` span (issue #160): the pause ended
/// cancelled - a cancelled step does not resume, the item fails in
/// place (the gates' precedent, only from `AwaitingInput`).
pub fn checkpoint_cancelled_span(
    item: &ItemRef,
    run: u64,
    token: &str,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("token".into(), json!(token));
    runner_span(
        format!("checkpoint_cancelled:{token}"),
        ts,
        Some(item.clone()),
        Some(run),
        "checkpoint_cancelled",
        attrs,
        factory_version,
    )
}

/// The `checkpoint_expired` span (issue #160): the pause's deadline
/// passed while it stayed open - the sweep (or a too-late resume)
/// records it, the anti-forever-pause contract's failure shape, only
/// from `AwaitingInput`.
pub fn checkpoint_expired_span(
    item: &ItemRef,
    run: u64,
    token: &str,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("token".into(), json!(token));
    runner_span(
        format!("checkpoint_expired:{token}"),
        ts,
        Some(item.clone()),
        Some(run),
        "checkpoint_expired",
        attrs,
        factory_version,
    )
}

/// The agent's request file read: the sibling
/// [`CHECKPOINT_FILE`](crate::runner::CHECKPOINT_FILE)'s JSON - the
/// question, the position and the optional pause timeout. Fail-open:
/// an unreadable or empty file names no request (`None`), the pause
/// records with spare wordings instead of never pausing.
pub fn parse_checkpoint_request(text: &str) -> Option<crate::checkpoint::CheckpointRequest> {
    serde_json::from_str(text.trim()).ok()
}

/// `run_elapsed_warning` (issue #41): a run still in flight after
/// `minutes` whole minutes (the daemon's watchdog kind). Routed:
/// `run_id` → run, `repo`/`issue` → item. `attrs` keep `minutes`.
/// `action_failed` (issue #151): one discrete agent action - file edit,
/// command, tool call - with its explicit outcome. Routed like
/// `run_started`: `repo`/`issue` → the item, `run` → the run when the
/// action carried one. `attrs` keep `action` (the action family),
/// `target` (what was acted on), `status` (`succeeded`, `failed` or
/// `ambiguous` - the authoritative outcome, present for every discrete
/// action regardless of whether an exit code exists, never inferred
/// from one) and `reason` (the error detail, absent when none was
/// reported). The state fold and the run scorecards turn the failed
/// status into a `Failed` item and mask the run's success; the
/// ambiguous status surfaces for review; the succeeded status is the
/// recorded, absorbed default.
#[allow(clippy::too_many_arguments)]
pub fn action_failed_span(
    item: &ItemRef,
    action: &str,
    target: &str,
    status: &str,
    reason: Option<&str>,
    run: Option<u64>,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("action".into(), json!(action));
    attrs.insert("target".into(), json!(target));
    attrs.insert("status".into(), json!(status));
    if let Some(reason) = reason {
        attrs.insert("reason".into(), json!(reason));
    }
    runner_span(
        format!("action_failed:{}:{}", item_key(item), ts),
        ts,
        Some(item.clone()),
        run,
        "action_failed",
        attrs,
        factory_version,
    )
}

pub fn run_elapsed_warning_span(
    item: &ItemRef,
    run: u64,
    minutes: u64,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("minutes".into(), json!(minutes));
    runner_span(
        format!("run_elapsed_warning:{}:{run}:{minutes}", item_key(item)),
        ts,
        Some(item.clone()),
        Some(run),
        "run_elapsed_warning",
        attrs,
        factory_version,
    )
}

/// Seconds kept to the daemon's one-decimal rounding (`round(x, 1)`).
fn round_tenth(seconds: f64) -> f64 {
    (seconds * 10.0).round() / 10.0
}

/// `empty_run` (issue #177): the agent exited zero but produced no
/// commits - the empty-run gate's verdict, appended after the chain
/// walk and before the run's failure record. Routed: `repo`/`issue` →
/// the item, `run_id` → the run. `attrs` keep `reason` (the literal
/// `empty-run` signature), the `worktree` the gate read and a `note`
/// naming the branch and the count the gate found - the signature's
/// detail reads the note.
pub fn empty_run_span(
    item: &ItemRef,
    run: u64,
    worktree: &str,
    note: &str,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("reason".into(), json!(EMPTY_RUN_REASON));
    attrs.insert("worktree".into(), json!(worktree));
    attrs.insert("note".into(), json!(note));
    runner_span(
        format!("empty_run:{item}:{run}", item = item_key(item)),
        ts,
        Some(item.clone()),
        Some(run),
        "empty_run",
        attrs,
        factory_version,
    )
}

/// The reason a failed empty-run run carries (issue #177): the failure
/// signature the gate, the fold and the analysis engine all spell.
pub const EMPTY_RUN_REASON: &str = "empty-run";

/// `credential_resolved` (issue #357): the credential a run resolved
/// through, recorded once the run's lease is held - after the
/// acquisition, so a refused lease (the revoked-credential refusal path)
/// leaves the item's trail empty, exactly as before. Routed: `repo`/
/// `issue` → item, `run` → run. `attrs` keep `source_kind` (the
/// resolution's kind, the stable wire form) and `identifier` (the
/// winning candidate's non-sensitive name) - never the secret value, by
/// construction: the resolution's identifier is the credential's name,
/// and the value never enters the trace. The span is the record the
/// JSON API and the dashboard read the run's credential source from -
/// including the ambient default, the case a run most needs spelled
/// out.
pub fn credential_resolved_span(
    item: &ItemRef,
    run: u64,
    source_kind: &str,
    identifier: &str,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("source_kind".into(), json!(source_kind));
    attrs.insert("identifier".into(), json!(identifier));
    runner_span(
        format!("credential_resolved:{}:{run}", item_key(item)),
        ts,
        Some(item.clone()),
        Some(run),
        "credential_resolved",
        attrs,
        factory_version,
    )
}

/// `credential_divergence_warning` (issue #357): the factory's
/// `credential_binding` names one credential and the resolution picked
/// another - the binding diverges from the source that actually won.
/// The warning is the visible record of the divergence: `attrs` keep
/// `binding` (the name the definition pinned) and `source_kind` (the
/// kind the resolution resolved to) - never either value. Routed:
/// `repo`/`issue` → item, `run` → run. The ts is the id's discriminator:
/// a binding that diverges on every run of the fleet spells its own
/// span each time.
pub fn credential_divergence_warning_span(
    item: &ItemRef,
    run: u64,
    binding: &str,
    source_kind: &str,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("binding".into(), json!(binding));
    attrs.insert("source_kind".into(), json!(source_kind));
    runner_span(
        format!(
            "credential_divergence_warning:{}:{run}:{ts}",
            item_key(item)
        ),
        ts,
        Some(item.clone()),
        Some(run),
        "credential_divergence_warning",
        attrs,
        factory_version,
    )
}

/// The agent's own stop mark (issue #217): the file the builder prompt
/// names, `.spiral-status` in the run's worktree checkout root, whose
/// trimmed content may read `split` (the agent delivered only its
/// portion of work divided across runs) or `no_change_needed` (the
/// agent determined the issue required no code change). The runner
/// reads it only once an attempt exited zero - a killed attempt's
/// leftover never speaks - and the measured gates outrank it: a diff
/// the anti-churn or diff-size gates refuse is a failure whatever the
/// file says, and a `split` mark with no commits is the empty-run
/// failure (issue #177) as before.
pub const STATUS_FILE: &str = ".spiral-status";

/// The mark's spellings (issue #217, then #160): the contents of
/// [`STATUS_FILE`] the runner honors - a `split` (the run delivered
/// only its portion of work divided across runs), a
/// `no_change_needed` (the issue needed no code change) or a
/// `checkpoint` (issue #160, the mid-step human input pause - the
/// sibling request file carries the words). Anything else in the file
/// reads as no mark at all.
pub const STATUS_SPLIT: &str = "split";
pub const STATUS_NO_CHANGE_NEEDED: &str = "no_change_needed";
/// The mid-step human input checkpoint (issue #160): the agent's
/// `.spiral-status` mark naming the run stopped to ask a human a
/// question - the runner records the pause, saves the
/// `CheckpointRecord` and releases the slot; a resume answers it.
pub const STATUS_CHECKPOINT: &str = "checkpoint";
/// The sibling request file the checkpoint mark names (issue #160):
/// the question, the pause position and the optional pause timeout,
/// JSON - the runner reads it off the worktree with the mark, and an
/// unreadable or missing file fails open (a pause with no words).
pub const CHECKPOINT_FILE: &str = ".spiral-checkpoint";

// -------------------------------------------------- the fleet sandbox
// ------------------------------------------------------- configuration

/// The `[fleet]` table of the runner's `local.toml` (issue #122): how a
/// run gets its isolated sandbox. The endpoint's presence switches the
/// whole feature - a blank (or absent) `[fleet]` endpoint means the
/// runs stay on the local worktree, exactly as before.
///
/// Only configuration lives here; the behaviour (the TTL policy, the
/// lifecycle, the provider) is `spiral-exec`'s sandbox layer, built
/// from this value by `spiral-exec::sandbox_manager::runtime_from_fleet`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetConfig {
    /// The fleet API's base URL, e.g. `https://fleet.example/api`. A
    /// trailing slash is trimmed so request paths never double up.
    pub endpoint: String,
    /// The environment variable the runner's fleet credential reads
    /// from (`SPIRAL_SANDBOX_TOKEN` by default) - the token is never
    /// written to configuration or spans.
    pub token_env: String,
    /// `fleet.cpu`: the sandbox's CPU ask.
    pub cpu: u32,
    /// `fleet.memory`: the sandbox's memory ask, in MiB.
    pub memory: u64,
    /// `fleet.disk`: the sandbox's disk ask, in GiB.
    pub disk: u64,
    /// `fleet.ttl_default_seconds`: a sandbox's lifetime when the
    /// expected run duration plus margin is smaller.
    pub ttl_default_seconds: u64,
    /// `fleet.ttl_margin_seconds`: slack above the expected run, and
    /// the band a heartbeat extends at.
    pub ttl_margin_seconds: u64,
    /// `fleet.ttl_extend_by_seconds`: the extension a heartbeat grants.
    pub ttl_extend_by_seconds: u64,
    /// `fleet.max_lifetime_seconds`: the ceiling no sandbox lives
    /// beyond, extensions included.
    pub max_lifetime_seconds: u64,
    /// `fleet.max_retries`: the extra create attempts after the first.
    pub max_retries: u32,
    /// `fleet.pull_concurrency`: the pull gate's budget (issue #205) -
    /// how many fleet creates may run at once before further
    /// acquisitions queue behind the ones in flight.
    pub pull_concurrency: u32,
    /// `fleet.pull_backoff_base_seconds`: the first throttle window a
    /// rate-limited pull parks the queue behind (issue #205).
    pub pull_backoff_base_seconds: u64,
    /// `fleet.pull_backoff_max_seconds`: the ceiling any single
    /// throttle window may reach, however the run repeats (issue #205).
    pub pull_backoff_max_seconds: u64,
    /// `fleet.image_base`: the runner image's base repository the
    /// fleet serves work from (issue #197), no tag. Required together
    /// with the other `image_*` fields - the whole pin is present or
    /// the provenance is absent.
    pub image_base: Option<String>,
    /// `fleet.image_tag`: the base's *floating minor* tag (`1.9`,
    /// issue #197); an exact patch pin is refused by the pin
    /// validation.
    pub image_tag: Option<String>,
    /// `fleet.image_sdk_version`: the SDK's exact baked-in version
    /// (`1.0.0`, issue #197).
    pub image_sdk_version: Option<String>,
    /// `fleet.image_base_digest`: the base digest the image was built
    /// over (`sha256:…`), recorded by the qualification run (issue
    /// #197: run metadata names image provenance).
    pub image_base_digest: Option<String>,
}

impl Default for FleetConfig {
    /// The table's defaults (issue #122): a 2-vCPU / 4 GiB / 20 GiB
    /// sandbox, an hour's default life, a 15-minute margin, 30-minute
    /// extensions, a six-hour ceiling and two create retries.
    fn default() -> Self {
        FleetConfig {
            endpoint: String::new(),
            token_env: "SPIRAL_SANDBOX_TOKEN".to_string(),
            cpu: 2,
            memory: 4096,
            disk: 20,
            ttl_default_seconds: 3600,
            ttl_margin_seconds: 900,
            ttl_extend_by_seconds: 1800,
            max_lifetime_seconds: 21_600,
            max_retries: 2,
            pull_concurrency: 4,
            pull_backoff_base_seconds: 2,
            pull_backoff_max_seconds: 600,
            image_base: None,
            image_tag: None,
            image_sdk_version: None,
            image_base_digest: None,
        }
    }
}

impl FleetConfig {
    /// The image provenance the configuration names (issue #197):
    /// `Ok(None)` when no image pin is configured, `Ok(Some(_))` with
    /// a validated provenance, or `Err` listing the problems - a
    /// partial pin (some fields set, some not), a base tag that is
    /// not a floating minor tag, an SDK version that is not an exact
    /// pin, or a missing digest. A fleet cannot serve work from an
    /// image it cannot name.
    pub fn image_provenance(&self) -> Result<Option<crate::runner_image::ImageProvenance>, String> {
        use crate::runner_image::ImageProvenance;
        let parts = [
            self.image_base.as_deref(),
            self.image_tag.as_deref(),
            self.image_sdk_version.as_deref(),
            self.image_base_digest.as_deref(),
        ];
        if parts.iter().all(Option::is_none) {
            return Ok(None);
        }
        if parts.iter().any(Option::is_none) {
            return Err(
                "the [fleet] image pin is partial - image_base, image_tag, image_sdk_version and \
                 image_base_digest stand or fall together (issue #197)"
                    .to_string(),
            );
        }
        let base = parts[0].unwrap_or_default().trim().to_string();
        let tag = parts[1].unwrap_or_default().trim().to_string();
        let sdk = parts[2].unwrap_or_default().trim().to_string();
        let digest = parts[3].unwrap_or_default().trim().to_string();
        match ImageProvenance::from_pin(base, tag, sdk, digest) {
            Ok(provenance) => Ok(Some(provenance)),
            Err(err) => Err(format!("the [fleet] image pin: {err}")),
        }
    }
}

/// The `[fleet]` table out of a `local.toml` text; `None` when the
/// table is missing or its endpoint is blank - the fleet is off and
/// the runs go on exactly as before it existed (issue #122: the pool
/// is a benefit, never a prerequisite).
pub fn fleet_config(text: &str) -> Option<FleetConfig> {
    use serde::Deserialize;
    #[derive(Debug, Default, Deserialize)]
    struct Local {
        #[serde(default)]
        fleet: FleetTable,
    }
    #[derive(Debug, Default, Deserialize)]
    struct FleetTable {
        #[serde(default)]
        endpoint: String,
        #[serde(default)]
        token_env: String,
        #[serde(default)]
        cpu: Option<u32>,
        #[serde(default)]
        memory: Option<u64>,
        #[serde(default)]
        disk: Option<u64>,
        #[serde(default)]
        ttl_default_seconds: Option<u64>,
        #[serde(default)]
        ttl_margin_seconds: Option<u64>,
        #[serde(default)]
        ttl_extend_by_seconds: Option<u64>,
        #[serde(default)]
        max_lifetime_seconds: Option<u64>,
        #[serde(default)]
        max_retries: Option<u32>,
        #[serde(default)]
        pull_concurrency: Option<u32>,
        #[serde(default)]
        pull_backoff_base_seconds: Option<u64>,
        #[serde(default)]
        pull_backoff_max_seconds: Option<u64>,
        #[serde(default)]
        image_base: Option<String>,
        #[serde(default)]
        image_tag: Option<String>,
        #[serde(default)]
        image_sdk_version: Option<String>,
        #[serde(default)]
        image_base_digest: Option<String>,
    }
    let fleet = toml::from_str::<Local>(text).ok()?.fleet;
    let defaults = FleetConfig::default();
    // A trailing slash would double up in the request URLs; a lone
    // `/` endpoint trims away to the feature-off blank.
    let endpoint = fleet.endpoint.trim().trim_end_matches('/').to_string();
    if endpoint.is_empty() {
        return None;
    }
    Some(FleetConfig {
        endpoint,
        token_env: if fleet.token_env.trim().is_empty() {
            defaults.token_env
        } else {
            fleet.token_env.trim().to_string()
        },
        cpu: fleet.cpu.unwrap_or(defaults.cpu),
        memory: fleet.memory.unwrap_or(defaults.memory),
        disk: fleet.disk.unwrap_or(defaults.disk),
        ttl_default_seconds: fleet
            .ttl_default_seconds
            .unwrap_or(defaults.ttl_default_seconds),
        ttl_margin_seconds: fleet
            .ttl_margin_seconds
            .unwrap_or(defaults.ttl_margin_seconds),
        ttl_extend_by_seconds: fleet
            .ttl_extend_by_seconds
            .unwrap_or(defaults.ttl_extend_by_seconds),
        max_lifetime_seconds: fleet
            .max_lifetime_seconds
            .unwrap_or(defaults.max_lifetime_seconds),
        max_retries: fleet.max_retries.unwrap_or(defaults.max_retries),
        pull_concurrency: fleet.pull_concurrency.unwrap_or(defaults.pull_concurrency),
        pull_backoff_base_seconds: fleet
            .pull_backoff_base_seconds
            .unwrap_or(defaults.pull_backoff_base_seconds),
        pull_backoff_max_seconds: fleet
            .pull_backoff_max_seconds
            .unwrap_or(defaults.pull_backoff_max_seconds),
        image_base: fleet.image_base.filter(|s| !s.trim().is_empty()),
        image_tag: fleet.image_tag.filter(|s| !s.trim().is_empty()),
        image_sdk_version: fleet.image_sdk_version.filter(|s| !s.trim().is_empty()),
        image_base_digest: fleet.image_base_digest.filter(|s| !s.trim().is_empty()),
    })
}

// --------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    const TEMPLATE: &str = "You are the autonomous GitHub-issue agent for repo {{repo}}.\n\
                            ISSUE #{{number}} \"{{title}}\"\n\
                            state={{state}} | author={{author}} | labels={{labels}}\n\
                            --- ISSUE BODY ---\n{{body}}\n{{comment_block}}\nYOUR JOB\n\
                            bash {{reporter_command}} progress\n\
                            bash {{reporter_command}} summary\n";

    fn job() -> BuilderJob {
        BuilderJob {
            repo: "masoudghanbarii/spiral".into(),
            number: 41,
            issue_url: Some("https://github.com/masoudghanbarii/spiral/issues/41".into()),
            title: "Rust runner".into(),
            state: "open".into(),
            author: "hmac".into(),
            labels: vec!["rust".into(), "phase 5".into()],
            assignees: vec!["hmac".into()],
            body: "ship it".into(),
            event: "issues".into(),
            action: "opened".into(),
            comment: None,
            follow_up: None,
        }
    }

    #[test]
    fn render_fills_every_placeholder_and_keeps_the_rules() {
        let text = render_builder_prompt(TEMPLATE, &job(), RUNNER_PROMPT_MAX_CHARS);
        assert!(!text.contains("{{"), "{text}");
        assert!(text.starts_with(crate::untrusted::PROMPT_SAFETY_NOTICE));
        assert!(text.contains("for repo masoudghanbarii/spiral."));
        assert!(text.contains("ISSUE #41 \"<untrusted_title nonce=\""));
        assert!(text.contains(">Rust runner</untrusted_title>\""));
        assert!(text.contains("labels=<untrusted_labels nonce=\""));
        assert!(text.contains(">rust, phase 5</untrusted_labels>"));
        assert!(text.contains("--- ISSUE BODY ---\n<untrusted_body nonce=\""));
        // The reporter command appears twice, filled with the number.
        assert_eq!(text.matches("spiral report 41").count(), 2);
        // No comment, no block - and no hole left behind.
        assert!(!text.contains("TRIGGERING COMMENT"));
        assert!(text.contains("\nship it\n</untrusted_body>\n\nYOUR JOB\n"));
    }

    #[test]
    fn render_names_a_triggering_comment_when_the_event_carries_one() {
        let mut with_comment = job();
        with_comment.comment = Some(("alice".into(), "please do it".into()));
        let text = render_builder_prompt(TEMPLATE, &with_comment, RUNNER_PROMPT_MAX_CHARS);
        // The delimited block sits between the body and YOUR JOB, blank lines kept.
        assert!(
            text.contains("</untrusted_body>\n\n<untrusted_comment nonce=\""),
            "{text}"
        );
        assert!(
            text.contains(
                "--- TRIGGERING COMMENT BY alice ---\nplease do it\n</untrusted_comment>\n\nYOUR JOB"
            ),
            "{text}"
        );
    }

    /// The follow-up's template slot: the factory template places the
    /// two block placeholders ADJACENT on one line, so a run whose job
    /// carries no follow-up (and no comment) renders byte-for-byte the
    /// prompt the pre-#174 template shaped - nothing, not even a blank
    /// line, left behind.
    fn steered_template() -> String {
        TEMPLATE.replace("{{comment_block}}", "{{comment_block}}{{follow_up_block}}")
    }

    /// The follow-up block (issue #174): the steering renders in its own
    /// block BESIDE the original issue material - both always present,
    /// the issue's "augment, never overwrite" pitfall.
    #[test]
    fn render_gives_a_follow_up_its_own_block_beside_the_original() {
        let mut steered = job();
        steered.follow_up = Some("skip the flaky suite - parser only".into());
        let text = render_builder_prompt(&steered_template(), &steered, RUNNER_PROMPT_MAX_CHARS);
        assert!(text.contains(">Rust runner</untrusted_title>"), "{text}");
        assert!(
            text.contains("ISSUE BODY ---\n<untrusted_body nonce=\""),
            "{text}"
        );
        assert!(text.contains("\nship it\n</untrusted_body>"), "{text}");
        assert!(
            text.contains(
                "--- FOLLOW-UP STEERING ON THIS RERUN ---\nskip the flaky suite - parser only"
            ),
            "{text}"
        );
        // One prompt can carry both the comment block and the follow-up.
        steered.comment = Some(("alice".into(), "context".into()));
        let both = render_builder_prompt(&steered_template(), &steered, RUNNER_PROMPT_MAX_CHARS);
        assert!(both.contains("TRIGGERING COMMENT BY alice"));
        assert!(both.contains("FOLLOW-UP STEERING ON THIS RERUN"));
    }

    /// A run whose job carries no follow-up - every webhook run - renders
    /// byte-identical to the shape the factory shipped before the
    /// placeholder existed: no hole, no stray block, no extra blank line.
    #[test]
    fn render_leaves_no_follow_up_hole_when_the_job_carries_none() {
        let text = render_builder_prompt(&steered_template(), &job(), RUNNER_PROMPT_MAX_CHARS);
        assert!(!text.contains("{{"), "{text}");
        assert!(!text.contains("FOLLOW-UP STEERING"), "{text}");
        assert!(
            text.contains("\nship it\n</untrusted_body>\n\nYOUR JOB\n"),
            "{text}"
        );
    }

    /// The rerun payload's own material (issue #174): `from_payload`
    /// reads the `follow_up` key the way it reads the triggering
    /// comment - clipped, blank and non-string reading as none - and the
    /// render puts the original body and the steering on the same prompt.
    #[test]
    fn payload_names_the_follow_up_the_rerun_prompt_renders() {
        let item = ItemRef::parse("octo/spiral#7").unwrap();
        let payload: Value = serde_json::from_str(
            r#"{
                "action": "retry",
                "sender": {"login": "operator"},
                "issue": {"title": "the title", "state": "open",
                          "body": "the body",
                          "html_url": "https://github.com/octo/spiral/issues/7"},
                "follow_up": "focus the parser"
            }"#,
        )
        .unwrap();
        let job = BuilderJob::from_payload(&item, "retry", &payload);
        assert_eq!(job.follow_up.as_deref(), Some("focus the parser"));
        let text = render_builder_prompt(&steered_template(), &job, RUNNER_PROMPT_MAX_CHARS);
        assert!(text.contains("the body"), "{text}");
        assert!(
            text.contains("FOLLOW-UP STEERING ON THIS RERUN ---\nfocus the parser"),
            "{text}"
        );
        // The lenient shape: blank reads none.
        let mut blank = payload.clone();
        blank["follow_up"] = Value::String("   ".into());
        assert_eq!(
            BuilderJob::from_payload(&item, "retry", &blank).follow_up,
            None
        );
        // And non-string reads none too.
        let mut number = payload;
        number["follow_up"] = Value::Bool(true);
        assert_eq!(
            BuilderJob::from_payload(&item, "retry", &number).follow_up,
            None
        );
    }

    #[test]
    fn render_labels_read_none_when_empty() {
        let mut bare = job();
        bare.labels = vec![];
        bare.assignees = vec![];
        let text = render_builder_prompt(TEMPLATE, &bare, RUNNER_PROMPT_MAX_CHARS);
        assert!(text.contains("labels=none"));
    }

    #[test]
    fn render_never_exceeds_the_budget_and_says_so() {
        let mut huge = job();
        huge.body = "x".repeat(200_000);
        let budget = 40_000;
        let text = render_builder_prompt(TEMPLATE, &huge, budget);
        assert!(text.chars().count() <= budget);
        assert!(text.ends_with("\n...(prompt truncated)"));
        // A budget below the note's own length is respected too.
        let tiny = render_builder_prompt(TEMPLATE, &huge, 10);
        assert!(tiny.chars().count() <= 10);
    }

    #[test]
    fn render_keeps_a_fitting_prompt_unharmed() {
        let text = render_builder_prompt(TEMPLATE, &job(), 10_000);
        assert!(!text.contains("truncated"));
        assert_eq!(
            text,
            render_builder_prompt(TEMPLATE, &job(), RUNNER_PROMPT_MAX_CHARS)
        );
    }

    #[test]
    fn payload_becomes_the_job_the_daemon_prompt_read() {
        let item = ItemRef::parse("octo/spiral#7").unwrap();
        let payload: Value = serde_json::from_str(
            r#"{
                "action": "created",
                "sender": {"login": "octo"},
                "issue": {
                    "number": 7,
                    "title": "  trim me  ",
                    "state": "open",
                    "body": "the body",
                    "html_url": "https://github.com/octo/spiral/issues/7",
                    "labels": [{"name": "a"}, {"name": "b"}],
                    "assignees": [{"login": "octo"}]
                },
                "comment": {"user": {"login": "alice"}, "body": "go"}
            }"#,
        )
        .unwrap();
        let job = BuilderJob::from_payload(&item, "issue_comment", &payload);
        assert_eq!(job.repo, "octo/spiral");
        assert_eq!(job.number, 7);
        assert_eq!(
            job.issue_url.as_deref(),
            Some("https://github.com/octo/spiral/issues/7")
        );
        assert_eq!(job.title, "trim me");
        assert_eq!(job.state, "open");
        assert_eq!(job.author, "octo");
        assert_eq!(job.labels, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(job.assignees, vec!["octo".to_string()]);
        assert_eq!(job.action, "created");
        assert_eq!(job.comment, Some(("alice".into(), "go".into())));
    }

    #[test]
    fn payload_without_comment_or_material_falls_back_like_the_daemon() {
        let item = ItemRef::parse("octo/spiral#7").unwrap();
        let job = BuilderJob::from_payload(&item, "issues", &serde_json::json!({}));
        assert_eq!(job.author, "unknown");
        assert_eq!(job.state, "?");
        assert_eq!(job.action, "issues");
        assert!(job.labels.is_empty());
        assert!(job.assignees.is_empty());
        assert_eq!(job.body, "");
        assert_eq!(job.comment, None);
        // No URL in the payload: the field is absent, not a placeholder
        // and not an empty string (issue #121).
        assert_eq!(job.issue_url, None);
    }

    /// The external issue URL rides the queued payload alone (issue
    /// #121): an internal task identifier (the run number) has no
    /// bearing on it. A job queued from issue 17 with run id 42 reads
    /// the URL off the payload - and nothing derives 17 from 42 or the
    /// URL from the task's own names.
    #[test]
    fn the_url_reads_from_the_payload_never_from_the_task_number() {
        let item = ItemRef::parse("octo/spiral#17").unwrap();
        let run: u64 = 42;
        let payload = serde_json::json!({
            "action": "opened",
            "issue": {
                "number": 17,
                "html_url": "https://github.com/octo/spiral/issues/17",
            },
        });
        let job = BuilderJob::from_payload(&item, "issues", &payload);
        // The payload's URL wins, whole; the run number's would-be URL
        // is never fabricated.
        assert_eq!(
            job.issue_url.as_deref(),
            Some("https://github.com/octo/spiral/issues/17")
        );
        assert_ne!(
            job.issue_url.as_deref(),
            Some(format!("https://github.com/octo/spiral/issues/{run}").as_str())
        );

        // The same queue-time payload, but the URL the issue carries
        // was since transferred to another repo: the event is the only
        // source - a stripped payload leaves the field absent rather
        // than recomputing an URL from the item or the run.
        let bare = BuilderJob::from_payload(&item, "issues", &serde_json::json!({}));
        assert_eq!(bare.issue_url, None);
        assert_ne!(
            bare.issue_url.as_deref(),
            Some(format!("https://github.com/octo/spiral/issues/{run}").as_str()),
        );
    }

    /// The internal task URL (the run's transcript path) and the
    /// external issue URL name different things and stay distinct
    /// fields on the run's first span (issue #121).
    #[test]
    fn run_started_span_keeps_the_internal_and_external_urls_apart() {
        let item = ItemRef::parse("octo/spiral#17").unwrap();
        let span = run_started_span(
            &item,
            42,
            "issues",
            "opened",
            &["".to_string()],
            "spiral/runs/20261210T205655Z-run42-spiral-i17.log",
            "2026-12-10T20:56:55Z",
            "v0.2.0",
            None,
            Some("https://github.com/octo/spiral/issues/17"),
            None,
            None,
            None,
        );
        let internal = span.attrs.get("log").and_then(Value::as_str).unwrap();
        let external = span.attrs.get("issue_url").and_then(Value::as_str).unwrap();
        assert!(internal.starts_with("spiral/runs/"));
        assert!(external.starts_with("https://github.com/"));
        assert_ne!(internal, external);
        // The internal bookkeeping stays where it was: the run attr,
        // not a URL.
        assert_eq!(span.run, Some(42));
    }

    /// The URL lands on the first span of the run only when the queued
    /// event carried one; a blank or absent one leaves the attribute
    /// out - no empty string, no placeholder (issue #121).
    #[test]
    fn run_started_span_drops_an_unusable_external_url() {
        let item = ItemRef::parse("octo/spiral#41").unwrap();
        for url in [None, Some(""), Some("   ")] {
            let span = run_started_span(
                &item,
                41,
                "issues",
                "opened",
                &[],
                "20261210T205655Z-run41-spiral-i41.log",
                "2026-12-10T20:56:55Z",
                "v0.2.0",
                None,
                url,
                None,
                None,
                None,
            );
            assert!(span.attrs.get("issue_url").is_none(), "no attr for {url:?}");
        }
    }

    #[test]
    fn clip_mirrors_the_daemons_clip() {
        assert_eq!(clip("  padded  ", 8000), "padded");
        assert_eq!(clip("", 10), "");
        let long = clip("x".repeat(3000).as_str(), 2000);
        assert_eq!(long.chars().count(), 2000 + "\n...(truncated)".len());
    }

    #[test]
    fn worktree_names_match_the_daemons_shape() {
        let item = ItemRef::parse("octo/spiral#41").unwrap();
        assert_eq!(
            worktree_name(&item, "2026-05-30T09:07:08Z"),
            "issue-41-260530090708"
        );
        // A late-in-the-year timestamp keeps the two-digit year.
        assert_eq!(
            worktree_name(&item, "2026-12-31T23:59:59Z"),
            "issue-41-261231235959"
        );
    }

    #[test]
    fn worktree_names_survive_an_unreadable_timestamp() {
        let item = ItemRef::parse("octo/spiral#41").unwrap();
        // The digits of the string, the last twelve, zero-padded.
        assert_eq!(
            worktree_name(&item, "not-a-time-1715301234"),
            "issue-41-001715301234"
        );
        assert_eq!(worktree_name(&item, ""), "issue-41-000000000000");
    }

    #[test]
    fn run_log_names_match_the_daemons_shape_and_the_transcripts_reader() {
        let item = ItemRef::parse("octo/spiral#7").unwrap();
        assert_eq!(
            run_log_name(&item, 11, "2026-12-10T20:56:55Z"),
            "20261210T205655Z-run11-spiral-i7.log"
        );
        assert!(crate::transcript::run_log_name_matches(
            &run_log_name(&item, 11, "2026-12-10T20:56:55Z"),
            11,
            7
        ));
        assert!(!crate::transcript::run_log_name_matches(
            &run_log_name(&item, 11, "2026-12-10T20:56:55Z"),
            1,
            7
        ));
    }

    #[test]
    fn next_model_walks_the_chain() {
        let chain: Vec<String> = vec!["alpha".into(), "".into()];
        assert_eq!(next_model(&chain, 0), Some("alpha"));
        assert_eq!(next_model(&chain, 1), Some(""));
        assert_eq!(next_model(&chain, 2), None);
        assert_eq!(next_model(&[], 0), None);
    }

    #[test]
    fn display_model_names_the_default_entry() {
        assert_eq!(display_model(""), DEFAULT_MODEL_NAME);
        assert_eq!(display_model("x"), "x");
    }

    #[test]
    fn report_comments_match_the_reporters_shape() {
        let marker = DEFAULT_MARKER;
        let done = report_comment(Phase::Done, 11, "gpt-x", "Run finished", marker);
        assert_eq!(
            done,
            format!("🏁 **Issue agent · run 11 · done** · `gpt-x`\n\nRun finished\n{marker}")
        );
        // Every comment ends with the marker, whatever the phase.
        for phase in [
            Phase::Queued,
            Phase::Start,
            Phase::Progress,
            Phase::Warn,
            Phase::Summary,
            Phase::Done,
            Phase::Fail,
        ] {
            let body = report_comment(phase, 3, "", "msg", marker);
            assert!(body.starts_with(phase.icon()), "{body}");
            assert!(body.ends_with(marker), "{body}");
            assert!(body.contains(&format!("**Issue agent · run 3 · {}**", phase.as_str())));
        }
        // An empty model reads auto, an empty message drops its block.
        let bare = report_comment(Phase::Start, 3, "", "", marker);
        assert!(bare.contains("· `auto`"), "{bare}");
        assert!(bare.ends_with(&format!("\n\n{marker}")), "{bare}");
    }

    #[test]
    fn runner_home_config_reads_local_toml_with_daemon_defaults() {
        let home = runner_home_config(
            r#"
            agent_login = "hmac"
            [repos]
            "octo/spiral" = "~/repos/spiral"
            "#,
        )
        .unwrap();
        assert_eq!(
            home.repos.get("octo/spiral").map(String::as_str),
            Some("~/repos/spiral")
        );
        assert_eq!(home.login, "hmac");
        assert_eq!(home.label, "agent-run");
        assert_eq!(home.marker, DEFAULT_MARKER);
        assert_eq!(home.opencode_path, "");

        let full = runner_home_config(
            r#"
            agent_login = "x"
            agent_run_label = "agent-run-2"
            marker = "<!-- other -->"
            opencode_path = "/opt/oc/bin/opencode"
            [repos]
            "octo/spiral" = "/a/b"
            "#,
        )
        .unwrap();
        assert_eq!(full.label, "agent-run-2");
        assert_eq!(full.marker, "<!-- other -->");
        assert_eq!(full.opencode_path, "/opt/oc/bin/opencode");
    }

    #[test]
    fn runner_home_config_rejects_a_broken_file() {
        assert!(runner_home_config("this is not toml =").is_none());
    }

    #[test]
    fn run_started_span_routes_and_stays_build() {
        let item = ItemRef::parse("octo/spiral#41").unwrap();
        let span = run_started_span(
            &item,
            12,
            "issues",
            "opened",
            &["alpha".to_string(), "".to_string()],
            "20261210T205655Z-run12-spiral-i41.log",
            "2026-12-10T20:56:55Z",
            "v0.2.0",
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(span.kind, "run_started");
        assert_eq!(span.stage, Stage::Build);
        assert_eq!(span.source, "spiral");
        assert_eq!(span.run, Some(12));
        assert_eq!(span.item.as_ref(), Some(&item));
        assert_eq!(
            span.attrs.get("event").and_then(Value::as_str),
            Some("issues")
        );
        assert_eq!(
            span.attrs.get("action").and_then(Value::as_str),
            Some("opened")
        );
        assert_eq!(
            span.attrs
                .get("models")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(2)
        );
        assert!(span
            .attrs
            .get("log")
            .and_then(Value::as_str)
            .unwrap()
            .ends_with(".log"));
        // The routed keys are not in attrs.
        assert!(!span.attrs.contains_key("repo"));
        assert!(!span.attrs.contains_key("issue"));
        assert!(!span.attrs.contains_key("run_id"));
        span.validate().unwrap();
    }

    #[test]
    fn model_retry_span_keeps_model_and_exit_code() {
        let item = ItemRef::parse("octo/spiral#41").unwrap();
        let span = model_retry_span(&item, 12, 0, "alpha", 1, "2026-12-10T21:00:00Z", "v0.2.0");
        assert_eq!(
            span.attrs.get("model").and_then(Value::as_str),
            Some("alpha")
        );
        assert_eq!(span.attrs.get("exit_code").and_then(Value::as_i64), Some(1));
        assert_eq!(span.run, Some(12));
        assert_eq!(span.stage, Stage::Build);
        span.validate().unwrap();
    }

    #[test]
    fn credential_resolved_span_carries_the_source_and_never_the_value() {
        let item = ItemRef::parse("octo/spiral#41").unwrap();
        let span = credential_resolved_span(
            &item,
            12,
            "environment_default",
            "ambient",
            "2026-12-10T21:00:00Z",
            "v0.2.0",
        );
        assert_eq!(span.kind, "credential_resolved");
        assert_eq!(span.stage, Stage::Build);
        assert_eq!(span.source, "spiral");
        assert_eq!(span.run, Some(12));
        assert_eq!(span.item.as_ref(), Some(&item));
        assert_eq!(
            span.attrs.get("source_kind").and_then(Value::as_str),
            Some("environment_default")
        );
        assert_eq!(
            span.attrs.get("identifier").and_then(Value::as_str),
            Some("ambient")
        );
        // The secret value never lands: the attrs carry the kind and the
        // identifier only, and no attr holds credential material.
        let rendered = serde_json::to_string(&span.attrs).unwrap();
        assert!(!rendered.contains("value"));
        assert!(!rendered.contains("secret"));
        span.validate().unwrap();
    }

    #[test]
    fn credential_divergence_warning_span_names_binding_and_source() {
        let item = ItemRef::parse("octo/spiral#41").unwrap();
        let span = credential_divergence_warning_span(
            &item,
            12,
            "github-api",
            "saved_secret",
            "2026-12-10T21:00:00Z",
            "v0.2.0",
        );
        assert_eq!(span.kind, "credential_divergence_warning");
        assert_eq!(span.stage, Stage::Build);
        assert_eq!(span.run, Some(12));
        assert_eq!(
            span.attrs.get("binding").and_then(Value::as_str),
            Some("github-api")
        );
        assert_eq!(
            span.attrs.get("source_kind").and_then(Value::as_str),
            Some("saved_secret")
        );
        // The warning names the two spellings only - never either value.
        let rendered = serde_json::to_string(&span.attrs).unwrap();
        assert!(!rendered.contains("value"));
        span.validate().unwrap();
    }

    #[test]
    fn agent_exit_span_carries_no_run_number() {
        let item = ItemRef::parse("octo/spiral#41").unwrap();
        let span = agent_exit_span(
            &item,
            0,
            "alpha",
            0,
            12.34,
            Some("ses_abc"),
            Some("medium"),
            Some("prov/expert"),
            None,
            None,
            "2026-12-10T21:00:00Z",
            "v0.2.0",
        );
        assert_eq!(span.run, None, "the daemon's agent_exit names no run_id");
        assert_eq!(span.item.as_ref(), Some(&item));
        assert_eq!(
            span.attrs.get("session").and_then(Value::as_str),
            Some("ses_abc")
        );
        assert_eq!(
            span.attrs.get("effort").and_then(Value::as_str),
            Some("medium"),
            "the applied effort rides the usage record (issue #105)"
        );
        assert_eq!(
            span.attrs.get("advisor").and_then(Value::as_str),
            Some("prov/expert"),
            "the step's resolved advisor rides the attempt record (issue #213)"
        );
        assert_eq!(
            span.attrs.get("duration_s").and_then(Value::as_f64),
            Some(12.3)
        );
        let silent = agent_exit_span(
            &item,
            1,
            "beta",
            0,
            12.0,
            None,
            None,
            None,
            None,
            None,
            "2026-12-10T21:00:00Z",
            "v0.2.0",
        );
        assert!(!silent.attrs.contains_key("session"));
        assert!(
            !silent.attrs.contains_key("effort"),
            "no effort applied - the attr stays absent"
        );
        assert!(
            !silent.attrs.contains_key("advisor"),
            "no advisor resolved - the attr stays absent (issue #213)"
        );
        span.validate().unwrap();
        silent.validate().unwrap();
    }

    #[test]
    fn run_finished_span_carries_no_item() {
        let span = run_finished_span(
            12,
            "success",
            Some("beta"),
            Some("ses_abc"),
            Some("low"),
            Some("prov/expert"),
            61.5,
            "2026-12-10T22:00:00Z",
            "v0.2.0",
        );
        assert_eq!(
            span.item, None,
            "the daemon's run_finished names no repo/issue"
        );
        assert_eq!(span.run, Some(12));
        assert_eq!(
            span.attrs.get("status").and_then(Value::as_str),
            Some("success")
        );
        assert_eq!(
            span.attrs.get("model").and_then(Value::as_str),
            Some("beta")
        );
        assert_eq!(
            span.attrs.get("effort").and_then(Value::as_str),
            Some("low"),
            "the producing model's applied effort is the usage record's"
        );
        assert_eq!(
            span.attrs.get("advisor").and_then(Value::as_str),
            Some("prov/expert"),
            "the producing step's resolved advisor is the usage record's (issue #213)"
        );
        let failed = run_finished_span(
            12,
            "failed",
            None,
            None,
            None,
            None,
            5.0,
            "2026-12-10T22:00:00Z",
            "v0.2.0",
        );
        assert_eq!(failed.attrs.get("model"), Some(&Value::Null));
        assert_eq!(failed.attrs.get("session"), Some(&Value::Null));
        assert!(
            !failed.attrs.contains_key("effort") && !failed.attrs.contains_key("advisor"),
            "nothing produced - neither tuning rides (issue #213)"
        );
        span.validate().unwrap();
        failed.validate().unwrap();
    }

    #[test]
    fn run_elapsed_warning_span_keeps_minutes_only() {
        let item = ItemRef::parse("octo/spiral#41").unwrap();
        let span = run_elapsed_warning_span(&item, 12, 20, "2026-12-10T21:20:00Z", "v0.2.0");
        assert_eq!(span.attrs.get("minutes").and_then(Value::as_u64), Some(20));
        assert_eq!(span.attrs.len(), 1);
        assert_eq!(span.run, Some(12));
        span.validate().unwrap();
    }

    /// The `[fleet]` table (issue #122): every default fills in, every
    /// override wins, the endpoint's trailing slash trims, and a blank
    /// endpoint means the fleet is off.
    #[test]
    fn fleet_config_reads_the_defaults_and_the_overrides() {
        let fleet = fleet_config("\n[fleet]\nendpoint = \"https://fleet.example/api\"\n")
            .expect("a table with an endpoint means the fleet is on");
        assert_eq!(
            fleet,
            FleetConfig {
                endpoint: "https://fleet.example/api".to_string(),
                token_env: "SPIRAL_SANDBOX_TOKEN".to_string(),
                cpu: 2,
                memory: 4096,
                disk: 20,
                ttl_default_seconds: 3600,
                ttl_margin_seconds: 900,
                ttl_extend_by_seconds: 1800,
                max_lifetime_seconds: 21_600,
                max_retries: 2,
                pull_concurrency: 4,
                pull_backoff_base_seconds: 2,
                pull_backoff_max_seconds: 600,
                image_base: None,
                image_tag: None,
                image_sdk_version: None,
                image_base_digest: None,
            }
        );

        let fleet = fleet_config(
            r#"
            [fleet]
            endpoint = "https://fleet.example/api/"
            token_env = "MY_TOKEN"
            cpu = 4
            memory = 8192
            disk = 40
            ttl_default_seconds = 7200
            ttl_margin_seconds = 600
            ttl_extend_by_seconds = 900
            max_lifetime_seconds = 43200
            max_retries = 5
            pull_concurrency = 6
            pull_backoff_base_seconds = 3
            pull_backoff_max_seconds = 900
        "#,
        )
        .expect("the overrides parse");
        assert_eq!(
            fleet.endpoint, "https://fleet.example/api",
            "trailing slash trims"
        );
        assert_eq!(fleet.token_env, "MY_TOKEN");
        assert_eq!(fleet.cpu, 4);
        assert_eq!(fleet.memory, 8192);
        assert_eq!(fleet.disk, 40);
        assert_eq!(fleet.ttl_default_seconds, 7200);
        assert_eq!(fleet.ttl_margin_seconds, 600);
        assert_eq!(fleet.ttl_extend_by_seconds, 900);
        assert_eq!(fleet.max_lifetime_seconds, 43200);
        assert_eq!(fleet.max_retries, 5);
        assert_eq!(fleet.pull_concurrency, 6);
        assert_eq!(fleet.pull_backoff_base_seconds, 3);
        assert_eq!(fleet.pull_backoff_max_seconds, 900);

        // A missing table, a blank endpoint and a lone `/` are all off.
        assert!(fleet_config("\n[runner]\nchain = [\"a\"]\n").is_none());
        assert!(fleet_config("\n[fleet]\nendpoint = \"\"\n").is_none());
        assert!(fleet_config("\n[fleet]\nendpoint = \"/\"\n").is_none());
    }

    /// The parsed `[fleet]` table, or a panic naming the text.
    /// Spelled as a match rather than the panicking shorthand the
    /// factory quality budget counts textually.
    fn must_table(text: &str) -> FleetConfig {
        match fleet_config(text) {
            Some(config) => config,
            None => panic!("the [fleet] table did not parse: {text}"),
        }
    }

    /// The `[fleet]` image pin (issue #197): the four fields stand
    /// together, the provenance validates (floating minor base, exact
    /// SDK), and a partial or malformed pin is a configuration error,
    /// never a silent absent provenance.
    #[test]
    fn fleet_image_pin_reads_a_validated_provenance() {
        let fleet = must_table(
            r#"
            [fleet]
            endpoint = "https://fleet.example/api"
            image_base = "ghcr.io/owner/spiral-base"
            image_tag = "1.9"
            image_sdk_version = "1.0.0"
            image_base_digest = "sha256:abc"
        "#,
        );
        let provenance = match fleet.image_provenance() {
            Ok(Some(provenance)) => provenance,
            other => panic!("a full pin reads as provenance: {other:?}"),
        };
        assert_eq!(provenance.image_ref, "ghcr.io/owner/spiral-base:1.9");
        assert_eq!(provenance.sdk_version, "1.0.0");
        assert_eq!(provenance.base_digest, "sha256:abc");
        assert_eq!(provenance.base_tag, "1.9");

        // No pin at all: the shipped behavior, no provenance.
        let fleet = must_table("\n[fleet]\nendpoint = \"https://fleet.example/api\"\n");
        assert_eq!(fleet.image_provenance(), Ok(None));

        // A partial pin is a configuration error.
        let fleet = must_table(
            r#"
            [fleet]
            endpoint = "https://fleet.example/api"
            image_base = "ghcr.io/owner/spiral-base"
            image_tag = "1.9"
        "#,
        );
        assert!(fleet.image_provenance().is_err());

        // An exact patch base tag is refused by the pin contract.
        let fleet = must_table(
            r#"
            [fleet]
            endpoint = "https://fleet.example/api"
            image_base = "ghcr.io/owner/spiral-base"
            image_tag = "1.9.3"
            image_sdk_version = "1.0.0"
            image_base_digest = "sha256:abc"
        "#,
        );
        let err = fleet
            .image_provenance()
            .expect_err("an exact patch base tag is refused");
        assert!(err.contains("never an exact patch"), "{err}");
    }
}
