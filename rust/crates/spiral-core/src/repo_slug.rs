//! spiral_core::repo_slug — the one repository-slug validator
//! (issue #225): every `owner/name` the pipeline accepts — the factory
//! definition's targets, a webhook payload's `repository.full_name`, a
//! trigger rule's repo scope, a work-item ref's `owner/repo` half —
//! parses through [`parse`], so a slug is judged the same way at every
//! entry point and a malformed or adversarial one is refused with the
//! same reason wherever it entered (the issue's partial-fix pitfall).
//!
//! The rules follow GitHub's naming:
//!
//!   - the owner is 1–39 characters of GitHub's login alphabet — letters,
//!     digits, hyphens — never starting or ending with a hyphen;
//!   - the name is 1–100 characters of letters, digits, `-`, `_`, `.`;
//!   - the name may start with a dot: GitHub's special repositories —
//!     the organisation-wide `.github` configuration repository among
//!     them — are legitimate, and an over-strict alphabet check here
//!     would silently drop every event they carry (the issue's pitfall);
//!   - the name never contains a `..` sequence or consists only of dots:
//!     those names escape a checkout directory (path traversal) or
//!     describe no repository at all.
//!
//! Pure: takes a string and returns a [`RepoSlug`] or a [`SlugError`]
//! with a human-readable reason (ADR-0001 D2). The module owns no I/O
//! and no clock.

/// GitHub's owner (user or organisation login) length limit.
pub const OWNER_MAX: usize = 39;

/// GitHub's repository-name length limit.
pub const REPO_MAX: usize = 100;

/// A validated repository slug: the parse of one `owner/name` string.
/// Both halves are the literal text the caller passed — validation never
/// rewrites a slug (the case GitHub is not sensitive to is a case a
/// filesystem is).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RepoSlug {
    /// The owner's login, 1–39 characters of letters, digits, hyphens.
    pub owner: String,
    /// The repository's name, 1–100 characters of letters, digits,
    /// `-`, `_` or `.`, never a `..` sequence or all dots.
    pub repo: String,
}

/// Why one slug text was refused. The `Display` spelling is the
/// human-readable reason the callers embed in their own errors (a span's
/// bad-item reason, a factory report line, an intake skip).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlugError {
    /// The text carries no `/` at all — there is no owner/name split.
    MissingSlash(String),
    /// The owner half — before the `/` — is empty.
    EmptyOwner(String),
    /// The owner half is empty after a leading slash or exceeds GitHub's 39.
    OwnerTooLong(String),
    /// The owner starts or ends with a hyphen.
    OwnerHyphenEdge(String),
    /// The owner carries a character outside GitHub's login alphabet.
    OwnerChar(String),
    /// The repository half — after the `/` — is empty.
    EmptyRepo(String),
    /// The repository name exceeds GitHub's 100.
    RepoTooLong(String),
    /// The repository name contains a `..` sequence (path traversal).
    RepoTraversal(String),
    /// The repository name consists only of dots.
    RepoAllDots(String),
    /// The repository name carries a character outside GitHub's
    /// repository alphabet (`/` among them — one slash splits the pair).
    RepoChar(String),
}

impl SlugError {
    /// The human-readable reason, without the offending text (the
    /// callers print the text themselves, once).
    pub fn reason(&self) -> &'static str {
        match self {
            SlugError::MissingSlash(_) => "no '/' — the slug is not owner/name",
            SlugError::EmptyOwner(_) => "the owner half is empty",
            SlugError::OwnerTooLong(_) => "the owner is over 39 characters",
            SlugError::OwnerHyphenEdge(_) => "the owner starts or ends with '-'",
            SlugError::OwnerChar(_) => {
                "the owner carries a character outside GitHub's \
                                        login alphabet (letters, digits, '-')"
            }
            SlugError::EmptyRepo(_) => "the repository half is empty",
            SlugError::RepoTooLong(_) => "the repository name is over 100 characters",
            SlugError::RepoTraversal(_) => {
                "the repository name contains '..' (a \
                                            path-traversal sequence)"
            }
            SlugError::RepoAllDots(_) => "the repository name is all dots",
            SlugError::RepoChar(_) => {
                "the repository name carries a character outside \
                                       GitHub's repository alphabet (letters, digits, \
                                       '-', '_', '.')"
            }
        }
    }
}

