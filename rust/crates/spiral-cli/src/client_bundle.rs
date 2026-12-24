//! spiral_cli::client_bundle — the hash-verified bundled web client
//! (issue #1644, SPR-1410).
//!
//! The dashboard client is a first-class artifact of the server build:
//! every client file carries its path, size and sha256 in a manifest,
//! the manifest travels with the server artifact, and `spiral serve`
//! verifies what it serves before serving it. A build/install mismatch
//! therefore fails loudly (naming the offending file) instead of
//! surfacing as a blank dashboard at runtime.
//!
//! Three states, always visible:
//!   - `verified` — an embedded manifest (or a launcher-supplied one)
//!     matched every byte;
//!   - `unavailable` — no embedded client and no launcher flag; the API
//!     and the page say so, never a silent empty serve;
//!   - `unverified` — a legacy install predating manifests (no embedded
//!     manifest, but an embedded client): served best-effort with the
//!     `unverified` marker so old slots are never bricked.
//!
//! Hashing is reproducible: sha256 over file bytes, the manifest sorted
//! by path — two builds of identical inputs produce identical hashes.

use serde_json::{json, Value};

/// One verified client file: manifest entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

impl ClientFile {
    /// The manifest-entry JSON shape (path, size, sha256).
    pub fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "size": self.size,
            "sha256": self.sha256,
        })
    }
}

/// The client state of a running server: what `/api/client` and the
/// `client` field of the lifecycle payload report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientState {
    /// An embedded (or launcher-supplied) client whose every file
    /// matches the manifest; the version stamp includes the hashed set.
    Verified {
        version: String,
        files: Vec<ClientFile>,
    },
    /// A legacy install (no manifest) serving its embedded client
    /// best-effort, with this marker so consumers can tell it is not
    /// hash-verified.
    Unverified { version: String },
    /// No client at all (stripped build, no launcher flag). The API and
    /// the page expose this state; the server never silently serves an
    /// empty client.
    Unavailable { reason: String },
}

impl ClientState {
    /// The JSON shape reported by the API (`client` field).
    pub fn to_json(&self) -> Value {
        match self {
            ClientState::Verified { version, files } => json!({
                "state": "verified",
                "version": version,
                "file_count": files.len(),
                "files": files.iter().map(ClientFile::to_json).collect::<Vec<_>>(),
            }),
            ClientState::Unverified { version } => json!({
                "state": "unverified",
                "version": version,
                "file_count": 0,
                "files": [],
            }),
            ClientState::Unavailable { reason } => json!({
                "state": "unavailable",
                "version": null,
                "file_count": 0,
                "files": [],
                "reason": reason,
            }),
        }
    }

    /// The version marker (`null` when unavailable).
    pub fn version(&self) -> Option<&str> {
        match self {
            ClientState::Verified { version, .. } => Some(version),
            ClientState::Unverified { version } => Some(version),
            ClientState::Unavailable { .. } => None,
        }
    }

    /// The state name as the API spells it.
    pub fn state(&self) -> &'static str {
        match self {
            ClientState::Verified { .. } => "verified",
            ClientState::Unverified { .. } => "unverified",
            ClientState::Unavailable { .. } => "unavailable",
        }
    }
}

/// The state of the client the server would serve right now.
///
/// Resolution order:
///   1. an embedded manifest + files (the full build): verify every
///      entry against the embedded bytes;
///   2. no embedded manifest but an embedded client: the legacy path —
///      serve best-effort, marked `unverified`;
///   3. nothing embedded: the launcher-supplied client directory (flag
///      or env), verified with the same rules;
///   4. nothing at all: `unavailable` — loud, never silent.
pub fn resolve_state(
    embedded_manifest: Option<&[u8]>,
    embedded_files: &[(&str, &[u8])],
    supplied_dir: Option<&str>,
) -> ClientState {
    if let Some(manifest_bytes) = embedded_manifest {
        match build_from_bytes(manifest_bytes, embedded_files) {
            Ok(state) => return state,
            Err(problem) => return unavailable_from_problem(&problem),
        }
    }
    if !embedded_files.is_empty() {
        // Legacy install (pre-manifest): best-effort serve, marked.
        let version = legacy_version(embedded_files);
        return ClientState::Unverified { version };
    }
    if let Some(dir) = supplied_dir.map(str::trim).filter(|d| !d.is_empty()) {
        return match load_supplied(dir) {
            Ok(state) => state,
            Err(problem) => unavailable_from_problem(&problem),
        };
    }
    ClientState::Unavailable {
        reason: "no embedded client and no --client-dir supplied".to_string(),
    }
}

