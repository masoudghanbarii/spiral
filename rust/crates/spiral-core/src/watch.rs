//! spiral_core::watch — the pure post-release watch (ADR-0001 D7, issue
//! #34, R2). Once a release is published and its deploy workflow has
//! landed (`deploy_completed`), the factory watches the target's health
//! for `watch.minutes`: the executor probes the health URL every
//! `watch.interval_seconds` and appends one `probe` span per probe, and
//! this module turns that window of probes into the decision:
//!
//!   - [`WatchDecision::Watching`] while the window is open and the
//!     probes have not degraded,
//!   - [`WatchDecision::Degraded`] the moment the last
//!     `watch.fail_threshold` probes all failed, and at the window's end
//!     when the window's success rate fell below
//!     `watch.min_success_rate`,
//!   - [`WatchDecision::Healthy`] at the window's end otherwise.
//!
//! [`watch_actions`] is the fold-to-actions step of the watch: it reads
//! the pass's span history and proposes the [`Action`]s —
//! [`Action::Probe`] on the interval cadence, [`Action::ConfirmHealthy`]
//! when the window ends healthy, [`Action::Rollback`] and
//! [`Action::OpenIssue`] when it degrades. The health URL the prober
//! calls is configured per target in `$SPIRAL_HOME`'s `local.toml`
//! ([`health_urls`]); it never lands in a span (issue #34) — the executor
//! records `attrs.repo`, `attrs.tag` and the probe result only.
//!
//! Pure: takes data and returns data. No I/O, no clock, no spawning
//! (ADR-0001 D2) — `now` is a parameter, and the health URL's disk side
//! lives in `spiral_store`.

use crate::decide::Action;
use crate::factory::{Factory, Watch};
use crate::span::{ts_key, ItemRef, Span};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};

/// The span kind of one health probe the executor appends (issue #34).
pub const PROBE: &str = "probe";

/// The span kind of a completed run of a target's deploy workflow, which
/// the GitHub ingest appends (issue #34).
pub const DEPLOY_COMPLETED: &str = "deploy_completed";

/// The span kind appended per released item when the watch window ends
/// healthy — the fold raises the item to [`crate::state::ItemState::Live`]
/// (issue #34).
pub const DEPLOY_HEALTHY: &str = "deploy_healthy";

/// The span kind appended per released item when the target rolled back
/// (issue #34) — the fold drops the item to
/// [`crate::state::ItemState::RolledBack`], and the release decision
/// holds for `release.quiet_minutes` afterwards.
pub const ROLLED_BACK: &str = "rolled_back";

/// The span kind appended once when a release the `release` capability
/// shipped had to be rolled back (issue #34): the contradiction that
/// demotes the release capability in [`crate::decide::effective_mode`]
/// (ADR-0001 D10).
pub const CONTRADICTION: &str = crate::decide::CONTRADICTION;

/// The label `attrs.result` carries on a probe span whose health check
/// answered (issue #34). Anything else on a probe span is a failure.
pub const PROBE_SUCCESS: &str = "success";
/// The label `attrs.result` carries on a probe span that found the target
/// unhealthy (issue #34).
pub const PROBE_FAILURE: &str = "failure";

/// One probe result as the watch reads it back from a `probe` span:
/// whether the health check answered (`ok`), the HTTP status code it saw
/// (`0` when it saw none) and the latency in milliseconds. `ts` is the
/// span's timestamp — the probe time, never `now` of the reading pass.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeResult {
    /// The probe's RFC 3339 UTC timestamp.
    pub ts: String,
    /// Whether the probe found the target healthy.
    pub ok: bool,
    /// The HTTP status the probe saw (`0` for none).
    pub status: u16,
    /// The probe's latency in milliseconds.
    pub latency_ms: f64,
}

/// What the probe window says about one release (issue #34).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchDecision {
    /// The window is open and the health has not degraded — keep probing.
    Watching,
    /// The window has ended healthy: confirm the release live.
    Healthy,
    /// The health degraded: roll back and open an issue. `reason` names
    /// what was seen, verbatim in the issue body.
    Degraded { reason: String },
}

