//! spiral_store::secrets — the hardened secrets directory (issue #3154).
//!
//! One directory, `<data root>/secrets`, holds stored and per-run
//! delivered secret files. On Windows its security descriptor is an
//! explicit DACL granting access only to the current user and `SYSTEM`
//! (`S-1-5-18`), with inheritance disabled (`SE_DACL_PROTECTED`); every
//! file written inside it receives that same DACL at creation time,
//! never by inheritance and never via portable `chmod` (which Windows
//! ignores).
//!
//! Non-negotiable rules enforced here:
//! - Missing native ACL binding blocks startup (`NativeBindingUnavailable`);
//!   there is no unprotected fallback and no secret file is written.
//! - Volumes without ACL support (FAT/exFAT) produce a distinct
//!   [`HardeningState::WarningNoAcl`] state and refuse secret writes.
//! - Ownership is taken on foreign-owned objects **before** the DACL is
//!   replaced.
//! - The grant list is built only from the current user and `SYSTEM` —
//!   never copied from a parent directory's ACEs.
//! - Conditional and object-specific ACEs are either carried forward
//!   verbatim ([`ConditionalAcePolicy::Preserve`]) or explicitly rejected
//!   ([`ConditionalAcePolicy::Reject`]), never silently dropped.
//! - Recursive hardening never follows junctions or symbolic links.
//! - Delivered files survive restarts and retries: re-hardening is
//!   in-place and never deletes files a retry still needs.
//!
//! ACL primitives sit behind [`AclBackend`]. On Windows the default is
//! [`Win32AclBackend`], which calls Win32 `advapi32`/`kernel32` directly
//! (no third-party crate, per ADR-0001 D13). On other hosts (and in unit
//! tests that simulate missing bindings, FAT/exFAT volumes, foreign
//! owners and sandbox tokens) the default is [`SimulatedAclBackend`],
//! which models the exact same DACL semantics over real files on disk;
//! `can_read` always evaluates the DACL itself, never POSIX mode bits.

pub use spiral_core::secrets::{HardeningState, SecretsHardening};
use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

/// Directory name under the Spiral data root.
pub const SECRETS_DIR_NAME: &str = "secrets";
/// Well-known `NT AUTHORITY\SYSTEM` SID.
pub const SYSTEM_SID: &str = "S-1-5-18";
/// Well-known `Everyone` SID.
pub const EVERYONE_SID: &str = "S-1-1-0";

/// Lock a mutex without panicking on poisoning (a panicking test must not
/// wedge the rest of the process).
fn lock<'a, T>(m: &'a Mutex<T>) -> MutexGuard<'a, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn is_reparse_metadata(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn is_reparse_path(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| is_reparse_metadata(&meta))
}

/// Apply restrictive POSIX mode bits as defence-in-depth hygiene on Unix
/// only. Never used to grant or deny DACL access, never called on Windows.
#[cfg(unix)]
fn unix_hygiene(path: &Path, is_dir: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if is_dir { 0o700 } else { 0o600 };
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn unix_hygiene(_path: &Path, _is_dir: bool) {}

// ------------------------------------------------------------ DACL model

/// The kind of an ACE, mapped from its SDDL type code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AceKind {
    Allow,
    Deny,
    ObjectAllow,
    ObjectDeny,
    CallbackAllow,
    CallbackDeny,
    Other,
}

impl AceKind {
    fn from_sddl(code: &str) -> Self {
        match code {
            "A" => AceKind::Allow,
            "D" => AceKind::Deny,
            "OA" => AceKind::ObjectAllow,
            "OD" => AceKind::ObjectDeny,
            "XA" => AceKind::CallbackAllow,
            "XD" => AceKind::CallbackDeny,
            _ => AceKind::Other,
        }
    }

    /// Conditional (callback) or object-specific ACE — must never be
    /// silently dropped when rewriting a DACL.
    pub fn is_conditional_or_object(self) -> bool {
        matches!(
            self,
            AceKind::ObjectAllow
                | AceKind::ObjectDeny
                | AceKind::CallbackAllow
                | AceKind::CallbackDeny
        )
    }

    pub fn is_allow(self) -> bool {
        matches!(
            self,
            AceKind::Allow | AceKind::ObjectAllow | AceKind::CallbackAllow
        )
    }

    pub fn is_deny(self) -> bool {
        matches!(
            self,
            AceKind::Deny | AceKind::ObjectDeny | AceKind::CallbackDeny
        )
    }
}

/// One ACE of a DACL. `raw` is the complete verbatim SDDL token
/// (`(type;flags;mask;object;inherit;SID[;condition])`), so carrying an
/// ACE forward never loses flags, GUIDs or conditions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ace {
    pub kind: AceKind,
    pub sid: String,
    pub mask: String,
    pub flags: String,
    pub condition: Option<String>,
    pub raw: String,
}

impl Ace {
    /// A plain non-inheritable full-control Allow ACE for `sid`.
    pub fn allow(sid: impl Into<String>) -> Self {
        let sid = sid.into();
        let raw = format!("(A;;FA;;;{sid})");
        Self {
            kind: AceKind::Allow,
            sid,
            mask: "FA".to_string(),
            flags: String::new(),
            condition: None,
            raw,
        }
    }

    pub fn from_raw(token: &str) -> Self {
        parse_ace_token(token)
    }

    pub fn is_inherited(&self) -> bool {
        self.flags.contains('I')
    }

    pub fn is_conditional_or_object(&self) -> bool {
        self.kind.is_conditional_or_object() || self.condition.is_some()
    }

    /// Copy without the inheritance-inherited flag (`I` stripped from
    /// ACE flags, SDDL regenerated). Used only when explicitly asked to
    /// de-inherit an ACE; the hardener never needs to copy parent ACEs.
    pub fn with_raw(mut self, raw: impl Into<String>) -> Self {
        self.raw = raw.into();
        self
    }
}

/// Parse one SDDL ACE token `( ... )`, preserving `raw` verbatim.
pub fn parse_ace_token(token: &str) -> Ace {
    let trimmed = token.trim();
    let inner = trimmed
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(trimmed);
    let parts: Vec<&str> = inner.split(';').collect();
    let kind = AceKind::from_sddl(parts.first().copied().unwrap_or(""));
    let flags = parts.get(1).copied().unwrap_or("").to_string();
    let mask = parts.get(2).copied().unwrap_or("").to_string();
    let sid = parts.get(5).copied().unwrap_or("").to_string();
    let condition = if parts.len() > 6 {
        let joined = parts[6..].join(";");
        if joined.is_empty() {
            None
        } else {
            Some(joined)
        }
    } else {
        None
    };
    Ace {
        kind,
        sid,
        mask,
        flags,
        condition,
        raw: if trimmed.starts_with('(') && trimmed.ends_with(')') {
            trimmed.to_string()
        } else {
            format!("({inner})")
        },
    }
}