/// The startup warning the binary prints when the state is not a
/// clean `verified`: loud, on stderr, with the offending path when a
/// manifest mismatch is the cause.
pub fn startup_warning(state: &ClientState) -> Option<String> {
    match state {
        ClientState::Verified { .. } => None,
        ClientState::Unverified { version } => Some(format!(
            "spiral serve: WARNING: serving a legacy (pre-manifest) client \
             {version}: not hash-verified"
        )),
        ClientState::Unavailable { reason } => Some(format!(
            "spiral serve: WARNING: client unavailable ({reason}); the API \
             reports client: unavailable and the dashboard renders a \
             client-unavailable notice"
        )),
    }
}

fn unavailable_from_problem(problem: &str) -> ClientState {
    ClientState::Unavailable {
        reason: problem.to_string(),
    }
}

/// The version stamp of a legacy client: a stable marker derived from
/// the file count so consumers can tell "old build" from "new build".
fn legacy_version(files: &[(&str, &[u8])]) -> String {
    let joined = files
        .iter()
        .map(|(p, b)| format!("{p}:{}", b.len()))
        .collect::<Vec<_>>()
        .join("|");
    format!(
        "legacy-{}",
        spiral_core::automation::sha256_hex(joined.as_bytes())
            .chars()
            .take(12)
            .collect::<String>()
    )
}

// ------------------------------------------------------------ the packager

