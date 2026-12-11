//! spiral_core::release — the pure release decision (ADR-0001 D7, issue
//! #33, R1). Releasing is a policy decision made by the factory:
//!
//! [`release_decision`] takes one [`ReleaseInput`] — the target, the
//! folded work items, the default branch's CI, the last rollback, the
//! changed files, the soaked items, the published tags and `now` — and
//! answers [`ReleaseDecision::Ship`] (tag, items, notes) or
//! [`ReleaseDecision::Hold`] (every unmet reason, together). The six
//! conditions are the D7 release policy:
//!
//!   1. the target's `release` policy is not `none`,
//!   2. at least one item is `Merged` and unreleased,
//!   3. the default branch's CI is `success`,
//!   4. every unreleased item's latest verdict is `pass` or `skipped`,
//!   5. no rollback happened within `release.quiet_minutes` before now,
//!   6. every unreleased item whose changed files match one of the
//!      target's `soak_paths` has a [`SOAK_PASSED`] span.
//!
//! The helpers are pure too: [`glob_match`] is the soak-path glob (`*`
//! within one path segment, `**` any number of segments) and
//! [`next_tag`] is the next release tag (highest `vMAJOR.MINOR.PATCH`
//! with its patch bumped, `v0.1.0` when there is none).
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2). The GitHub and store reads that gather the inputs
//! live in spiral-cli (issue #33).