/// Extract the balanced `(...)` tokens inside a DACL body.
fn extract_parens(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = None;
    let mut in_quote = false;
    for (idx, ch) in body.char_indices() {
        if ch == '"' {
            in_quote = !in_quote;
        }
        if in_quote {
            continue;
        }
        match ch {
            '(' => {
                if depth == 0 {
                    start = Some(idx);
                }
                depth += 1;
            }
            ')' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    if let Some(s) = start.take() {
                        out.push(body[s..=idx].to_string());
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Format a DACL SDDL string (`D:P` protected, or `D:` unprotected) from
/// the exact ACE list supplied. Callers pass only the grants they mean.
pub fn format_dacl_sddl(aces: &[Ace], inheritance_disabled: bool) -> String {
    let mut out = if inheritance_disabled {
        "D:P".to_string()
    } else {
        "D:".to_string()
    };
    for ace in aces {
        out.push_str(&ace.raw);
    }
    out
}

/// Parse a full security descriptor SDDL string (`O:...D:...`).
pub fn parse_security_descriptor_sddl(sddl: &str) -> (String, bool, Vec<Ace>) {
    let mut owner = String::new();
    let mut inheritance_disabled = false;
    let mut aces = Vec::new();

    // Find top-level section markers (`O:`, `G:`, `D:`, `S:`) outside parens.
    let mut markers: Vec<(usize, char)> = Vec::new();
    let mut depth = 0usize;
    let mut in_quote = false;
    let bytes = sddl.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let ch = sddl[i..].chars().next().unwrap_or('\0');
        if ch == '"' {
            in_quote = !in_quote;
        }
        if !in_quote {
            match ch {
                '(' => depth += 1,
                ')' if depth > 0 => depth -= 1,
                ':' if depth == 0 && i >= 1 => {
                    let prev = bytes[i - 1] as char;
                    if prev.is_ascii_alphabetic() {
                        markers.push((i - 1, prev));
                    }
                }
                _ => {}
            }
        }
        i += ch.len_utf8();
    }

    for (idx, (pos, tag)) in markers.iter().enumerate() {
        let end = markers
            .get(idx + 1)
            .map(|(next, _)| *next)
            .unwrap_or(sddl.len());
        let section = &sddl[pos + 2..end];
        match tag {
            'O' => owner = section.to_string(),
            'D' => {
                let header_end = section.find('(').unwrap_or(section.len());
                let header = &section[..header_end];
                inheritance_disabled = header.contains('P');
                for token in extract_parens(&section[header_end..]) {
                    aces.push(parse_ace_token(&token));
                }
            }
            _ => {}
        }
    }
    (owner, inheritance_disabled, aces)
}

/// Evaluate a DACL for `principal_sid` (Windows access-check order: deny
/// ACEs before allow ACEs). This is the ONLY access check `can_read`
/// uses — never POSIX chmod bits.
pub fn dacl_allows(aces: &[Ace], principal_sid: &str) -> bool {
    for ace in aces {
        if ace.kind.is_deny() && (ace.sid == principal_sid || ace.sid == EVERYONE_SID) {
            return false;
        }
    }
    for ace in aces {
        if ace.kind.is_allow() && (ace.sid == principal_sid || ace.sid == EVERYONE_SID) {
            return true;
        }
    }
    false
}

/// Owner and DACL of one filesystem object (never follows reparse points).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectSecurity {
    pub owner: String,
    pub inheritance_disabled: bool,
    pub aces: Vec<Ace>,
    pub is_reparse_point: bool,
}

impl ObjectSecurity {
    pub fn sddl(&self) -> String {
        format!(
            "O:{}{}",
            self.owner,
            format_dacl_sddl(&self.aces, self.inheritance_disabled)
        )
    }

    /// The SIDs granted access (Allow-family ACEs) by this DACL.
    pub fn grant_sids(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for ace in &self.aces {
            if ace.kind.is_allow() && !out.contains(&ace.sid) {
                out.push(ace.sid.clone());
            }
        }
        out
    }
}

// --------------------------------------------------------------- errors

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretsError {
    /// Native ACL binding unavailable — must block daemon startup.
    NativeBindingUnavailable,
    /// Secret writes refused in a non-protected hardening state (e.g.
    /// `WarningNoAcl` on FAT/exFAT).
    WritesRefused(HardeningState),
    /// A conditional or object-specific ACE was rejected rather than
    /// silently dropped (under `ConditionalAcePolicy::Reject`).
    ConditionalOrObjectAce {
        path: PathBuf,
        ace: String,
    },
    /// Principal is denied by the object's DACL.
    AccessDenied(PathBuf),
    InvalidSecretName(String),
    Acl {
        path: PathBuf,
        message: String,
    },
    Io(String),
}

impl std::fmt::Display for SecretsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SecretsError::NativeBindingUnavailable => write!(
                f,
                "native ACL binding is unavailable; refusing to start with unprotected secrets"
            ),
            SecretsError::WritesRefused(state) => write!(
                f,
                "secret writes refused: secrets directory hardening state is '{state}'"
            ),
            SecretsError::ConditionalOrObjectAce { path, ace } => write!(
                f,
                "conditional or object-specific ACE on {} explicitly rejected (never silently dropped): {ace}",
                path.display()
            ),
            SecretsError::AccessDenied(path) => {
                write!(f, "access denied by DACL: {}", path.display())
            }
            SecretsError::InvalidSecretName(name) => write!(f, "invalid secret file name: {name:?}"),
            SecretsError::Acl { path, message } => {
                write!(f, "ACL operation failed on {}: {message}", path.display())
            }
            SecretsError::Io(msg) => write!(f, "I/O error: {msg}"),
        }
    }
}

impl std::error::Error for SecretsError {}

fn io_err(e: std::io::Error) -> SecretsError {
    SecretsError::Io(e.to_string())
}

fn acl_err(path: &Path, message: impl Into<String>) -> SecretsError {
    SecretsError::Acl {
        path: path.to_path_buf(),
        message: message.into(),
    }
}

// ----------------------------------------------------------- ACL backend

/// How pre-existing conditional and object-specific ACEs are handled when
/// an existing object's DACL is replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConditionalAcePolicy {
    /// Fail loudly with [`SecretsError::ConditionalOrObjectAce`] before
    /// modifying the object (default: never silently drop, never widen).
    #[default]
    Reject,
    /// Carry each conditional/object-specific ACE forward verbatim into
    /// the new protected DACL alongside current user and SYSTEM.
    Preserve,
}

/// The native ACL boundary. Production on Windows is [`Win32AclBackend`];
/// tests and non-Windows hosts use [`SimulatedAclBackend`].
pub trait AclBackend: Send + Sync {
    /// False when the native ACL binding is unavailable.
    fn native_binding_available(&self) -> bool;

    /// `(filesystem_name, supports_persistent_acls)` for the volume
    /// holding `path` (e.g. `("NTFS", true)` vs `("exFAT", false)`).
    fn volume_filesystem(&self, path: &Path) -> (String, bool);

    /// Current user SID — half of the minimal grant list.
    fn current_user_sid(&self) -> Result<String, SecretsError>;

    /// `SYSTEM` SID — the other half of the minimal grant list.
    fn system_sid(&self) -> String {
        SYSTEM_SID.to_string()
    }

    /// Owner + DACL without following reparse points; `None` if absent.
    fn read_security(&self, path: &Path) -> Result<Option<ObjectSecurity>, SecretsError>;