impl std::fmt::Display for SlugError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SlugError::MissingSlash(text)
            | SlugError::EmptyOwner(text)
            | SlugError::OwnerTooLong(text)
            | SlugError::OwnerHyphenEdge(text)
            | SlugError::OwnerChar(text)
            | SlugError::EmptyRepo(text)
            | SlugError::RepoTooLong(text)
            | SlugError::RepoTraversal(text)
            | SlugError::RepoAllDots(text)
            | SlugError::RepoChar(text) => write!(f, "{:?}: {}", text, self.reason()),
        }
    }
}

impl std::error::Error for SlugError {}

/// `owner/name` → [`RepoSlug`]. Exactly one `/` splits the halves; the
/// slug is never trimmed — whitespace is a bad character like any other.
pub fn parse(text: &str) -> Result<RepoSlug, SlugError> {
    let Some((owner, repo)) = text.split_once('/') else {
        return Err(SlugError::MissingSlash(text.to_string()));
    };
    validate_owner(owner)?;
    validate_repo(repo)?;
    Ok(RepoSlug {
        owner: owner.to_string(),
        repo: repo.to_string(),
    })
}

/// Whether `text` is a valid `owner/name` slug — [`parse`]'s verdict as
/// a boolean, for the call sites that only branch on validity.
pub fn is_valid(text: &str) -> bool {
    parse(text).is_ok()
}

/// The owner rules: 1–39 characters, GitHub's login alphabet, no
/// hyphen at either edge.
fn validate_owner(owner: &str) -> Result<(), SlugError> {
    if owner.is_empty() {
        return Err(SlugError::EmptyOwner(owner.to_string()));
    }
    if owner.chars().count() > OWNER_MAX {
        return Err(SlugError::OwnerTooLong(owner.to_string()));
    }
    if owner.starts_with('-') || owner.ends_with('-') {
        return Err(SlugError::OwnerHyphenEdge(owner.to_string()));
    }
    if !owner.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(SlugError::OwnerChar(owner.to_string()));
    }
    Ok(())
}

