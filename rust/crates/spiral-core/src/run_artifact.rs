//! spiral_core::run_artifact — the run-detail artifact download's
//! naming (issue #289). A downloadable artifact is only as useful as
//! its name is honest: gzip-compressed tarballs saved with the plain
//! `.tar` name break the extraction tools downstream ("not in gzip
//! format"), and a plain tarball renamed `.tar.gz` breaks them the
//! other way. The name must follow the payload, not the wish.
//!
//! The module holds the pure half the download edges agree on:
//!
//!   - [`encoding_is_gzip`], the content-encoding header read — the
//!     server said `gzip`, so it is;
//!   - [`is_gzip_signature`], the payload sniff — the gzip magic
//!     (the two bytes `1f 8b`) says compressed even when the header
//!     never did;
//!   - [`is_compressed`], the decision: the header when it speaks, the
//!     signature when it doesn't (the pitfall: servers that leave the
//!     header off still serve real gzip bodies);
//!   - [`artifact_filename`], the download name — the artifact's stem
//!     plus the extension the payload earned (`.tar.gz` compressed,
//!     `.tar` uncompressed), never a doubled one.
//!
//! Pure domain data — takes data, returns data (ADR-0001 D2).

/// The gzip magic's first two bytes: every gzip member (RFC 1952)
/// starts `1f 8b`.
pub const GZIP_SIGNATURE: [u8; 2] = [0x1f, 0x8b];

/// Whether a content-encoding header (as the wire carries it, or
/// `None` when absent) says the payload is gzip.
pub fn encoding_is_gzip(content_encoding: Option<&str>) -> bool {
    content_encoding.is_some_and(|value| {
        // The header is `gzip` or a list ("gzip, br"); `x-gzip` is
        // the same format by its other name. Match on the token, the
        // header's capitalization notwithstanding.
        value.split(',').any(|token| {
            token.trim().eq_ignore_ascii_case("gzip") || token.trim().eq_ignore_ascii_case("x-gzip")
        })
    })
}

/// Whether the payload's first bytes are the gzip magic — the sniff
/// that stays right when the headers did not.
pub fn is_gzip_signature(first_bytes: &[u8]) -> bool {
    first_bytes.len() >= 2 && first_bytes[..2] == GZIP_SIGNATURE
}

/// Whether the download payload is gzip-compressed: the content-encoding
/// header when it speaks, the payload's signature when it does not.
pub fn is_compressed(content_encoding: Option<&str>, first_bytes: &[u8]) -> bool {
    encoding_is_gzip(content_encoding) || is_gzip_signature(first_bytes)
}

/// The filename a download of this payload carries (issue #289):
/// `artifact`'s stem plus the extension the payload earns —
/// `.tar.gz` when gzip-compressed (by the content-encoding header or
/// the payload's own signature), `.tar` when it is not.
///
/// The guard against a double extension: a stem that already ends
/// `.tar` loses that tail first, so `artifact.tar` served gzip is
/// `artifact.tar.gz`, never `artifact.tar.tar.gz` (and never
/// `artifact.tar.gz.tar` — a `.tar.gz` tail is stripped before the
/// decision, so naming an already-named artifact is idempotent).
pub fn artifact_filename(
    artifact: &str,
    content_encoding: Option<&str>,
    first_bytes: &[u8],
) -> String {
    let artifact = artifact.trim();
    let stem = artifact
        .strip_suffix(".tar.gz")
        .or_else(|| artifact.strip_suffix(".tar"))
        .unwrap_or(artifact);
    let stem = stem.strip_suffix(".gz").unwrap_or(stem);
    let extension = if is_compressed(content_encoding, first_bytes) {
        ".tar.gz"
    } else {
        ".tar"
    };
    format!("{stem}{extension}")
}

#[cfg(test)]
mod tests {
    use super::*;

    // The gzip magic on file: 1f 8b, then a version byte.
    const GZIP_HEAD: &[u8] = &[0x1f, 0x8b, 0x08, 0x00];
    const PLAIN_HEAD: &[u8] = &[0x2d, 0x2d, 0x2d];

    // Regression (issue #289, acceptance criterion 6): a gzip-compressed
    // artifact downloads as `.tar.gz`. Both signals the issue names —
    // the content-encoding header and the payload's own signature —
    // count, and either alone is enough (the pitfall: a server that
    // skips the header still serves real gzip bodies).
    #[test]
    fn a_gzip_compressed_artifact_names_tar_gz() {
        assert_eq!(
            artifact_filename("trace-lifecycle", Some("gzip"), PLAIN_HEAD),
            "trace-lifecycle.tar.gz",
            "the header alone settles it"
        );
        assert_eq!(
            artifact_filename("trace-lifecycle", None, GZIP_HEAD),
            "trace-lifecycle.tar.gz",
            "the signature alone settles it too"
        );
        assert_eq!(
            artifact_filename("trace-lifecycle", Some("gzip"), &[]),
            "trace-lifecycle.tar.gz",
            "an empty body keeps the header's verdict"
        );
    }

    // Regression (issue #289, acceptance criterion 6): an uncompressed
    // tarball keeps the plain `.tar` name — never a gzip lie for a
    // payload that is not.
    #[test]
    fn an_uncompressed_artifact_names_tar() {
        assert_eq!(
            artifact_filename("trace-lifecycle", None, PLAIN_HEAD),
            "trace-lifecycle.tar"
        );
        assert_eq!(
            artifact_filename("trace-lifecycle", Some(""), GZIP_HEAD),
            "trace-lifecycle.tar.gz",
            "an empty header defers to the payload, and the payload says gzip"
        );
        assert_eq!(
            artifact_filename("trace-lifecycle", Some("br"), PLAIN_HEAD),
            "trace-lifecycle.tar",
            "another encoding is not gzip"
        );
    }

    // The names list is case-insensitive and list-tolerant ("gzip,
    // br"), the way the wire spells it.
    #[test]
    fn the_header_read_is_token_wise_and_case_insensitive() {
        assert!(encoding_is_gzip(Some("GZIP")));
        assert!(encoding_is_gzip(Some("gzip, br")));
        assert!(encoding_is_gzip(Some("x-gzip")));
        assert!(!encoding_is_gzip(Some("br")));
        assert!(!encoding_is_gzip(Some("")));
        assert!(!encoding_is_gzip(None));
        assert!(is_gzip_signature(GZIP_HEAD));
        assert!(!is_gzip_signature(&[]));
        assert!(!is_gzip_signature(&[0x1f]));
        assert!(!is_gzip_signature(&[0x1f, 0x8a]));
    }

    // The pitfall guard: a stem that already carries a tar tail is
    // renamed, not doubled — `.tar` served gzip becomes `.tar.gz`,
    // and naming an already-named artifact again is idempotent.
    #[test]
    fn the_extension_never_doubles() {
        assert_eq!(
            artifact_filename("trace-lifecycle.tar", Some("gzip"), &[]),
            "trace-lifecycle.tar.gz"
        );
        assert_eq!(
            artifact_filename("trace-lifecycle.tar.gz", Some("gzip"), &[]),
            "trace-lifecycle.tar.gz",
            "renaming a named artifact is a no-op"
        );
        assert_eq!(
            artifact_filename("trace-lifecycle.tar", None, PLAIN_HEAD),
            "trace-lifecycle.tar"
        );
        // A short stem stays sane either way.
        assert_eq!(artifact_filename("a", Some("gzip"), &[]), "a.tar.gz");
        assert_eq!(artifact_filename("a", None, PLAIN_HEAD), "a.tar");
    }
}