    /// Set the object's owner (and nothing else — DACL left intact).
    fn take_ownership(&self, path: &Path, new_owner: &str) -> Result<(), SecretsError>;

    /// Replace the DACL and disable inheritance (`SE_DACL_PROTECTED`).
    fn set_dacl(
        &self,
        path: &Path,
        aces: &[Ace],
        inheritance_disabled: bool,
    ) -> Result<(), SecretsError>;

    /// Create (or overwrite) a file with an explicit DACL applied before
    /// secret bytes are written — never relying on inheritance.
    fn create_file_with_dacl(
        &self,
        path: &Path,
        contents: &[u8],
        aces: &[Ace],
    ) -> Result<(), SecretsError>;

    /// Hook invoked after a directory is created on disk so the backend
    /// can model default ACL inheritance from its parent.
    fn directory_created(&self, _path: &Path) -> Result<(), SecretsError> {
        Ok(())
    }

    /// Whether `principal_sid` can read `path` according to its DACL.
    fn can_read(&self, path: &Path, principal_sid: &str) -> Result<bool, SecretsError> {
        Ok(match self.read_security(path)? {
            Some(sec) if !sec.is_reparse_point => dacl_allows(&sec.aces, principal_sid),
            _ => false,
        })
    }

    /// Read a file only if `principal_sid` passes the DACL check.
    fn read_for(&self, path: &Path, principal_sid: &str) -> Result<Vec<u8>, SecretsError> {
        if !self.can_read(path, principal_sid)? {
            return Err(SecretsError::AccessDenied(path.to_path_buf()));
        }
        fs::read(path).map_err(io_err)
    }
}

/// Default ACL backend for this host.
pub fn default_backend() -> Arc<dyn AclBackend> {
    #[cfg(windows)]
    {
        Arc::new(Win32AclBackend)
    }
    #[cfg(not(windows))]
    {
        Arc::new(SimulatedAclBackend::new())
    }
}

// ------------------------------------------------ SimulatedAclBackend

/// Ordered record of security operations performed by
/// [`SimulatedAclBackend`], so tests can assert ordering (ownership taken
/// before DACL replacement) and creation-time DACLs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimEvent {
    TakeOwnership {
        path: PathBuf,
        previous_owner: String,
        new_owner: String,
    },
    SetDacl {
        path: PathBuf,
        inheritance_disabled: bool,
        aces: Vec<Ace>,
    },
    CreateFileWithDacl {
        path: PathBuf,
        aces: Vec<Ace>,
    },
}

struct SimInner {
    binding_available: bool,
    fs_name: String,
    supports_acl: bool,
    current_user: String,
    sandbox_sid: String,
    parent_aces: Vec<Ace>,
    securities: HashMap<PathBuf, ObjectSecurity>,
    events: Vec<SimEvent>,
}

/// DACL model over real files on disk, used on non-Windows hosts and for
/// deterministic simulation of Windows edge cases in tests.
#[derive(Clone)]
pub struct SimulatedAclBackend {
    inner: Arc<Mutex<SimInner>>,
}

impl Default for SimulatedAclBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl SimulatedAclBackend {
    pub fn new() -> Self {
        Self::with_current_user("S-1-5-21-1000-2000-3000-1001")
    }

    pub fn with_current_user(user_sid: &str) -> Self {
        let sandbox = "S-1-5-21-1000-2000-3000-9999".to_string();
        // The default parent directory ACL is the insecure Windows default:
        // inherited grants for local Users AND the factory's sandbox account.
        // Hardening must strip both from the secrets directory and files.
        let parent_aces = vec![
            Ace::allow(user_sid),
            Ace {
                kind: AceKind::Allow,
                sid: SYSTEM_SID.to_string(),
                mask: "FA".to_string(),
                flags: String::new(),
                condition: None,
                raw: format!("(A;;FA;;;{SYSTEM_SID})"),
            },
            Ace {
                kind: AceKind::Allow,
                sid: "S-1-5-32-545".to_string(),
                mask: "RX".to_string(),
                flags: String::new(),
                condition: None,
                raw: "(A;;RX;;;S-1-5-32-545)".to_string(),
            },
            Ace {
                kind: AceKind::Allow,
                sid: sandbox.clone(),
                mask: "RX".to_string(),
                flags: String::new(),
                condition: None,
                raw: format!("(A;;RX;;;{sandbox})"),
            },
        ];
        Self {
            inner: Arc::new(Mutex::new(SimInner {
                binding_available: true,
                fs_name: "NTFS".to_string(),
                supports_acl: true,
                current_user: user_sid.to_string(),
                sandbox_sid: sandbox,
                parent_aces,
                securities: HashMap::new(),
                events: Vec::new(),
            })),
        }
    }

    pub fn set_binding_available(&self, available: bool) {
        lock(&self.inner).binding_available = available;
    }

    pub fn set_volume_filesystem(&self, name: &str, supports_acl: bool) {
        let mut g = lock(&self.inner);
        g.fs_name = name.to_string();
        g.supports_acl = supports_acl;
    }

    pub fn set_parent_aces(&self, aces: Vec<Ace>) {
        lock(&self.inner).parent_aces = aces;
    }

    pub fn current_user(&self) -> String {
        lock(&self.inner).current_user.clone()
    }

    pub fn system_sid_str(&self) -> String {
        SYSTEM_SID.to_string()
    }

    pub fn sandbox_sid(&self) -> String {
        lock(&self.inner).sandbox_sid.clone()
    }

    pub fn events(&self) -> Vec<SimEvent> {
        lock(&self.inner).events.clone()
    }

    pub fn clear_events(&self) {
        lock(&self.inner).events.clear();
    }

    pub fn security(&self, path: &Path) -> Option<ObjectSecurity> {
        lock(&self.inner).securities.get(path).cloned()
    }

    /// Seed an object's security descriptor directly (foreign owner,
    /// conditional/object ACEs, reparse-point flag, inherited grants).
    pub fn seed_security(&self, path: &Path, security: ObjectSecurity) {
        lock(&self.inner)
            .securities
            .insert(path.to_path_buf(), security);
    }

    fn inherited_security(&self, inner: &SimInner) -> ObjectSecurity {
        let aces = inner
            .parent_aces
            .iter()
            .map(|a| {
                let mut flags = a.flags.clone();
                if !flags.contains('I') {
                    flags.push('I');
                }
                let kind_code = match a.kind {
                    AceKind::Allow => "A",
                    AceKind::Deny => "D",
                    AceKind::ObjectAllow => "OA",
                    AceKind::ObjectDeny => "OD",
                    AceKind::CallbackAllow => "XA",
                    AceKind::CallbackDeny => "XD",
                    AceKind::Other => "A",
                };
                let raw = format!("({kind_code};{flags};{};;;{})", a.mask, a.sid);
                Ace {
                    kind: a.kind,
                    sid: a.sid.clone(),
                    mask: a.mask.clone(),
                    flags,
                    condition: a.condition.clone(),
                    raw,
                }
            })
            .collect();
        ObjectSecurity {
            owner: inner.current_user.clone(),
            inheritance_disabled: false,
            aces,
            is_reparse_point: false,
        }
    }
}