use crate::factory::{Factory, Target};
use crate::span::{ts_key, ItemRef};
use crate::state::{ItemState, ItemView};
use crate::verify::Overall;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The span kind that marks one item as soaked enough to ship (issue
/// #33, ADR-0001 D7). Target-specific: nothing in the factory produces
/// it — the target's tooling does, and the release decision only reads
/// that an item carries one.
pub const SOAK_PASSED: &str = "soak_passed";

/// Whether `pattern` matches `path`: `*` matches any characters within
/// one path segment, `**` matches any number of segments (including
/// none). Both are split on `/` and matched segment by segment; a
/// literal segment matches itself.
///
/// ```text
/// glob_match("nyx-agent/**", "nyx-agent/src/a.rs") == true
/// glob_match("*.md",         "docs/a.md")          == false
/// glob_match("docs/*.md",    "docs/a.md")          == true
/// ```
pub fn glob_match(pattern: &str, path: &str) -> bool {
    match_segments(pattern, path)
}

/// One pattern segment (or the whole rest at the deepest split) against
/// one path. `**` is decided here: it matches any number of `/`-parts
/// of the remaining path, then the rest of the pattern.
fn match_segments(pattern: &str, path: &str) -> bool {
    let (p_first, p_rest) = match pattern.split_once('/') {
        Some((first, rest)) => (first, Some(rest)),
        None => (pattern, None),
    };
    // `**` matches any number of segments: try the rest of the pattern
    // against every segment boundary of the path. A trailing `**`
    // matches whatever is left, nothing included.
    if p_first == "**" {
        return match p_rest {
            None => true,
            Some(rest) => {
                let mut cursor = path;
                loop {
                    if match_segments(rest, cursor) {
                        return true;
                    }
                    match cursor.split_once('/') {
                        Some((_, tail)) => cursor = tail,
                        None => return false,
                    }
                }
            }
        };
    }
    let (p_head, p_tail) = match path.split_once('/') {
        Some((head, tail)) => (head, Some(tail)),
        None => (path, None),
    };
    if !match_in_segment(p_first, p_head) {
        return false;
    }
    match (p_rest, p_tail) {
        (None, None) => true,
        (Some(rest), Some(tail)) => match_segments(rest, tail),
        // A pattern that ends in `**` matches what is left of the path,
        // nothing included (`nyx-agent/**` matches `nyx-agent`).
        (Some("**"), None) => true,
        // A pattern shorter than the path names a strict prefix: no.
        _ => false,
    }
}

/// One segment glob: `*` is zero or more characters inside the segment
/// (a segment never contains `/`), anything else matches literally.
fn match_in_segment(pattern: &str, text: &str) -> bool {
    let Some(first) = pattern.chars().next() else {
        return text.is_empty();
    };
    let rest = &pattern[first.len_utf8()..];
    match first {
        '*' => {
            if rest.is_empty() {
                return true;
            }
            // Consume zero or more characters, then match the rest at
            // every remaining character boundary.
            if match_in_segment(rest, text) {
                return true;
            }
            let mut cut = 0;
            for c in text.chars() {
                cut += c.len_utf8();
                if match_in_segment(rest, &text[cut..]) {
                    return true;
                }
            }
            false
        }
        _ => text.starts_with(first) && match_in_segment(rest, &text[first.len_utf8()..]),
    }
}

/// The tag of the next release (issue #33, ADR-0001 D7): the highest
/// `vMAJOR.MINOR.PATCH` tag with its patch number increased by one.
/// `v0.1.0` when there is none; tags of any other form are ignored.
/// Highest is by number, not by string order.
///
/// ```text
/// next_tag(&[])                     == "v0.1.0"
/// next_tag(&["v1.2.3"])             == "v1.2.4"
/// next_tag(&["v0.10.0", "v0.9.0"])  == "v0.10.1"   // by number
/// next_tag(&["v1.2.3", "v2", "rc"]) == "v1.2.4"    // other forms ignored
/// ```
pub fn next_tag(existing_tags: &[String]) -> String {
    let mut highest: Option<(u64, u64, u64)> = None;
    for tag in existing_tags {
        if let Some(version) = parse_tag(tag) {
            if highest.is_none_or(|seen| version > seen) {
                highest = Some(version);
            }
        }
    }
    match highest {
        Some((major, minor, patch)) => format!("v{major}.{minor}.{}", patch + 1),
        None => "v0.1.0".into(),
    }
}

/// A `vMAJOR.MINOR.PATCH` tag as its version triple — exactly three
/// numeric parts after a lowercase `v`, nothing more.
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

/// Everything the release decision reads, gathered by the caller (the
/// GitHub and store reads live outside the pure core, issue #33).
#[derive(Debug, Clone, PartialEq)]
pub struct ReleaseInput {
    /// The target the decision is for; `repo` in `owner/name` form.
    pub target: Target,
    /// The folded work items, views and refs together.
    pub views: Vec<(ItemRef, ItemView)>,
    /// The default branch's CI: `success`, `failure`, `pending` or
    /// `unknown`.
    pub default_branch_ci: String,
    /// The timestamp of the newest [`ROLLED_BACK`] span, when there is
    /// one (`None` and empty both mean "no rollback known").
    pub last_rollback_ts: Option<String>,
    /// The files each item's pull request changed; an item without an
    /// entry is treated as having changed nothing.
    pub changed_files: BTreeMap<ItemRef, Vec<String>>,
    /// The items with a [`SOAK_PASSED`] span; these are soaked.
    pub soaked_items: Vec<ItemRef>,
    /// The published tags of the target repository, any form.
    pub existing_tags: Vec<String>,
    /// The pass's `now`, RFC 3339 UTC.
    pub now: String,
}

/// The release decision (issue #33, ADR-0001 D7): everything a target
/// needs to ship, or every reason it must hold.
///
/// A `Ship` lists the shipped items (`owner/repo#issue`, in item order),
/// the next tag, and the release body — the shipped items, one per line
/// as `- owner/repo#n`. A `Hold` reports every unmet condition's reason
/// together, so one pass answers the whole state at once.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ReleaseDecision {
    /// Everything is green: publish the tag.
    Ship {
        /// The next tag (`v0.1.2`).
        tag: String,
        /// The shipped items, `owner/repo#issue`.
        items: Vec<ItemRef>,
        /// The release body: the shipped items, one per line.
        notes: String,
    },
    /// Nothing ships this pass; here is why, every reason together.
    Hold {
        /// One human-readable reason per unmet condition, none repeated.
        reasons: Vec<String>,
    },
}

