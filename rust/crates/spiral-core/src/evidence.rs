//! spiral_core::evidence — verification-evidence policy (issue #248,
//! ADR-0001 D6). The verifier's verdict was judged on the acceptance
//! criteria and the CI evidence; two more evidence checks join it, so a
//! change cannot merge on criteria alone:
//!
//!   - the visual-evidence gate ([`is_visual_pr`] + [`visual_evidence`]):
//!     a pull request that touches a rendered surface — desktop app
//!     views, UI components, styling, rendered output — must carry a
//!     screenshot or video of the rendered result in its description, or
//!     explicitly declare itself headless (`visual-evidence: headless`),
//!     which flags it for human review instead of silently passing;
//!   - the failure-mode coverage gate ([`missing_failure_modes`]): a
//!     pull request touching a sensitive area (updater logic, sandbox
//!     execution, rate limiter / cache logic) must add or change test
//!     functions that exercise the area's known failure modes, not just
//!     its happy paths.
//!
//! [`assess`] runs both checks over one pull request's material and
//! [`Assessment::gate`] is the combined outcome the executor enforces on
//! the verdict ([`enforce`]): a failing gate turns the overall into
//! [`crate::verify::Overall::Fail`] with the missing evidence named in
//! the note, so the factory's feedback comment tells the author what to
//! add. [`Assessment::attrs`] records the individual results on the
//! verdict span, so the structured verdict carries its evidence checks
//! beside the criteria results.
//!
//! Pure: data in, data out — the executor fetches paths, diff and PR
//! body (ADR-0001 D2).

use crate::verify::{Overall, Verdict};
use serde_json::{Map, Value};

// ------------------------------------------------------------ visual gate

/// What the pull request's description says about the rendered result
/// of a visual change (issue #248).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisualEvidence {
    /// A screenshot or video of the rendered result is in the
    /// description (an image/video embed, or a link to one).
    Present,
    /// The author declared the run headless (`visual-evidence:
    /// headless`) and no evidence is present: the verifier flags the
    /// pull request for human review before merge.
    HeadlessDeclared,
    /// No evidence and no headless declaration: the pull request is
    /// non-compliant and the gate fails.
    Missing,
}

impl VisualEvidence {
    /// The `attrs.visual_evidence` string form.
    pub fn as_str(self) -> &'static str {
        match self {
            VisualEvidence::Present => "present",
            VisualEvidence::HeadlessDeclared => "headless_declared",
            VisualEvidence::Missing => "missing",
        }
    }
}

/// The structured field a headless author records when it cannot
/// produce visual proof (issue #248): rendered output cannot be
/// captured without a display, so the author writes this exact marker
/// into the pull request description and the verifier flags the change
/// for human review instead of merging unverified.
pub const HEADLESS_DECLARATION: &str = "visual-evidence: headless";

/// Spelling variants of the headless declaration the reader accepts,
/// all lowercase. The first is [`HEADLESS_DECLARATION`]; the others
/// exist so a natural-language recording — "headless: no display" —
/// still counts as an explicit missing-verification record rather than
/// a silent omission.
const HEADLESS_VARIANTS: &[&str] = &[
    "visual-evidence: headless",
    "no-visual-evidence: headless",
    "headless: no display",
    "headless: visual verification missing",
];

/// The image and video markers a pull request description carries when
/// it shows the rendered result (issue #248): a Markdown image or video
/// embed (GitHub's own attachment shape), an HTML embed, or a link to a
/// recording. Lowercase.
const VISUAL_PROOF_MARKERS: &[&str] = &[
    "![",
    "<img",
    "<video",
    "screenshot.png",
    "youtube.com/watch",
    "youtu.be/",
    "loom.com/share",
    "asciinema.org",
    "user-attachments",
    ".mp4",
    ".webm",
    ".mov",
];

/// Path words of rendered surfaces (issue #248): desktop app views, UI
/// components, styling. Matched word-boundary-wise ([`word_hit`]) on
/// the lowercase path, so `review.rs` never reads as a view.
const VISUAL_PATH_HINTS: &[&str] = &[
    "ui",
    "gui",
    "view",
    "views",
    "widget",
    "widgets",
    "component",
    "components",
    "style",
    "styles",
    "stylesheet",
    "theme",
    "themes",
    "icon",
    "icons",
    "layout",
    "desktop",
    "shell",
    "onboarding",
    "assets",
    "rendered",
    "design",
];

/// Filename extensions of rendered surfaces (issue #248): styling,
/// markup, and image assets. Matched on the filename.
const VISUAL_EXTENSIONS: &[&str] = &[
    "css", "scss", "sass", "less", "html", "htm", "svg", "png", "jpg", "jpeg", "gif", "webp",
    "bmp", "ico",
];