impl AclBackend for SimulatedAclBackend {
    fn native_binding_available(&self) -> bool {
        lock(&self.inner).binding_available
    }

    fn volume_filesystem(&self, _path: &Path) -> (String, bool) {
        let g = lock(&self.inner);
        (g.fs_name.clone(), g.supports_acl)
    }

    fn current_user_sid(&self) -> Result<String, SecretsError> {
        Ok(lock(&self.inner).current_user.clone())
    }

    fn system_sid(&self) -> String {
        SYSTEM_SID.to_string()
    }

    fn read_security(&self, path: &Path) -> Result<Option<ObjectSecurity>, SecretsError> {
        if is_reparse_path(path) {
            return Ok(Some(ObjectSecurity {
                owner: lock(&self.inner).current_user.clone(),
                inheritance_disabled: false,
                aces: Vec::new(),
                is_reparse_point: true,
            }));
        }
        if !path.exists() {
            return Ok(None);
        }
        let mut g = lock(&self.inner);
        if let Some(sec) = g.securities.get(path) {
            return Ok(Some(sec.clone()));
        }
        // Pre-existing object on disk that we have not tracked yet: inherits
        // from the parent ACL (Windows default), owner = current user unless
        // seeded otherwise.
        let sec = self.inherited_security(&g);
        g.securities.insert(path.to_path_buf(), sec.clone());
        Ok(Some(sec))
    }

    fn take_ownership(&self, path: &Path, new_owner: &str) -> Result<(), SecretsError> {
        let mut g = lock(&self.inner);
        let mut sec = match g.securities.get(path).cloned() {
            Some(s) => s,
            None => {
                if !path.exists() {
                    return Err(acl_err(path, "cannot take ownership of a missing object"));
                }
                self.inherited_security(&g)
            }
        };
        let previous_owner = sec.owner.clone();
        sec.owner = new_owner.to_string();
        g.securities.insert(path.to_path_buf(), sec);
        g.events.push(SimEvent::TakeOwnership {
            path: path.to_path_buf(),
            previous_owner,
            new_owner: new_owner.to_string(),
        });
        Ok(())
    }

    fn set_dacl(
        &self,
        path: &Path,
        aces: &[Ace],
        inheritance_disabled: bool,
    ) -> Result<(), SecretsError> {
        if is_reparse_path(path) {
            return Err(acl_err(
                path,
                "refusing to set DACL through a reparse point",
            ));
        }
        let mut g = lock(&self.inner);
        if !path.exists() {
            return Err(acl_err(path, "cannot set DACL on a missing object"));
        }
        let mut sec = match g.securities.get(path).cloned() {
            Some(s) => s,
            None => self.inherited_security(&g),
        };
        // Replace the DACL with EXACTLY the supplied ACEs — never add or
        // merge parent/inherited ACEs.
        sec.aces = aces.to_vec();
        sec.inheritance_disabled = inheritance_disabled;
        g.securities.insert(path.to_path_buf(), sec);
        g.events.push(SimEvent::SetDacl {
            path: path.to_path_buf(),
            inheritance_disabled,
            aces: aces.to_vec(),
        });
        Ok(())
    }

    fn create_file_with_dacl(
        &self,
        path: &Path,
        contents: &[u8],
        aces: &[Ace],
    ) -> Result<(), SecretsError> {
        if is_reparse_path(path) {
            return Err(acl_err(
                path,
                "refusing to create secret file through a reparse point",
            ));
        }
        let user = self.current_user_sid()?;
        // Apply the protected DACL BEFORE any secret byte lands on disk.
        {
            let mut g = lock(&self.inner);
            g.securities.insert(
                path.to_path_buf(),
                ObjectSecurity {
                    owner: user,
                    inheritance_disabled: true,
                    aces: aces.to_vec(),
                    is_reparse_point: false,
                },
            );
            g.events.push(SimEvent::CreateFileWithDacl {
                path: path.to_path_buf(),
                aces: aces.to_vec(),
            });
        }
        fs::write(path, contents).map_err(io_err)?;
        unix_hygiene(path, false);
        Ok(())
    }

    fn directory_created(&self, path: &Path) -> Result<(), SecretsError> {
        let mut g = lock(&self.inner);
        if !g.securities.contains_key(path) {
            // NTFS default: a newly created directory inherits parent ACEs
            // until explicitly hardened with a protected DACL.
            let sec = self.inherited_security(&g);
            g.securities.insert(path.to_path_buf(), sec);
        }
        Ok(())
    }
}

// ---------------------------------------------------- Win32AclBackend

#[cfg(windows)]
mod win32 {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    type Handle = *mut c_void;
    const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;

    const SE_FILE_OBJECT: u32 = 1;
    const OWNER_SECURITY_INFORMATION: u32 = 0x0000_0001;
    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
    const UNPROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x2000_0000;
    const PROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x8000_0000;
    const SDDL_REVISION_1: u32 = 1;

    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_ADJUST_PRIVILEGES: u32 = 0x0020;
    const TOKEN_USER_CLASS: u32 = 1;
    const SE_PRIVILEGE_ENABLED: u32 = 0x0000_0002;

    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const CREATE_ALWAYS: u32 = 2;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    const FILE_PERSISTENT_ACLS: u32 = 0x0000_0008;
    const ERROR_SUCCESS: u32 = 0;

    #[repr(C)]
    struct SecurityAttributes {
        n_length: u32,
        lp_security_descriptor: *mut c_void,
        b_inherit_handle: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Luid {
        low_part: u32,
        high_part: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct LuidAndAttributes {
        luid: Luid,
        attributes: u32,
    }

    #[repr(C)]
    struct TokenPrivileges {
        privilege_count: u32,
        privileges: [LuidAndAttributes; 1],
    }

    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut c_void,
        attributes: u32,
    }