/// Build a manifest from a dist directory: one entry per file,
/// deterministic (sorted by path), rejecting duplicates, absolute
/// paths, parent traversal and symlink entries. This is the build-time
/// packager step the release pipeline runs before embedding.
pub fn pack(dist_dir: &str) -> Result<Vec<ClientFile>, String> {
    let root = std::path::Path::new(dist_dir);
    if !root.is_dir() {
        return Err(format!("client bundle: {:?} is not a directory", dist_dir));
    }
    let mut entries: Vec<ClientFile> = Vec::new();
    collect_dir(root, root, &mut entries)?;
    // Deterministic order: sorted by path — the manifest, and every
    // build of it, is byte-stable for identical inputs.
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

/// Build a deterministic manifest over an in-memory (path, bytes) table
/// — the embedded-client packager step: one entry per file, sorted by
/// path, rejecting duplicate paths and unsafe paths. The same rules as
/// [`pack`], so an embedded table and a dist directory hash identically.
pub fn manifest_from_table(files: &[(&str, &[u8])]) -> Result<Vec<ClientFile>, String> {
    let mut entries: Vec<ClientFile> = Vec::with_capacity(files.len());
    for (path, bytes) in files {
        check_path(path)?;
        if entries.iter().any(|e| e.path == *path) {
            return Err(format!("client bundle: duplicate path {path}"));
        }
        entries.push(ClientFile {
            path: (*path).to_string(),
            size: bytes.len() as u64,
            sha256: spiral_core::automation::sha256_hex(bytes),
        });
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

fn collect_dir(
    root: &std::path::Path,
    dir: &std::path::Path,
    entries: &mut Vec<ClientFile>,
) -> Result<(), String> {
    let mut read_dir = std::fs::read_dir(dir)
        .map_err(|e| format!("client bundle: cannot read {}: {}", dir.display(), e))?;
    let mut paths: Vec<std::path::PathBuf> = Vec::new();
    loop {
        match read_dir.next() {
            Some(Ok(entry)) => paths.push(entry.path()),
            Some(Err(e)) => {
                return Err(format!(
                    "client bundle: cannot read {}: {}",
                    dir.display(),
                    e
                ))
            }
            None => break,
        }
    }
    paths.sort(); // deterministic walk order
    for path in paths {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if name == "." || name == ".." {
            continue;
        }
        let file_type = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("client bundle: cannot stat {}: {}", path.display(), e))?
            .file_type();
        if file_type.is_symlink() {
            return Err(format!(
                "client bundle: refusing symlink entry {}",
                path.display()
            ));
        }
        if file_type.is_dir() {
            collect_dir(root, &path, entries)?;
            continue;
        }
        if !file_type.is_file() {
            return Err(format!(
                "client bundle: refusing non-file entry {}",
                path.display()
            ));
        }
        let rel = path
            .strip_prefix(root)
            .map_err(|e| format!("client bundle: {}: {}", path.display(), e))?;
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if rel_str.contains('\\') || rel_str.starts_with('/') {
            return Err(format!(
                "client bundle: refusing unsafe path {}",
                rel.display()
            ));
        }
        let bytes = std::fs::read(&path)
            .map_err(|e| format!("client bundle: cannot read {}: {}", path.display(), e))?;
        let entry = ClientFile {
            path: rel_str.clone(),
            size: bytes.len() as u64,
            sha256: spiral_core::automation::sha256_hex(&bytes),
        };
        if entries.iter().any(|e| e.path == rel_str) {
            return Err(format!("client bundle: duplicate path {}", rel.display()));
        }
        entries.push(entry);
    }
    Ok(())
}

/// Serialize a file list to the manifest JSON (deterministic: the list
/// must already be sorted; the serializer preserves order).
pub fn manifest_json(files: &[ClientFile]) -> Value {
    json!({
        "manifest": 1,
        "files": files.iter().map(|f| json!({
            "path": f.path,
            "size": f.size,
            "sha256": f.sha256,
        })).collect::<Vec<_>>(),
    })
}

/// Parse + validate a manifest document. Rejects: an unknown manifest
/// shape, a missing `files` array, duplicate paths, absolute paths,
/// parent traversal, and any entry whose bytes are missing or mismatch.
/// Returns the parsed entries on success.
pub fn parse_manifest(manifest_bytes: &[u8]) -> Result<Vec<ClientFile>, String> {
    let doc: Value = serde_json::from_slice(manifest_bytes)
        .map_err(|e| format!("client bundle: manifest is not valid JSON: {}", e))?;
    let version = doc
        .get("manifest")
        .and_then(Value::as_u64)
        .ok_or_else(|| "client bundle: manifest lacks a \"manifest\" version".to_string())?;
    if version != 1 {
        return Err(format!(
            "client bundle: unsupported manifest version {version} (expected 1)"
        ));
    }
    let files_value = doc
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| "client bundle: manifest lacks a \"files\" array".to_string())?;
    let mut files: Vec<ClientFile> = Vec::with_capacity(files_value.len());
    for entry in files_value {
        let path = entry
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| "client bundle: manifest entry lacks a \"path\"".to_string())?;
        let size = entry
            .get("size")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("client bundle: entry {path} lacks a \"size\""))?;
        let sha256 = entry
            .get("sha256")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("client bundle: entry {path} lacks a \"sha256\""))?;
        check_path(path)?;
        if files.iter().any(|f| f.path == path) {
            return Err(format!("client bundle: duplicate path {path} in manifest"));
        }
        files.push(ClientFile {
            path: path.to_string(),
            size,
            sha256: sha256.to_string(),
        });
    }
    Ok(files)
}

/// The path rules every manifest and every supplied file must pass:
/// relative, no parent traversal, no backslash separators, no drive
/// letter, not empty.
pub fn check_path(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("client bundle: empty file path".to_string());
    }
    if path.starts_with('/') || path.starts_with('\\') {
        return Err(format!("client bundle: refusing absolute path {path}"));
    }
    if path.starts_with("file:") || path.chars().nth(1) == Some(':') {
        return Err(format!("client bundle: refusing absolute path {path}"));
    }
    if path.contains("..") {
        return Err(format!(
            "client bundle: refusing parent-traversal path {path}"
        ));
    }
    if path.contains('\\') {
        return Err(format!("client bundle: refusing backslash path {path}"));
    }
    Ok(())
}

/// A file-lookup callback for [`verify_entries`]: given a manifest
/// path, return the bytes (or `None` if missing, or an error).
type FileLookup<'a> = &'a dyn Fn(&str) -> Result<Option<Vec<u8>>, String>;