/// Added-diff-line markers of render code (issue #248): the second half
/// of the visual classification, for visual work in files whose names
/// carry no hint. Matched case-insensitively on added lines only.
const VISUAL_DIFF_HINTS: &[&str] = &[
    "egui::",
    "ui.add",
    "ui.label",
    "ui.button",
    "ui.heading",
    "centralpanel",
    "sidepanel",
    "topbottompanel",
    "<div",
    "<img",
    "<svg",
    "style=",
    "class=",
    "color:",
    "background:",
];

/// Is this line an added diff line (`+…`, not the `+++` header)?
fn added_line(line: &str) -> Option<&str> {
    line.strip_prefix('+').filter(|rest| !rest.starts_with('+'))
}

/// A needle hit on `hay` whose neighbours are not letters or digits: a
/// word-boundary match, so `review` does not read as `view` and
/// `dispatch` does not read as `patch`. Both inputs are expected
/// lowercase.
fn word_hit(hay: &str, needle: &str) -> bool {
    let mut start = 0usize;
    while let Some(at) = hay[start..].find(needle) {
        let at = start + at;
        let end = at + needle.len();
        let before = hay[..at].chars().next_back();
        let after = hay[end..].chars().next();
        let free = |c: char| !c.is_alphanumeric();
        if before.map(free).unwrap_or(true) && after.map(free).unwrap_or(true) {
            return true;
        }
        start = at + 1;
    }
    false
}

/// The filename of a path, extension and all.
fn filename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Is this changed path a markdown prose path (a document, or anything
/// under `docs/`)? Prose is not rendered output, so a docs-only change
/// never asks for screenshots.
fn prose_path(path: &str) -> bool {
    let path = path.to_lowercase();
    path.starts_with("docs/") || path.ends_with(".md")
}

/// Does one changed path look like it touches a rendered surface?
fn visual_path(path: &str) -> bool {
    if prose_path(path) {
        return false;
    }
    let path = path.to_lowercase();
    let name = filename(&path);
    VISUAL_PATH_HINTS.iter().any(|hint| word_hit(&path, hint))
        || VISUAL_EXTENSIONS.iter().any(|ext| {
            // The extension must end the filename: `design/` hits as a
            // hint anyway, `not-a-png.txt` is no image.
            name.rsplit_once('.').is_some_and(|(_, got)| got == *ext)
        })
}

/// A pull request's changed lines, as the diff shows them: added lines
/// (with their `+` prefix dropped) count towards both halves of the
/// visual classification and the failure-mode scan; removed lines count
/// for neither.
fn added_lines(diff: &str) -> Vec<&str> {
    diff.split_inclusive('\n').filter_map(added_line).collect()
}

/// Classify a pull request as visual (issue #248, handoff step 1): the
/// changed paths say it, or the diff's added content does. A `true`
/// verdict is subject to the visual-evidence gate; a `false` one skips
/// it. Markdown paths and the `docs/` tree are prose, never visual.
pub fn is_visual_pr(changed_paths: &[&str], diff: &str) -> bool {
    if changed_paths.iter().any(|path| visual_path(path)) {
        return true;
    }
    added_lines(diff).iter().any(|line| {
        VISUAL_DIFF_HINTS
            .iter()
            .any(|hint| lowercase_contains(line, hint))
    })
}

/// Case-insensitive substring test.
fn lowercase_contains(hay: &str, needle: &str) -> bool {
    hay.to_lowercase().contains(needle)
}

/// Read the visual evidence out of a pull request's description
/// (issue #248, handoff step 2): evidence first, then the headless
/// declaration, else missing. The evidence scan is case-insensitive;
/// the headless declaration must appear literally (the exact marker) or
/// as one of the accepted [`HEADLESS_VARIANTS`].
pub fn visual_evidence(pr_body: &str) -> VisualEvidence {
    let body = pr_body.to_lowercase();
    if VISUAL_PROOF_MARKERS
        .iter()
        .any(|marker| body.contains(marker))
    {
        return VisualEvidence::Present;
    }
    if HEADLESS_VARIANTS
        .iter()
        .any(|variant| body.contains(variant))
    {
        return VisualEvidence::HeadlessDeclared;
    }
    VisualEvidence::Missing
}

// ----------------------------------------------- failure-mode coverage gate

/// One failure mode the verifier must see exercised (issue #248,
/// handoff step 4): a pitfall a happy-path suite never touches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FailureMode {
    /// The stable id the gate reports (`updater_corrupt_archive`); this
    /// is what lands in `missing_failure_modes` and the verdict note.
    pub id: &'static str,
    /// The one-line description for the feedback comment.
    pub label: &'static str,
    /// Name fragments of the test that covers the mode — the diff must
    /// add or change a function whose name carries one. Lowercase.
    pub test_markers: &'static [&'static str],
}