/// The release decision for one target (issue #33, ADR-0001 D7): a
/// pure read of [`ReleaseInput`] against the factory. All six
/// conditions are evaluated; every unmet one adds its reason to the
/// [`ReleaseDecision::Hold`]. A `Ship` asks for the next tag of the
/// target's existing releases and carries the shipped items, whose
/// order is the item order (`ItemRef`'s owner, repo, issue).
pub fn release_decision(input: &ReleaseInput, factory: &Factory) -> ReleaseDecision {
    let mut reasons: Vec<String> = Vec::new();

    // 1. The target's release policy is not `none`.
    if input.target.release == "none" {
        reasons.push(format!("target {} has release = none", input.target.repo));
    }

    // The candidates: `Merged`, unreleased, of this target's repo,
    // item order (sorted: owner, repo, issue — the same order
    // `ItemRef`'s `Ord` gives, so the trace anchor of the publisher's
    // action is stable).
    let mut items: Vec<&ItemRef> = input
        .views
        .iter()
        .filter(|(item, view)| is_target_item(item, &input.target.repo) && unreleased(view))
        .map(|(item, _)| item)
        .collect();
    items.sort();

    // 2. At least one `Merged` and unreleased item.
    if items.is_empty() {
        reasons.push(format!(
            "no merged and unreleased item for target {}",
            input.target.repo
        ));
    }

    // 3. The default branch's CI is `success`.
    if input.default_branch_ci != "success" {
        reasons.push(format!(
            "the default branch CI is {}, not success",
            display_ci(&input.default_branch_ci)
        ));
    }

    // 4. Every unreleased item's latest verdict is `pass` or `skipped`.
    for item in &items {
        let verdict = input
            .views
            .iter()
            .find(|(candidate, _)| candidate == *item)
            .and_then(|(_, view)| view.verdict);
        match verdict {
            Some(Overall::Pass) | Some(Overall::Skipped) => {}
            Some(verdict) => reasons.push(format!(
                "{item} latest verdict is {}, not pass or skipped",
                verdict.as_str()
            )),
            None => reasons.push(format!("{item} has no verdict yet")),
        }
    }

    // 5. No rollback within `release.quiet_minutes` before now. A
    // timestamp without a usable sort key is skipped (ADR-0001 D4: the
    // readers carry on over what they cannot read; the store never
    // holds one — a stored ts is validated on append).
    let quiet_minutes = factory.release.quiet_minutes;
    if let Some(rollback) = input
        .last_rollback_ts
        .as_deref()
        .filter(|ts| !ts.is_empty())
    {
        if let (Some(past), Some(present)) = (ts_key(rollback), ts_key(&input.now)) {
            let elapsed = epoch_seconds(present) - epoch_seconds(past);
            if elapsed <= minutes(quiet_minutes) {
                reasons.push(format!(
                    "a rollback at {rollback} is within the {quiet_minutes} minute quiet window"
                ));
            }
        }
    }

    // 6. Every unreleased item whose changed files match one of the
    // target's soak paths has a `soak_passed` span.
    for item in &items {
        let soaked = input.soaked_items.contains(item);
        let touches_soak = input
            .changed_files
            .get(*item)
            .into_iter()
            .flatten()
            .any(|file| {
                input
                    .target
                    .soak_paths
                    .iter()
                    .any(|pattern| glob_match(pattern, file))
            });
        if touches_soak && !soaked {
            reasons.push(format!(
                "{item} touches a soak path and has no soak_passed span"
            ));
        }
    }

    if !reasons.is_empty() {
        return ReleaseDecision::Hold { reasons };
    }
    let notes = items
        .iter()
        .map(|item| format!("- {item}"))
        .collect::<Vec<_>>()
        .join("\n");
    ReleaseDecision::Ship {
        tag: next_tag(&input.existing_tags),
        items: items.into_iter().cloned().collect(),
        notes,
    }
}

/// Whether `view` is one of the release's candidates: `Merged` with the
/// unreleased flag the fold raises until a `release_published` span
/// follows the merge.
fn unreleased(view: &ItemView) -> bool {
    view.unreleased && view.state == Some(ItemState::Merged)
}

/// Whether `item` belongs to the repo (a target's `owner/name`).
fn is_target_item(item: &ItemRef, repo: &str) -> bool {
    format!("{}/{}", item.owner, item.repo) == repo
}

/// The CI state as the reasons read it: an empty answer is `unknown`.
fn display_ci(ci: &str) -> &str {
    if ci.is_empty() {
        "unknown"
    } else {
        ci
    }
}

/// `quiet_minutes` in seconds.
fn minutes(count: u64) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX / 4) * 60
}

/// Epoch seconds of a UTC civil datetime (the pure calendar arithmetic;
/// `ts_key` gives the tuple). Hinnant's days-from-civil: the March-based
/// year, its era of 400 years, and the day count within, then the day
/// difference from 1970-01-01 times the day, plus the time of day.
pub(crate) fn epoch_seconds(key: (u64, u64, u64, u64, u64, u64, u64)) -> i64 {
    let (y, m, d, h, mi, s) = (
        key.0 as i64,
        key.1 as i64,
        key.2 as i64,
        key.3 as i64,
        key.4 as i64,
        key.5 as i64,
    );
    let shifted = if m <= 2 { y - 1 } else { y };
    let era = if shifted >= 0 { shifted } else { shifted - 399 } / 400;
    let year_of_era = shifted - era * 400;
    let day_of_year = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    (era * 146_097 + day_of_era - 719_468) * 86_400 + h * 3_600 + mi * 60 + s
}