/// Verify every manifest entry against the supplied bytes (the
/// embedded files, or the files of a launcher-supplied directory).
/// Every failure names the offending path.
pub fn verify_entries(
    entries: &[ClientFile],
    lookup: FileLookup,
) -> Result<Vec<ClientFile>, String> {
    let mut verified = Vec::with_capacity(entries.len());
    for entry in entries {
        let bytes = lookup(&entry.path)?.ok_or_else(|| {
            format!(
                "client bundle: manifest references missing file {}",
                entry.path
            )
        })?;
        if bytes.len() as u64 != entry.size {
            return Err(format!(
                "client bundle: size mismatch for {}: manifest says {}, found {}",
                entry.path,
                entry.size,
                bytes.len()
            ));
        }
        let actual = spiral_core::automation::sha256_hex(&bytes);
        if actual != entry.sha256 {
            return Err(format!(
                "client bundle: hash mismatch for {}: manifest says {}, found {}",
                entry.path, entry.sha256, actual
            ));
        }
        verified.push(entry.clone());
    }
    // Deterministic order for the served file list.
    verified.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(verified)
}

/// The client version stamp: `client/<sha12-of-manifest>` — the stamp
/// changes with the hashed file set, so a client version is a content
/// address (issue #1644 acceptance: the stamp "includes the hashed
/// file set").
pub fn version_stamp(entries: &[ClientFile]) -> String {
    let mut joined = String::new();
    for entry in entries {
        joined.push_str(&entry.path);
        joined.push(':');
        joined.push_str(&entry.sha256);
        joined.push('\n');
    }
    format!(
        "client/{}",
        spiral_core::automation::sha256_hex(joined.as_bytes())
            .chars()
            .take(12)
            .collect::<String>()
    )
}

/// Build a verified state from manifest bytes and the embedded file
/// table (path, bytes) — the embedded-artifact path.
pub fn build_from_bytes(
    manifest_bytes: &[u8],
    embedded: &[(&str, &[u8])],
) -> Result<ClientState, String> {
    let entries = parse_manifest(manifest_bytes)?;
    let table: std::collections::HashMap<&str, &[u8]> = embedded.iter().copied().collect();
    let verified = verify_entries(&entries, &|path| match table.get(path) {
        Some(bytes) => Ok(Some(bytes.to_vec())),
        None => Ok(None),
    })?;
    Ok(ClientState::Verified {
        version: version_stamp(&verified),
        files: verified,
    })
}

/// Load + verify a launcher-supplied client directory: the directory
/// must hold a `client-manifest.json` (or `manifest.json`) and every
/// file the manifest names. The same rules as the embedded path.
pub fn load_supplied(dir: &str) -> Result<ClientState, String> {
    let root = std::path::Path::new(dir);
    if !root.is_dir() {
        return Err(format!(
            "client bundle: supplied client dir {:?} is not a directory",
            dir
        ));
    }
    let manifest_path = ["client-manifest.json", "manifest.json"]
        .iter()
        .map(|name| root.join(name))
        .find(|p| p.is_file())
        .ok_or_else(|| {
            format!(
                "client bundle: supplied client dir {:?} has no client-manifest.json",
                dir
            )
        })?;
    let manifest_bytes = std::fs::read(&manifest_path).map_err(|e| {
        format!(
            "client bundle: cannot read {}: {}",
            manifest_path.display(),
            e
        )
    })?;
    let entries = parse_manifest(&manifest_bytes)?;
    let verified = verify_entries(&entries, &|path| {
        let full = root.join(path);
        match std::fs::symlink_metadata(&full) {
            Err(_) => Ok(None),
            Ok(meta) if meta.file_type().is_symlink() => {
                Err(format!("client bundle: refusing symlink entry {}", path))
            }
            Ok(meta) if !meta.is_file() => {
                Err(format!("client bundle: {} is not a regular file", path))
            }
            Ok(_) => std::fs::read(&full)
                .map(Some)
                .map_err(|e| format!("client bundle: cannot read {}: {}", full.display(), e)),
        }
    })?;
    Ok(ClientState::Verified {
        version: version_stamp(&verified),
        files: verified,
    })
}