    #[repr(C)]
    struct TokenUser {
        user: SidAndAttributes,
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
        fn GetTokenInformation(
            token: Handle,
            class: u32,
            info: *mut c_void,
            len: u32,
            ret_len: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *mut c_void, out: *mut *mut u16) -> i32;
        fn ConvertStringSidToSidW(text: *const u16, out: *mut *mut c_void) -> i32;
        fn GetNamedSecurityInfoW(
            name: *const u16,
            object_type: u32,
            mask: u32,
            owner: *mut *mut c_void,
            group: *mut *mut c_void,
            dacl: *mut *mut c_void,
            sacl: *mut *mut c_void,
            sd: *mut *mut c_void,
        ) -> u32;
        fn SetNamedSecurityInfoW(
            name: *const u16,
            object_type: u32,
            mask: u32,
            owner: *mut c_void,
            group: *mut c_void,
            dacl: *mut c_void,
            sacl: *mut c_void,
        ) -> u32;
        fn SetSecurityInfo(
            handle: Handle,
            object_type: u32,
            mask: u32,
            owner: *mut c_void,
            group: *mut c_void,
            dacl: *mut c_void,
            sacl: *mut c_void,
        ) -> u32;
        fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd: *mut c_void,
            revision: u32,
            mask: u32,
            out: *mut *mut u16,
            out_len: *mut u32,
        ) -> i32;
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl: *const u16,
            revision: u32,
            out: *mut *mut c_void,
            out_len: *mut u32,
        ) -> i32;
        fn GetSecurityDescriptorDacl(
            sd: *mut c_void,
            present: *mut i32,
            dacl: *mut *mut c_void,
            defaulted: *mut i32,
        ) -> i32;
        fn LookupPrivilegeValueW(system: *const u16, name: *const u16, luid: *mut Luid) -> i32;
        fn AdjustTokenPrivileges(
            token: Handle,
            disable_all: i32,
            new_state: *mut TokenPrivileges,
            buffer_len: u32,
            previous: *mut c_void,
            return_len: *mut u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> Handle;
        fn LocalFree(ptr: *mut c_void) -> *mut c_void;
        fn CloseHandle(handle: Handle) -> i32;
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            sa: *mut SecurityAttributes,
            disposition: u32,
            flags: u32,
            template: Handle,
        ) -> Handle;
        fn WriteFile(
            handle: Handle,
            buffer: *const u8,
            length: u32,
            written: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
        fn GetVolumePathNameW(file_name: *const u16, buffer: *mut u16, length: u32) -> i32;
        fn GetVolumeInformationW(
            root: *const u16,
            volume_name: *mut u16,
            volume_len: u32,
            serial: *mut u32,
            max_component_len: *mut u32,
            fs_flags: *mut u32,
            fs_name: *mut u16,
            fs_len: u32,
        ) -> i32;
    }

    fn wide(text: &str) -> Vec<u16> {
        std::ffi::OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn wide_path(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn last_error() -> String {
        format!("Win32 error {}", std::io::Error::last_os_error())
    }

    /// Production Windows ACL backend — Win32 security APIs, never chmod.
    pub struct Win32AclBackend;

    impl AclBackend for Win32AclBackend {
        fn native_binding_available(&self) -> bool {
            true
        }

        fn volume_filesystem(&self, path: &Path) -> (String, bool) {
            // SAFETY: wide buffers outlive the calls below; GetVolumePathNameW
            // and GetVolumeInformationW write into fixed-size stack arrays
            // sized by the lengths passed in.
            unsafe {
                let w = wide_path(path);
                let mut root = [0u16; 260];
                if GetVolumePathNameW(w.as_ptr(), root.as_mut_ptr(), root.len() as u32) == 0 {
                    return ("unknown".to_string(), false);
                }
                let mut fs_name = [0u16; 64];
                let mut flags = 0u32;
                if GetVolumeInformationW(
                    root.as_ptr(),
                    ptr::null_mut(),
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut flags,
                    fs_name.as_mut_ptr(),
                    fs_name.len() as u32,
                ) == 0
                {
                    return ("unknown".to_string(), false);
                }
                let mut len = 0;
                while len < fs_name.len() && fs_name[len] != 0 {
                    len += 1;
                }
                (
                    String::from_utf16_lossy(&fs_name[..len]),
                    flags & FILE_PERSISTENT_ACLS != 0,
                )
            }
        }

        fn current_user_sid(&self) -> Result<String, SecretsError> {
            // SAFETY: token handle is closed on every path after OpenProcessToken
            // succeeds; TokenUser buffer size comes from GetTokenInformation's
            // required size; ConvertSidToStringSidW output is LocalFree'd right
            // after being copied into an owned Rust String.
            unsafe {
                let to_str = |p: *const u16| -> String {
                    if p.is_null() {
                        return String::new();
                    }
                    let mut len = 0;
                    while *p.add(len) != 0 {
                        len += 1;
                    }
                    String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
                };
                let mut token: Handle = ptr::null_mut();
                if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                    return Err(SecretsError::NativeBindingUnavailable);
                }
                let res: Result<String, SecretsError> = (|| -> Result<String, SecretsError> {
                    let mut needed = 0u32;
                    GetTokenInformation(token, TOKEN_USER_CLASS, ptr::null_mut(), 0, &mut needed);
                    if needed == 0 {
                        return Err(SecretsError::NativeBindingUnavailable);
                    }
                    let mut buf = vec![0u8; needed as usize];
                    if GetTokenInformation(
                        token,
                        TOKEN_USER_CLASS,
                        buf.as_mut_ptr().cast(),
                        needed,
                        &mut needed,
                    ) == 0
                    {
                        return Err(SecretsError::NativeBindingUnavailable);
                    }
                    let psid = (*(buf.as_ptr() as *const TokenUser)).user.sid;
                    let mut out: *mut u16 = ptr::null_mut();
                    if ConvertSidToStringSidW(psid, &mut out) == 0 || out.is_null() {
                        return Err(SecretsError::Io(format!(
                            "ConvertSidToStringSidW failed: {}",
                            last_error()
                        )));
                    }
                    let text = to_str(out);
                    LocalFree(out.cast());
                    Ok(text)
                })();
                CloseHandle(token);
                res
            }
        }

        fn read_security(&self, path: &Path) -> Result<Option<ObjectSecurity>, SecretsError> {
            if is_reparse_path(path) {
                return Ok(Some(ObjectSecurity {
                    owner: self.current_user_sid().unwrap_or_default(),
                    inheritance_disabled: false,
                    aces: Vec::new(),
                    is_reparse_point: true,
                }));
            }
            if fs::symlink_metadata(path).is_err() {
                return Ok(None);
            }
            // SAFETY: GetNamedSecurityInfoW returns a LocalFree-allocated
            // security descriptor; SDDL and owner SID strings returned by the
            // conversion APIs are copied into Rust strings and LocalFree'd
            // before returning (both on success and failure paths).
            unsafe {
                let to_str = |p: *const u16| -> String {
                    if p.is_null() {
                        return String::new();
                    }
                    let mut len = 0;
                    while *p.add(len) != 0 {
                        len += 1;
                    }
                    String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
                };
                let w = wide_path(path);
                let mut psid_owner: *mut c_void = ptr::null_mut();
                let mut sd: *mut c_void = ptr::null_mut();
                let rc = GetNamedSecurityInfoW(
                    w.as_ptr(),
                    SE_FILE_OBJECT,
                    OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                    &mut psid_owner,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut sd,
                );
                if rc != ERROR_SUCCESS || sd.is_null() {
                    if !sd.is_null() {
                        LocalFree(sd);
                    }
                    return Err(acl_err(
                        path,
                        format!("GetNamedSecurityInfoW failed (code {rc})"),
                    ));
                }
                let mut str_ptr: *mut u16 = ptr::null_mut();
                if ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    sd,
                    SDDL_REVISION_1,
                    OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                    &mut str_ptr,
                    ptr::null_mut(),
                ) == 0
                    || str_ptr.is_null()
                {
                    LocalFree(sd);
                    return Err(acl_err(
                        path,
                        format!(
                            "ConvertSecurityDescriptorToStringSecurityDescriptorW failed: {}",
                            last_error()
                        ),
                    ));
                }
                let sddl = to_str(str_ptr);
                LocalFree(str_ptr.cast());
                let mut owner_sid: Option<String> = None;
                if !psid_owner.is_null() {
                    let mut owner_ptr: *mut u16 = ptr::null_mut();
                    if ConvertSidToStringSidW(psid_owner, &mut owner_ptr) != 0
                        && !owner_ptr.is_null()
                    {
                        owner_sid = Some(to_str(owner_ptr));
                        LocalFree(owner_ptr.cast());
                    }
                }
                LocalFree(sd);
                let (owner_from_sd, inheritance_disabled, aces) =
                    parse_security_descriptor_sddl(&sddl);
                Ok(Some(ObjectSecurity {
                    owner: owner_sid.unwrap_or(owner_from_sd),
                    inheritance_disabled,
                    aces,
                    is_reparse_point: false,
                }))
            }
        }

        fn take_ownership(&self, path: &Path, new_owner: &str) -> Result<(), SecretsError> {
            // SAFETY: SeTakeOwnershipPrivilege is enabled best-effort on a
            // short-lived token handle closed in this block; the SID pointer
            // from ConvertStringSidToSidW is LocalFree'd on every path after
            // allocation and only passed while valid to SetNamedSecurityInfoW.
            unsafe {
                let mut token: Handle = ptr::null_mut();
                if OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_QUERY | TOKEN_ADJUST_PRIVILEGES,
                    &mut token,
                ) != 0
                    && !token.is_null()
                {
                    let mut luid = Luid::default();
                    let priv_name = wide("SeTakeOwnershipPrivilege");
                    if LookupPrivilegeValueW(ptr::null(), priv_name.as_ptr(), &mut luid) != 0 {
                        let mut tp = TokenPrivileges {
                            privilege_count: 1,
                            privileges: [LuidAndAttributes {
                                luid,
                                attributes: SE_PRIVILEGE_ENABLED,
                            }],
                        };
                        AdjustTokenPrivileges(
                            token,
                            0,
                            &mut tp,
                            0,
                            ptr::null_mut(),
                            ptr::null_mut(),
                        );
                    }
                    CloseHandle(token);
                }

                let mut psid: *mut c_void = ptr::null_mut();
                let owner_w = wide(new_owner);
                if ConvertStringSidToSidW(owner_w.as_ptr(), &mut psid) == 0 || psid.is_null() {
                    return Err(acl_err(
                        path,
                        format!(
                            "ConvertStringSidToSidW({new_owner}) failed: {}",
                            last_error()
                        ),
                    ));
                }
                let w = wide_path(path);
                let rc = SetNamedSecurityInfoW(
                    w.as_ptr(),
                    SE_FILE_OBJECT,
                    OWNER_SECURITY_INFORMATION,
                    psid,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                );
                LocalFree(psid);
                if rc != ERROR_SUCCESS {
                    return Err(acl_err(
                        path,
                        format!("SetNamedSecurityInfoW(owner) failed (code {rc})"),
                    ));
                }
                Ok(())
            }
        }