/// One sensitive code area (issue #248, handoff step 4): the paths that
/// mark it, and the failure modes its pull requests must test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensitiveArea {
    /// The stable area id (`updater`).
    pub id: &'static str,
    /// Path words that mark the area, matched word-boundary-wise
    /// ([`word_hit`]) on the lowercase path.
    pub path_hints: &'static [&'static str],
    /// The required failure-mode tests.
    pub modes: &'static [FailureMode],
}

/// The sensitive areas and their required failure-mode tests
/// (issue #248). Updater logic must not silently mishandle corrupt
/// archives, symlink targets, oversized downloads or unsupported
/// platforms; sandbox execution must prove no environment leak, atomic
/// result writes and malformed-input handling; rate limiter and cache
/// logic must prove LRU eviction under pressure and header-parsing
/// edge cases.
pub const SENSITIVE_AREAS: &[SensitiveArea] = &[
    SensitiveArea {
        id: "updater",
        path_hints: &[
            "updater",
            "update",
            "upgrade",
            "install",
            "installer",
            "uninstall",
            "rollback",
            "version_check",
            "release_check",
        ],
        modes: &[
            FailureMode {
                id: "updater_corrupt_archive",
                label: "a corrupt archive is rejected",
                test_markers: &[
                    "corrupt",
                    "invalid_archive",
                    "bad_archive",
                    "truncated",
                    "garbage",
                    "not_a_zip",
                ],
            },
            FailureMode {
                id: "updater_symlink_target",
                label: "a symlink target is handled safely",
                test_markers: &["symlink"],
            },
            FailureMode {
                id: "updater_oversized_download",
                label: "an oversized download is rejected",
                test_markers: &[
                    "oversized",
                    "oversize",
                    "too_large",
                    "size_limit",
                    "max_size",
                    "exceeds",
                ],
            },
            FailureMode {
                id: "updater_unsupported_platform",
                label: "an unsupported platform is rejected",
                test_markers: &["unsupported", "unknown_platform", "unknown_os"],
            },
        ],
    },
    SensitiveArea {
        id: "sandbox",
        path_hints: &["sandbox", "isolation", "workspace_scope"],
        modes: &[
            FailureMode {
                id: "sandbox_env_leak",
                label: "environment variables do not leak into the sandbox",
                test_markers: &["env", "leak", "home_"],
            },
            FailureMode {
                id: "sandbox_non_atomic_write",
                label: "a result write is atomic",
                test_markers: &["atomic", "partial", "interrupted"],
            },
            FailureMode {
                id: "sandbox_malformed_input",
                label: "malformed input is handled",
                test_markers: &["malformed", "invalid", "unexpected", "garbage"],
            },
        ],
    },
    SensitiveArea {
        id: "rate_limiter",
        path_hints: &[
            "rate_limit",
            "ratelimit",
            "rate_limiter",
            "limiter",
            "throttle",
            "cache",
            "lru",
        ],
        modes: &[
            FailureMode {
                id: "limiter_lru_eviction",
                label: "LRU eviction behaves under pressure",
                test_markers: &["evict", "eviction", "lru"],
            },
            FailureMode {
                id: "limiter_header_parsing",
                label: "header edge cases parse sanely",
                test_markers: &["header"],
            },
        ],
    },
];

/// The failure-mode tests a pull request is missing (issue #248,
/// handoff step 5): for every sensitive area the changed paths touch,
/// scan the diff's added lines for test functions that name the mode.
/// A mode counts covered when an added line is (or carries) a function
/// definition whose name has one of the mode's markers — `fn
/// corrupt_archive_is_rejected` covers the corrupt-archive mode; a
/// helper call inside a test body does not, so the coverage is named
/// and greppable, not vibes.
pub fn missing_failure_modes(changed_paths: &[&str], diff: &str) -> Vec<&'static str> {
    let added = added_lines(diff);
    let mut missing = Vec::new();
    for area in SENSITIVE_AREAS {
        let touched = changed_paths.iter().any(|path| {
            !prose_path(path)
                && area
                    .path_hints
                    .iter()
                    .any(|hint| word_hit(&path.to_lowercase(), hint))
        });
        if !touched {
            continue;
        }
        for mode in area.modes {
            let covered = added.iter().any(|line| {
                let line = line.to_lowercase();
                line.contains("fn ") && mode.test_markers.iter().any(|marker| line.contains(marker))
            });
            if !covered {
                missing.push(mode.id);
            }
        }
    }
    missing
}