/// The repository rules: 1–100 characters, letters, digits, `-`, `_`,
/// `.` — a leading dot allowed (the special repositories), never a `..`
/// sequence, never all dots.
fn validate_repo(repo: &str) -> Result<(), SlugError> {
    if repo.is_empty() {
        return Err(SlugError::EmptyRepo(repo.to_string()));
    }
    if repo.chars().count() > REPO_MAX {
        return Err(SlugError::RepoTooLong(repo.to_string()));
    }
    if repo.contains("..") {
        return Err(SlugError::RepoTraversal(repo.to_string()));
    }
    if !repo
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(SlugError::RepoChar(repo.to_string()));
    }
    if repo.chars().all(|c| c == '.') {
        return Err(SlugError::RepoAllDots(repo.to_string()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slug(text: &str) -> RepoSlug {
        parse(text).unwrap_or_else(|e| panic!("{text:?} should parse: {e}"))
    }

    fn refused(text: &str) -> SlugError {
        parse(text)
            .err()
            .unwrap_or_else(|| panic!("{text:?} should be refused"))
    }

    #[test]
    fn standard_slugs_parse() {
        let s = slug("octocat/hello-world");
        assert_eq!(s.owner, "octocat");
        assert_eq!(s.repo, "hello-world");
        assert_eq!(slug("masoudghanbarii/spiral").repo, "spiral");
        assert_eq!(slug("a/b").owner, "a");
        // Underscores and interior dots and hyphens in the name.
        assert_eq!(slug("octo/some_repo.name-2").repo, "some_repo.name-2");
        // Digits-only halves stay within the alphabets.
        assert_eq!(slug("4242/0755").repo, "0755");
        // Case is preserved: validation never rewrites a slug.
        assert_eq!(slug("Octocat/Hello-World").owner, "Octocat");
    }

    #[test]
    fn the_special_dot_prefixed_repositories_are_valid() {
        // The organisation-level configuration repository, `.github`,
        // and its sibling special names: the names leading with a dot.
        assert_eq!(slug("octocat/.github").repo, ".github");
        assert_eq!(slug("octocat/.profile").repo, ".profile");
        assert_eq!(slug("octo/.tko").repo, ".tko");
        // A dot inside the name too.
        assert_eq!(slug("octo/.a.b").repo, ".a.b");
        assert!(is_valid("octo/.x1"));
    }

    #[test]
    fn the_shape_needs_exactly_one_slash() {
        assert_eq!(
            refused("octocat"),
            SlugError::MissingSlash("octocat".into())
        );
        assert_eq!(
            refused("octo/sp/extra").reason(),
            "the repository name carries a character outside GitHub's repository alphabet \
             (letters, digits, '-', '_', '.')"
        );
        assert_eq!(refused("").reason(), "no '/' — the slug is not owner/name");
    }

    #[test]
    fn the_owner_rules_hold() {
        assert_eq!(refused("/repo").reason(), "the owner half is empty");
        assert_eq!(
            refused("-o/repo").reason(),
            "the owner starts or ends with '-'"
        );
        assert_eq!(
            refused("o-/repo").reason(),
            "the owner starts or ends with '-'"
        );
        assert_eq!(
            refused("o ctocat/repo").reason(),
            "the owner carries a character outside GitHub's login alphabet (letters, digits, '-')"
        );
        assert_eq!(
            refused("oc.to/repo").reason(),
            "the owner carries a character outside GitHub's login alphabet (letters, digits, '-')"
        );
        // A second '/' rides the repository half, here as traversal text.
        assert_eq!(
            refused("o/repo/../..").reason(),
            "the repository name contains '..' (a path-traversal sequence)"
        );
        // Exactly at and one over the 39-character limit.
        assert!(is_valid(&format!("{}/repo", "o".repeat(39))));
        assert_eq!(
            refused(&format!("{}/repo", "o".repeat(40))).reason(),
            "the owner is over 39 characters"
        );
    }

    #[test]
    fn the_repository_rules_hold() {
        assert_eq!(refused("octo/").reason(), "the repository half is empty");
        assert_eq!(
            refused("octo/ sp").reason(),
            "the repository name carries a character outside GitHub's repository alphabet \
             (letters, digits, '-', '_', '.')"
        );
        assert_eq!(
            refused("octo/sp ace").reason(),
            "the repository name carries a character outside GitHub's repository alphabet \
             (letters, digits, '-', '_', '.')"
        );
        // Exactly at and one over the 100-character limit.
        assert!(is_valid(&format!("octo/{}", "a".repeat(100))));
        assert_eq!(
            refused(&format!("octo/{}", "a".repeat(101))).reason(),
            "the repository name is over 100 characters"
        );
    }

    #[test]
    fn path_traversal_is_refused_wherever_it_hides() {
        assert_eq!(
            refused("octo/..").reason(),
            "the repository name contains '..' (a path-traversal sequence)"
        );
        assert_eq!(
            refused("octo/../etc").reason(),
            "the repository name contains '..' (a path-traversal sequence)"
        );
        assert_eq!(
            refused("octo/sp/..").reason(),
            "the repository name contains '..' (a path-traversal sequence)"
        );
        assert_eq!(
            refused("octo/a..b").reason(),
            "the repository name contains '..' (a path-traversal sequence)"
        );
        assert_eq!(
            refused("octo/..leading").reason(),
            "the repository name contains '..' (a path-traversal sequence)"
        );
        assert_eq!(
            refused("octo/trailing..").reason(),
            "the repository name contains '..' (a path-traversal sequence)"
        );
    }

    #[test]
    fn all_dot_names_are_refused_but_the_dot_prefix_is_not() {
        assert_eq!(
            refused("octo/.").reason(),
            "the repository name is all dots"
        );
        assert_eq!(
            refused("octo/...").reason(),
            "the repository name contains '..' (a path-traversal sequence)"
        );
        assert!(is_valid("octo/.github"), "the special case stays valid");
        assert!(is_valid("octo/.g"), "one dot then a letter is a name");
    }

    #[test]
    fn display_spells_the_refused_text_and_reason() {
        let e = refused("octo/..");
        assert_eq!(
            e.to_string(),
            "\"..\": the repository name contains '..' (a path-traversal sequence)"
        );
        let e = refused("no-slash");
        assert_eq!(
            e.to_string(),
            "\"no-slash\": no '/' — the slug is not owner/name"
        );
    }

    #[test]
    fn is_valid_agrees_with_parse() {
        for text in ["octo/.github", "octo/spiral", "Octocat/hello_world-1"] {
            assert!(is_valid(text), "{text} parses");
        }
        for text in [
            "octo/..", "octo/", "/sp", "no slash", "octo/", "o-/r", ".o/r",
        ] {
            assert!(!is_valid(text), "{text} is refused");
        }
        // The leading-hyphen owner: the alphabet is fine, the edge is not.
        assert!(!is_valid("-octo/r"));
    }
}