        fn set_dacl(
            &self,
            path: &Path,
            aces: &[Ace],
            inheritance_disabled: bool,
        ) -> Result<(), SecretsError> {
            let sddl = format_dacl_sddl(aces, inheritance_disabled);
            let sddl_w = wide(&sddl);
            // SAFETY: sd comes from ConvertStringSecurityDescriptorToSecurityDescriptorW
            // and stays alive until SetNamedSecurityInfoW finishes (then LocalFree'd
            // on every path). pDacl points inside sd and is never freed directly.
            unsafe {
                let mut sd: *mut c_void = ptr::null_mut();
                if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl_w.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    ptr::null_mut(),
                ) == 0
                    || sd.is_null()
                {
                    return Err(acl_err(
                        path,
                        format!("invalid SDDL security descriptor: {}", last_error()),
                    ));
                }
                let res: Result<(), SecretsError> = (|| -> Result<(), SecretsError> {
                    let mut present = 0i32;
                    let mut dacl: *mut c_void = ptr::null_mut();
                    let mut defaulted = 0i32;
                    if GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) == 0 {
                        return Err(acl_err(path, "GetSecurityDescriptorDacl failed"));
                    }
                    let mask = DACL_SECURITY_INFORMATION
                        | if inheritance_disabled {
                            PROTECTED_DACL_SECURITY_INFORMATION
                        } else {
                            UNPROTECTED_DACL_SECURITY_INFORMATION
                        };
                    let w = wide_path(path);
                    let rc = SetNamedSecurityInfoW(
                        w.as_ptr(),
                        SE_FILE_OBJECT,
                        mask,
                        ptr::null_mut(),
                        ptr::null_mut(),
                        dacl,
                        ptr::null_mut(),
                    );
                    if rc != ERROR_SUCCESS {
                        return Err(acl_err(
                            path,
                            format!("SetNamedSecurityInfoW(dacl) failed (code {rc})"),
                        ));
                    }
                    Ok(())
                })();
                LocalFree(sd);
                res
            }
        }

        fn create_file_with_dacl(
            &self,
            path: &Path,
            contents: &[u8],
            aces: &[Ace],
        ) -> Result<(), SecretsError> {
            // SECURITY_ATTRIBUTES carries the protected DACL at creation time
            // for a NEW file. SetSecurityInfo on the open handle guarantees the
            // protected DACL before WriteFile writes a single secret byte on
            // overwrite too — never via inheritance, never via chmod.
            let sddl = format_dacl_sddl(aces, true);
            let sddl_w = wide(&sddl);
            // SAFETY: sd lives until after the WriteFile loop and SetSecurityInfo
            // complete; the file handle is closed and sd LocalFree'd once after
            // the inner result closure returns on every path.
            unsafe {
                let mut sd: *mut c_void = ptr::null_mut();
                if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl_w.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    ptr::null_mut(),
                ) == 0
                    || sd.is_null()
                {
                    return Err(acl_err(
                        path,
                        format!("invalid SDDL security descriptor: {}", last_error()),
                    ));
                }
                let mut handle: Handle = INVALID_HANDLE_VALUE;
                let res: Result<(), SecretsError> = (|| -> Result<(), SecretsError> {
                    let mut sa = SecurityAttributes {
                        n_length: std::mem::size_of::<SecurityAttributes>() as u32,
                        lp_security_descriptor: sd,
                        b_inherit_handle: 0,
                    };
                    let w = wide_path(path);
                    handle = CreateFileW(
                        w.as_ptr(),
                        GENERIC_READ | GENERIC_WRITE,
                        FILE_SHARE_READ,
                        &mut sa,
                        CREATE_ALWAYS,
                        FILE_ATTRIBUTE_NORMAL,
                        ptr::null_mut(),
                    );
                    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                        handle = INVALID_HANDLE_VALUE;
                        return Err(acl_err(
                            path,
                            format!("CreateFileW failed: {}", last_error()),
                        ));
                    }
                    let mut present = 0i32;
                    let mut dacl: *mut c_void = ptr::null_mut();
                    let mut defaulted = 0i32;
                    if GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) == 0 {
                        return Err(acl_err(path, "GetSecurityDescriptorDacl failed"));
                    }
                    let rc = SetSecurityInfo(
                        handle,
                        SE_FILE_OBJECT,
                        DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                        ptr::null_mut(),
                        ptr::null_mut(),
                        dacl,
                        ptr::null_mut(),
                    );
                    if rc != ERROR_SUCCESS {
                        return Err(acl_err(
                            path,
                            format!("SetSecurityInfo(dacl) failed (code {rc})"),
                        ));
                    }
                    let mut written = 0u32;
                    let mut offset = 0usize;
                    while offset < contents.len() {
                        let chunk = &contents[offset..];
                        let len = chunk.len().min(u32::MAX as usize) as u32;
                        if WriteFile(handle, chunk.as_ptr(), len, &mut written, ptr::null_mut())
                            == 0
                        {
                            return Err(acl_err(
                                path,
                                format!("WriteFile failed: {}", last_error()),
                            ));
                        }
                        offset += written as usize;
                    }
                    Ok(())
                })();
                if handle != INVALID_HANDLE_VALUE && !handle.is_null() {
                    CloseHandle(handle);
                }
                LocalFree(sd);
                res
            }
        }
    }
}