// -------------------------------------------------------------- assessment

/// The combined outcome of the evidence checks over one pull request
/// (issue #248): what the executor does to the verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    /// Both checks pass (or do not apply): the verdict stands.
    Pass,
    /// The gate fails: `reasons` name the missing evidence for the
    /// feedback comment. `review` marks the headless-declared case —
    /// the verdict is still held, but the pull request is flagged as
    /// requiring human review before merge rather than non-compliant.
    Fail { reasons: Vec<String>, review: bool },
}

/// The evidence checks over one pull request (issue #248): the inputs
/// the executor fetched, the individual results, and the combined
/// [`Gate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assessment {
    /// Is the pull request visual ([`is_visual_pr`])?
    pub visual: bool,
    /// What the description showed ([`visual_evidence`]); `Missing`
    /// also for a non-visual pull request, where the gate ignores it.
    pub visual_evidence: VisualEvidence,
    /// The required failure-mode tests the diff lacks
    /// ([`missing_failure_modes`]).
    pub missing_failure_modes: Vec<&'static str>,
    /// The combined gate.
    pub gate: Gate,
}

/// Run both evidence checks over one pull request's material
/// (issue #248): the changed paths, the diff, the PR description.
pub fn assess(changed_paths: &[&str], diff: &str, pr_body: &str) -> Assessment {
    let visual = is_visual_pr(changed_paths, diff);
    let evidence = visual_evidence(pr_body);
    let missing = missing_failure_modes(changed_paths, diff);

    let mut reasons = Vec::new();
    let mut review = false;
    if visual {
        match evidence {
            VisualEvidence::Present => {}
            VisualEvidence::HeadlessDeclared => {
                review = true;
                reasons.push(
                    "headless author recorded missing visual verification; \
                     human review required before merge"
                        .into(),
                );
            }
            VisualEvidence::Missing => {
                reasons.push(
                    "visual change without rendered proof: add a screenshot or \
                     video of the rendered result to the pull request description"
                        .into(),
                );
            }
        }
    }
    if !missing.is_empty() {
        reasons.push(format!(
            "missing failure-mode tests for {}",
            missing.join(", ")
        ));
    }

    let gate = if reasons.is_empty() {
        Gate::Pass
    } else {
        Gate::Fail { reasons, review }
    };
    Assessment {
        visual,
        visual_evidence: evidence,
        missing_failure_modes: missing,
        gate,
    }
}

impl Assessment {
    /// The assessment as verdict-span attrs (issue #248): the results
    /// the structured verdict carries beside the criteria results.
    /// Only meaningful keys are written — `visual_evidence` for a
    /// visual pull request, `missing_failure_modes` when any are
    /// missing, `requires_human_review` when the headless case holds.
    pub fn attrs(&self) -> Map<String, Value> {
        let mut attrs = Map::new();
        attrs.insert("visual".into(), Value::from(self.visual));
        if self.visual {
            attrs.insert(
                "visual_evidence".into(),
                Value::from(self.visual_evidence.as_str()),
            );
        }
        if !self.missing_failure_modes.is_empty() {
            attrs.insert(
                "missing_failure_modes".into(),
                Value::from(
                    self.missing_failure_modes
                        .iter()
                        .map(|mode| Value::from(*mode))
                        .collect::<Vec<_>>(),
                ),
            );
        }
        if self.gate.requires_human_review() {
            attrs.insert("requires_human_review".into(), Value::from(true));
        }
        attrs
    }
}

impl Gate {
    /// Is this the headless-declared case — a held verdict flagged for
    /// human review rather than a non-compliant one?
    pub fn requires_human_review(&self) -> bool {
        matches!(self, Gate::Fail { review: true, .. })
    }

    /// The verdict this gate produces (issue #248, handoff steps 2–3):
    /// a gate failure turns the overall into [`Overall::Fail`] —
    /// whatever the criteria said, the verifier must not issue a merge
    /// verdict — with the missing evidence named in the note, so the
    /// factory's feedback comment tells the author what to add. An
    /// [`Overall::Error`] verdict is unusable already and carries
    /// through untouched: its retry path is its own.
    pub fn enforce(&self, mut verdict: Verdict) -> Verdict {
        let Gate::Fail { reasons, .. } = self else {
            return verdict;
        };
        if verdict.overall == Overall::Error {
            return verdict;
        }
        let reason = reasons.join("; ");
        verdict.note = if verdict.note.is_empty() {
            reason
        } else {
            format!("{}; {reason}", verdict.note)
        };
        verdict.overall = Overall::Fail;
        verdict
    }
}