/// One watch verdict over a release's probe window (issue #34, ADR-0001
/// D7): `probes` are the release's probes in ts order, `started_ts` the
/// release's successful `deploy_completed` timestamp, `now` the pass's
/// time, and `watch` the `[watch]` table:
///
///   - the last `fail_threshold` probes all failing degrades right away,
///     window open or not,
///   - a window that has ended (`now` at or after `started_ts` plus
///     `watch.minutes`) ends `Healthy` when its success rate (successful
///     probes over all probes, `0.0` for no probes at all) is at least
///     `min_success_rate`, `Degraded` otherwise,
///   - everything else is still `Watching`.
///
/// Timestamps that do not parse leave the verdict `Watching` — a clock
/// the watch cannot read must never produce a false rollback.
pub fn watch_decision(
    probes: &[ProbeResult],
    started_ts: &str,
    now: &str,
    watch: &Watch,
) -> WatchDecision {
    // The window's length, and the pass's distance into it. An
    // unreadable clock cannot judge a window — stay `Watching`.
    let window_secs = watch.minutes * 60;
    let (Some(started), Some(now_secs)) = (ts_epoch(started_ts), ts_epoch(now)) else {
        return WatchDecision::Watching;
    };
    let elapsed = now_secs - started;

    // Immediate degradation: the last `fail_threshold` probes, all
    // failing, window open or not. Fewer probes than the threshold have
    // not earned the verdict yet.
    let threshold = watch.fail_threshold as usize;
    if probes.len() >= threshold {
        let last = &probes[probes.len() - threshold..];
        if last.iter().all(|probe| !probe.ok) {
            let statuses = last
                .iter()
                .map(|probe| probe.status.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            return WatchDecision::Degraded {
                reason: format!("the last {threshold} probes failed (statuses: {statuses})",),
            };
        }
    }

    // The window has not ended: keep watching (and probing).
    if elapsed < window_secs as i64 {
        return WatchDecision::Watching;
    }

    // The window's success rate: successful probes over all probes.
    // A window ended with no probe recorded at all shows no evidence of
    // health — that is degradation, not health.
    let ok = probes.iter().filter(|probe| probe.ok).count();
    let rate = if probes.is_empty() {
        0.0
    } else {
        ok as f64 / probes.len() as f64
    };
    if rate < watch.min_success_rate {
        WatchDecision::Degraded {
            reason: format!(
                "watch window ended with success rate {rate:.2} below the minimum {:.2}",
                watch.min_success_rate
            ),
        }
    } else {
        WatchDecision::Healthy
    }
}

/// The tag to roll back to: the highest published tag below `current`
/// (issue #34, ADR-0001 D7's "the previous tag"). Tags in other shapes —
/// `v2`, `rc1` — are ignored, and `None` when no lower tag exists: there
/// is nothing to roll back to, only an issue to open.
pub fn previous_tag(tags: &[String], current: &str) -> Option<String> {
    let current_version = parse_tag(current)?;
    tags.iter()
        .filter(|tag| tag.as_str() != current)
        .filter_map(|tag| parse_tag(tag).map(|version| (version, tag.clone())))
        .filter(|(version, _)| *version < current_version)
        .max_by_key(|(version, _)| *version)
        .map(|(_, tag)| tag)
}

/// Parse a version tag `vMAJOR.MINOR.PATCH` into its numbers, the
/// same shape the release decision's `next_tag` counts on. Other forms
/// (`v2`, `rc1`) are `None`.
fn parse_tag(tag: &str) -> Option<(u64, u64, u64)> {
    let rest = tag.strip_prefix('v')?;
    let (major, middle) = rest.split_once('.')?;
    let (minor, patch) = middle.split_once('.')?;
    if patch.is_empty() || !patch.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((
        major.parse().ok()?,
        minor.parse().ok()?,
        patch.parse().ok()?,
    ))
}

/// RFC 3339 UTC seconds since the epoch — the arithmetic ts comparison
/// the cadence and window checks run on. `None` for anything
/// [`ts_key`](crate::span::ts_key) cannot read.
pub fn ts_epoch(ts: &str) -> Option<i64> {
    let (year, month, day, hour, minute, second, _) = ts_key(ts)?;
    let (year, month) = (year as i64, month as i64);
    // Days from civil (Hinnant's algorithm), proleptic Gregorian.
    let years = if month <= 2 { year - 1 } else { year };
    let era = if years >= 0 { years } else { years - 399 } / 400;
    let year_of_era = years - era * 400;
    let day_of_year =
        (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day as i64 - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(days * 86_400 + hour as i64 * 3600 + minute as i64 * 60 + second as i64)
}

/// The `[health]` table of a `local.toml` text: `owner/repo = "url"`
/// entries, the health URL each target's watch probes (issue #34).
/// Every other table and entry of the file is ignored, and text that
/// does not parse at all — a broken or missing `local.toml` — is an
/// empty map: watching off, never a crash.
pub fn health_urls(text: &str) -> HashMap<String, String> {
    #[derive(Debug, Default, Deserialize)]
    struct LocalToml {
        /// The `[health]` table, `owner/repo` → health URL.
        #[serde(default)]
        health: HashMap<String, String>,
    }
    toml::from_str::<LocalToml>(text)
        .map(|local| local.health)
        .unwrap_or_default()
}

/// One released tag of a target, as the watch reads it from the
/// `release_published` spans: the tag's earliest release sort key and
/// the items it shipped.
struct ReleasedTag {
    ts_key: Option<(u64, u64, u64, u64, u64, u64, u64)>,
    items: Vec<ItemRef>,
}

impl ReleasedTag {
    /// Fold one `release_published` span in. The earliest readable
    /// timestamp wins; a span with an unreadable one never moves the
    /// key (an unreadable clock must not order the watch).
    fn observe(&mut self, span: &Span) {
        if let Some(key) = span.ts_key() {
            if self.ts_key.is_none_or(|current| key < current) {
                self.ts_key = Some(key);
            }
        }
        if let Some(item) = &span.item {
            if !self.items.contains(item) {
                self.items.push(item.clone());
            }
        }
    }
}

/// The slot of the next probe: the first slot neither probed nor taken
/// by a settled probe key. Normally the window's probe count — but a
/// slot a shadowed probe already holds stays taken, so the cadence
/// advances past it (issue #34: a rehearsal must not pin the cadence
/// the live probes later follow).
fn next_probe_slot(done_keys: &HashSet<String>, repo: &str, tag: &str, probed: u64) -> u64 {
    let prefix = format!("probe:{repo}:{tag}:");
    let mut slot = probed;
    while done_keys.contains(&format!("{prefix}{slot}")) {
        slot += 1;
    }
    slot
}

/// The watch's proposed actions (issue #34, ADR-0001 D7): one pass over
/// the span history, one target with continuous deployment, a configured
/// deploy workflow and a health URL at a time. For every tag the target
/// released whose deploy has landed successfully, the window is judged
/// ([`watch_decision`]) into:
///
///   - a [`Action::Probe`] on the `interval_seconds` cadence while the
///     window is open (slot = the probe count so far, one probe per
///     slot forever, the idempotency key of the effect),
///   - a [`Action::ConfirmHealthy`] with the shipped items when the
///     window ended healthy — the executor folds every item to `Live`,
///   - a [`Action::Rollback`] to [`previous_tag`] plus a
///     [`Action::OpenIssue`] when the window degraded.
///
/// A tag that already carries a `rolled_back`/`deploy_healthy` span, or
/// whose action keys settled (`done_keys`), is decided no more. Targets
/// without `cd`, without a `deploy_workflow`, or without a health URL in
/// `health` are never watched; a tag without a successful
/// `deploy_completed` span is not probed.
pub fn watch_actions(
    spans: &[Span],
    factory: &Factory,
    health: &HashMap<String, String>,
    now: &str,
    done_keys: &HashSet<String>,
) -> Vec<Action> {
    let mut actions = Vec::new();
    for target in &factory.target {
        if !target.cd || target.deploy_workflow.is_none() {
            continue;
        }
        // The health URL is the watch's only evidence source; a target
        // without one (or with an empty one) is not watched.
        let Some(url) = health.get(&target.repo).filter(|url| !url.is_empty()) else {
            continue;
        };
        let repo = target.repo.as_str();
        let tags_in_repo = released_tags(spans, repo);
        for (tag, released) in &tags_in_repo {
            if already(spans, repo, tag, ROLLED_BACK) || already(spans, repo, tag, DEPLOY_HEALTHY) {
                continue; // the watch closed: settled either way
            }
            // The window opens with the release's own successful deploy.
            let Some(started) = deploy_started(spans, repo, tag) else {
                continue;
            };
            let items = released.items.clone();
            let probes = probes_of(spans, repo, tag);
            let decision = watch_decision(&probes, &started, now, &factory.watch);
            match decision {
                WatchDecision::Watching => {
                    if probe_due(&probes, &started, now, &factory.watch) {
                        push(
                            &mut actions,
                            done_keys,
                            Action::Probe {
                                repo: repo.to_string(),
                                tag: tag.clone(),
                                slot: next_probe_slot(done_keys, repo, tag, probes.len() as u64),
                                url: url.clone(),
                            },
                        );
                    }
                }
                WatchDecision::Healthy => {
                    push(
                        &mut actions,
                        done_keys,
                        Action::ConfirmHealthy {
                            repo: repo.to_string(),
                            tag: tag.clone(),
                            items,
                        },
                    );
                }
                WatchDecision::Degraded { reason } => {
                    // The issue opens whatever the rollback can do; the
                    // rollback needs a previous tag and the release's
                    // items to record, and the target's deploy workflow
                    // and input to re-run.
                    let all_tags: Vec<String> = tags_in_repo.keys().cloned().collect();
                    if let Some(to_tag) = previous_tag(&all_tags, tag) {
                        push(
                            &mut actions,
                            done_keys,
                            Action::Rollback {
                                repo: repo.to_string(),
                                from_tag: tag.clone(),
                                to_tag,
                                workflow: target.deploy_workflow.clone(),
                                input: target.rollback_input.clone(),
                                items,
                            },
                        );
                    }
                    let items = released.items.clone();
                    push(
                        &mut actions,
                        done_keys,
                        Action::OpenIssue {
                            repo: repo.to_string(),
                            title: format!("Rollback of {tag}: health degraded"),
                            body: rollback_issue_body(&reason, &probes, &items, tag),
                            dedupe: tag.clone(),
                        },
                    );
                }
            }
        }
    }
    actions
}

/// Push one action unless its key already settled (`done_keys`) — the
/// same rule the item actions go through in `decide`; the executor
/// re-checks the store whatever this decided.
fn push(actions: &mut Vec<Action>, done_keys: &HashSet<String>, action: Action) {
    if !done_keys.contains(&action.key()) {
        actions.push(action);
    }
}

/// Whether the next probe is due: the first probe right after the deploy
/// landed, then one probe per `interval_seconds` past the last one. A
/// clock that cannot be read lets the probe through — the cadence is a
/// pacing rule, not a safety rule.
fn probe_due(probes: &[ProbeResult], started: &str, now: &str, watch: &Watch) -> bool {
    let (Some(now), Some(_started)) = (ts_epoch(now), ts_epoch(started)) else {
        return true;
    };
    let next = match probes.last().map(|probe| ts_epoch(&probe.ts)) {
        None => watch.interval_seconds as i64, // first probe: due immediately
        Some(Some(last)) => now - last,
        Some(None) => return true,
    };
    next >= watch.interval_seconds as i64
}

/// The `release_published` spans of `repo`, folded per tag: the watch
/// sees tags the release capability (or the ingest) recorded.
fn released_tags(spans: &[Span], repo: &str) -> BTreeMap<String, ReleasedTag> {
    let mut tags = BTreeMap::new();
    for span in spans {
        if span.kind != "release_published" {
            continue;
        }
        // The executor's publish spans carry `attrs.repo`; the ingest's
        // carry only `attrs.tag` — there the repository is the span
        // item's own `owner/repo` prefix. Both count for the watch.
        let repo_matches = span.attrs.get("repo").and_then(Value::as_str) == Some(repo)
            || (span.attrs.get("repo").and_then(Value::as_str).is_none()
                && span
                    .item
                    .as_ref()
                    .map(|item| format!("{}/{}", item.owner, item.repo))
                    .as_deref()
                    == Some(repo));
        if !repo_matches {
            continue;
        }
        let Some(tag) = span.attrs.get("tag").and_then(Value::as_str) else {
            continue;
        };
        tags.entry(tag.to_string()).or_insert_with(|| ReleasedTag {
            ts_key: None,
            items: Vec::new(),
        });
        tags.get_mut(tag)
            .expect("the entry was just inserted")
            .observe(span);
    }
    tags
}

/// The earliest *successful* `deploy_completed` span's timestamp for the
/// tag — the watch window's start. A deploy that has not landed (or only
/// failed) starts no window.
fn deploy_started(spans: &[Span], repo: &str, tag: &str) -> Option<String> {
    spans
        .iter()
        .filter(|span| span.kind == DEPLOY_COMPLETED && success_deploy(span, repo, tag))
        .min_by_key(|span| span.ts_key())
        .map(|span| span.ts.clone())
}

/// Whether the span is `repo`'s successful `deploy_completed` of `tag`.
fn success_deploy(span: &Span, repo: &str, tag: &str) -> bool {
    span.attrs.get("repo").and_then(Value::as_str) == Some(repo)
        && span.attrs.get("tag").and_then(Value::as_str) == Some(tag)
        && span.attrs.get("conclusion").and_then(Value::as_str) == Some("success")
        && span.item.is_none()
}

/// The tag's probe spans as [`ProbeResult`]s, in ts order (then id, the
/// store reader's order).
fn probes_of(spans: &[Span], repo: &str, tag: &str) -> Vec<ProbeResult> {
    let mut probes: Vec<ProbeResult> = spans
        .iter()
        .filter(|span| {
            span.kind == PROBE
                && span.item.is_none()
                && span.attrs.get("repo").and_then(Value::as_str) == Some(repo)
                && span.attrs.get("tag").and_then(Value::as_str) == Some(tag)
        })
        .map(|span| ProbeResult {
            ts: span.ts.clone(),
            ok: span.attrs.get("result").and_then(Value::as_str) == Some(PROBE_SUCCESS),
            status: span
                .attrs
                .get("status")
                .and_then(Value::as_u64)
                .map(|status| status as u16)
                .unwrap_or(0),
            latency_ms: span
                .attrs
                .get("latency_ms")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
        })
        .collect();
    probes.sort_by_key(|a| ts_key(&a.ts));
    probes
}

/// Whether `kind` already says the tag's watch is closed (`rolled_back`
/// or `deploy_healthy`) — the executor's own landed record, checked in
/// addition to the settled keys.
fn already(spans: &[Span], repo: &str, tag: &str, kind: &str) -> bool {
    spans.iter().any(|span| {
        span.kind == kind
            && span.attrs.get("repo").and_then(Value::as_str) == Some(repo)
            && span.attrs.get("tag").and_then(Value::as_str) == Some(tag)
    })
}

/// The rollback issue's body (issue #34, ADR-0001 D7: "an issue that
/// links the release and the items in it"): the degradation reason, the
/// probes the window saw, and the release's items, one per line.
fn rollback_issue_body(
    reason: &str,
    probes: &[ProbeResult],
    items: &[ItemRef],
    tag: &str,
) -> String {
    let mut body = String::new();
    body.push_str(&format!(
        "The release `{tag}` degraded during the post-release watch.\n"
    ));
    body.push_str(&format!("\n## Why\n\n{reason}\n"));
    body.push_str("\n## Probes\n");
    if probes.is_empty() {
        body.push_str("\nNo probe was recorded in the watch window.\n");
    } else {
        for probe in probes {
            let result = if probe.ok {
                PROBE_SUCCESS
            } else {
                PROBE_FAILURE
            };
            body.push_str(&format!(
                "\n- {} — {result} (status {}, {} ms)",
                probe.ts, probe.status, probe.latency_ms
            ));
        }
        body.push('\n');
    }
    body.push_str("\n## Release\n");
    if items.is_empty() {
        body.push_str("\nNo shipped item was recorded for this release.\n");
    } else {
        for item in items {
            body.push_str(&format!("\n- {item}"));
        }
        body.push('\n');
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ts_epoch_counts_seconds_since_the_epoch() {
        assert_eq!(ts_epoch("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(ts_epoch("2026-12-11T00:02:00Z"), Some(1_796_947_320));
        // Leap years and month lengths agree with the calendar.
        assert_eq!(
            ts_epoch("2024-02-29T23:59:59Z"),
            ts_epoch("2024-03-01T00:00:00Z").map(|later| later - 1)
        );
        assert_eq!(ts_epoch("not a timestamp"), None);
    }

    #[test]
    fn health_urls_reads_the_health_table_and_nothing_else() {
        let text = "opencode_path = \"opencode\"\n\n[github]\napp = \"x\"\n\n[health]\n\"octo/sp\" = \"http://sp:8080/healthz\"\n\"octo/other\" = \"http://other:8080/healthz\"\n";
        let urls = health_urls(text);
        assert_eq!(
            urls.get("octo/sp").map(String::as_str),
            Some("http://sp:8080/healthz")
        );
        assert_eq!(urls.len(), 2);
    }

    #[test]
    fn a_broken_or_healthless_local_toml_is_an_empty_config() {
        assert!(health_urls("opencode_path = \"opencode\"").is_empty());
        assert!(health_urls("nonsense [").is_empty());
    }
}