#[cfg(windows)]
pub use win32::Win32AclBackend;

// -------------------------------------------------------------- SecretsDir

/// Validate a per-run secret file name: a single plain file name, never a
/// path or traversal segment.
pub fn validate_secret_name(name: &str) -> Result<(), SecretsError> {
    let mut comps = Path::new(name).components();
    let only = comps.next();
    let single_normal = matches!(only, Some(Component::Normal(_))) && comps.next().is_none();
    if name.is_empty()
        || name.len() > 255
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name == "."
        || name == ".."
        || !single_normal
    {
        return Err(SecretsError::InvalidSecretName(name.to_string()));
    }
    Ok(())
}

/// List the secret identifiers stored under `<data_root>/secrets` without
/// opening or re-hardening the store (issue #470): a read-only directory
/// listing for validation, the dashboard API and the audit CLI. A missing
/// or unreadable directory yields an empty set; non-regular files,
/// symlinks and invalid file names are never listed.
pub fn list_secret_names(data_root: &Path) -> std::collections::BTreeSet<String> {
    list_names_in_dir(&data_root.join(SECRETS_DIR_NAME))
}

fn list_names_in_dir(dir: &Path) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::new();
    let Ok(rd) = fs::read_dir(dir) else {
        return names;
    };
    for entry in rd.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str() {
            if validate_secret_name(name).is_ok() {
                names.insert(name.to_string());
            }
        }
    }
    names
}

fn existing_ancestor(path: &Path) -> PathBuf {
    let mut cur = path;
    loop {
        if cur.exists() {
            return cur.to_path_buf();
        }
        match cur.parent() {
            Some(parent) if parent != cur => cur = parent,
            _ => return PathBuf::from("."),
        }
    }
}

/// The hardened secrets directory under `<data_root>/secrets`.
pub struct SecretsDir {
    dir: PathBuf,
    backend: Arc<dyn AclBackend>,
    policy: ConditionalAcePolicy,
    state: Mutex<SecretsHardening>,
}

impl std::fmt::Debug for SecretsDir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretsDir")
            .field("dir", &self.dir)
            .field("policy", &self.policy)
            .field("state", &self.state())
            .finish()
    }
}

impl SecretsDir {
    /// Open with the host default backend and [`ConditionalAcePolicy::Reject`].
    pub fn open(data_root: &Path) -> Result<Self, SecretsError> {
        Self::open_with(data_root, default_backend())
    }

    /// Open with a caller-supplied ACL backend (production `Win32AclBackend`,
    /// or `SimulatedAclBackend` in tests).
    pub fn open_with(data_root: &Path, backend: Arc<dyn AclBackend>) -> Result<Self, SecretsError> {
        Self::open_with_policy(data_root, backend, ConditionalAcePolicy::default())
    }

    pub fn open_with_policy(
        data_root: &Path,
        backend: Arc<dyn AclBackend>,
        policy: ConditionalAcePolicy,
    ) -> Result<Self, SecretsError> {
        // Pitfall (b): missing native binding blocks startup BEFORE any
        // directory or secret file is created. No fallback ever.
        if !backend.native_binding_available() {
            return Err(SecretsError::NativeBindingUnavailable);
        }

        let dir = data_root.join(SECRETS_DIR_NAME);

        // Pitfall (c): a volume without ACL support (FAT/exFAT) yields a
        // distinct warning state and refuses secret writes.
        let probe = existing_ancestor(data_root);
        let (fs_name, supports_acl) = backend.volume_filesystem(&probe);
        if !supports_acl {
            return Ok(Self {
                dir,
                backend,
                policy,
                state: Mutex::new(SecretsHardening::warning_no_acl(format!(
                    "filesystem '{fs_name}' does not support ACLs; secret writes refused"
                ))),
            });
        }

        if is_reparse_path(&dir) {
            return Err(acl_err(
                &dir,
                "secrets directory path is a reparse point; refusing to follow it",
            ));
        }

        let had_security = backend.read_security(&dir)?.is_some();
        fs::create_dir_all(&dir).map_err(io_err)?;
        if !had_security {
            backend.directory_created(&dir)?;
        }
        unix_hygiene(&dir, true);

        let s = Self {
            dir,
            backend,
            policy,
            state: Mutex::new(SecretsHardening {
                state: HardeningState::NotChecked,
                detail: None,
                inheritance_disabled: false,
                principals: Vec::new(),
            }),
        };
        // Startup re-hardening is in-place: pre-existing delivered files are
        // hardened, never deleted, so restarts and retries keep working.
        s.reharden()?;
        Ok(s)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn state(&self) -> SecretsHardening {
        lock(&self.state).clone()
    }

    fn set_state(&self, next: SecretsHardening) {
        *lock(&self.state) = next;
    }

    /// Re-harden the directory and every non-reparse object inside it in
    /// place. Never follows junctions/symlinks, never deletes files.
    pub fn reharden(&self) -> Result<SecretsHardening, SecretsError> {
        if !self.backend.native_binding_available() {
            let failed = SecretsHardening::failed("native ACL binding unavailable");
            self.set_state(failed.clone());
            return Err(SecretsError::NativeBindingUnavailable);
        }
        let (fs_name, supports_acl) = self.backend.volume_filesystem(&self.dir);
        if !supports_acl {
            let warning = SecretsHardening::warning_no_acl(format!(
                "filesystem '{fs_name}' does not support ACLs; secret writes refused"
            ));
            self.set_state(warning.clone());
            return Ok(warning);
        }
        if is_reparse_path(&self.dir) {
            return Err(acl_err(
                &self.dir,
                "refusing to re-harden through a reparse-point secrets directory",
            ));
        }
        self.harden_tree(&self.dir)?;
        let principals = vec![self.backend.current_user_sid()?, self.backend.system_sid()];
        let hardened = SecretsHardening::protected(principals);
        self.set_state(hardened.clone());
        Ok(hardened)
    }

    fn harden_tree(&self, path: &Path) -> Result<(), SecretsError> {
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io_err(e)),
        };
        // Pitfall (h) / work item 5: never follow junctions or symlinks.
        // Skip reparse points entirely — do not enumerate them, do not read
        // or write their target's DACL.
        if is_reparse_metadata(&meta) {
            return Ok(());
        }
        if self
            .backend
            .read_security(path)?
            .is_some_and(|sec| sec.is_reparse_point)
        {
            return Ok(());
        }
        self.harden_one(path)?;
        if meta.is_dir() {
            let rd = fs::read_dir(path).map_err(io_err)?;
            for entry in rd {
                let entry = entry.map_err(io_err)?;
                // Do not use entry.metadata() (which follows symlinks on
                // some platforms); recurse via harden_tree which starts
                // with symlink_metadata.
                self.harden_tree(&entry.path())?;
            }
        }
        Ok(())
    }

    fn harden_one(&self, path: &Path) -> Result<(), SecretsError> {
        let Some(before) = self.backend.read_security(path)? else {
            return Ok(());
        };
        if before.is_reparse_point || is_reparse_path(path) {
            return Ok(());
        }

        // Pitfall (f) / item 4: conditional and object-specific ACEs are
        // never silently dropped — either explicitly rejected before any
        // mutation, or preserved verbatim below.
        if self.policy == ConditionalAcePolicy::Reject {
            if let Some(offender) = before.aces.iter().find(|a| a.is_conditional_or_object()) {
                return Err(SecretsError::ConditionalOrObjectAce {
                    path: path.to_path_buf(),
                    ace: offender.raw.clone(),
                });
            }
        }

        let user = self.backend.current_user_sid()?;
        // Pitfall (d) / item 3: take ownership BEFORE replacing the DACL
        // on objects owned by another account.
        if before.owner != user {
            self.backend.take_ownership(path, &user)?;
        }

        // Re-read post-ownership security so any ownership-time changes are
        // respected; the DACL/ACEs themselves are carried per policy.
        let current = self
            .backend
            .read_security(path)?
            .unwrap_or_else(|| before.clone());
        if self.policy == ConditionalAcePolicy::Reject {
            if let Some(offender) = current.aces.iter().find(|a| a.is_conditional_or_object()) {
                return Err(SecretsError::ConditionalOrObjectAce {
                    path: path.to_path_buf(),
                    ace: offender.raw.clone(),
                });
            }
        }

        // Pitfall (e): grant list comes ONLY from current user + SYSTEM,
        // NEVER from parent ACLs. Inherited ACEs are dropped, and
        // inheritance is disabled so parent grants cannot flow back in.
        let mut aces = vec![Ace::allow(&user), Ace::allow(self.backend.system_sid())];
        if self.policy == ConditionalAcePolicy::Preserve {
            for ace in &current.aces {
                if ace.is_conditional_or_object() {
                    aces.push(ace.clone());
                }
            }
        }
        self.backend.set_dacl(path, &aces, true)?;

        let after = self
            .backend
            .read_security(path)?
            .ok_or_else(|| acl_err(path, "security descriptor missing after DACL write"))?;
        if !after.inheritance_disabled
            || !after
                .aces
                .iter()
                .any(|a| a.sid == user && a.kind.is_allow())
        {
            return Err(acl_err(
                path,
                "DACL verification failed: inheritance not disabled or owner grant missing",
            ));
        }
        Ok(())
    }

    /// Store or replace one named secret file with an explicit DACL at
    /// creation time. Refuses writes unless state is `Protected` on an
    /// ACL-capable volume with a working native binding.
    pub fn write_secret(&self, name: &str, contents: &[u8]) -> Result<PathBuf, SecretsError> {
        validate_secret_name(name)?;

        if !self.backend.native_binding_available() {
            self.set_state(SecretsHardening::failed("native ACL binding unavailable"));
            return Err(SecretsError::NativeBindingUnavailable);
        }
        let (fs_name, supports_acl) = self.backend.volume_filesystem(&self.dir);
        if !supports_acl {
            let warning = SecretsHardening::warning_no_acl(format!(
                "filesystem '{fs_name}' does not support ACLs; secret writes refused"
            ));
            self.set_state(warning);
            return Err(SecretsError::WritesRefused(HardeningState::WarningNoAcl));
        }
        if self.state().state != HardeningState::Protected {
            return Err(SecretsError::WritesRefused(self.state().state));
        }
        if !self.dir.is_dir() {
            return Err(SecretsError::WritesRefused(self.state().state));
        }

        let target = self.dir.join(name);
        if is_reparse_path(&target) {
            return Err(acl_err(
                &target,
                "refusing to write a secret through a junction or symbolic link",
            ));
        }

        let user = self.backend.current_user_sid()?;
        let mut aces = vec![Ace::allow(&user), Ace::allow(self.backend.system_sid())];

        if fs::symlink_metadata(&target).is_ok() {
            if let Some(existing) = self.backend.read_security(&target)? {
                if existing.is_reparse_point {
                    return Err(acl_err(
                        &target,
                        "refusing to overwrite a reparse-point secret file",
                    ));
                }
                if self.policy == ConditionalAcePolicy::Reject {
                    if let Some(offender) =
                        existing.aces.iter().find(|a| a.is_conditional_or_object())
                    {
                        return Err(SecretsError::ConditionalOrObjectAce {
                            path: target.clone(),
                            ace: offender.raw.clone(),
                        });
                    }
                }
                // Ownership before any DACL change on foreign-owned files.
                if existing.owner != user {
                    self.backend.take_ownership(&target, &user)?;
                }
                if self.policy == ConditionalAcePolicy::Preserve {
                    for ace in &existing.aces {
                        if ace.is_conditional_or_object() {
                            aces.push(ace.clone());
                        }
                    }
                }
            }
        }

        self.backend
            .create_file_with_dacl(&target, contents, &aces)?;
        unix_hygiene(&target, false);

        // Verify protection on disk before reporting success — a silent
        // fallback to unprotected storage is never allowed.
        let after = self
            .backend
            .read_security(&target)?
            .ok_or_else(|| acl_err(&target, "secret file security descriptor unreadable"))?;
        if !after.inheritance_disabled || !dacl_allows(&after.aces, &user) {
            return Err(acl_err(
                &target,
                "secret file was not written under a protected DACL",
            ));
        }
        Ok(target)
    }

    /// The identifiers of all regular secret files currently in the
    /// secret store (issue #470): names only, never contents.
    pub fn list_secrets(&self) -> std::collections::BTreeSet<String> {
        list_names_in_dir(&self.dir)
    }

    /// Read a stored secret back as the current (daemon) user through the
    /// backend's DACL check.
    pub fn read_secret(&self, name: &str) -> Result<Vec<u8>, SecretsError> {
        validate_secret_name(name)?;
        let user = self.backend.current_user_sid()?;
        self.backend.read_for(&self.dir.join(name), &user)
    }

    /// Deliver a secret file to a run (or re-deliver on retry). Re-hardens
    /// in place first — never deleting files a retry still needs — then
    /// writes with an explicit per-file DACL and re-hardens the file.
    pub fn deliver_for_run(
        &self,
        _run: u64,
        name: &str,
        contents: &[u8],
    ) -> Result<PathBuf, SecretsError> {
        self.reharden()?;
        let path = self.write_secret(name, contents)?;
        self.harden_one(&path)?;
        Ok(path)
    }
}
