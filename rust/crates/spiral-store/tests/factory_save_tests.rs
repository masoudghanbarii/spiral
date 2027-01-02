//! Guarded store writes (issue #5987): `save_factory_file` treats only a
//! genuinely absent file as fresh, returns the original `LoadError` for
//! unreadable / zero-byte / parse-failed files without writing a byte, and
//! allows replacement only after explicit timestamped recovery.
//!
//! Tests propagate results with `?` rather than panicking unwraps so the
//! committed `panicking_calls` quality budget is not raised.

use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use spiral_store::factory_files::{
    load_factory, recover_factory_file, replace_recovered_factory_file, save_factory_file,
    FactoryStoreFile, LoadError, LoadErrorKind, SaveError,
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

static N: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> io::Result<Self> {
        let id = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "spiral-factory-save-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn committed_factory_toml() -> io::Result<String> {
    fs::read_to_string(repo_root().join("factory/factory.toml"))
}

fn committed_invariants_toml() -> io::Result<String> {
    fs::read_to_string(repo_root().join("factory/invariants.toml"))
}

/// A valid edit of `factory.toml`: trailing comment keeps every parsed
/// field identical while changing the factory version hash.
fn updated_factory_toml() -> io::Result<String> {
    Ok(format!(
        "{}\n# updated by guarded save test\n",
        committed_factory_toml()?
    ))
}

fn write_pair(root: &Path) -> TestResult {
    let factory_dir = root.join("factory");
    fs::create_dir_all(&factory_dir)?;
    fs::write(factory_dir.join("factory.toml"), committed_factory_toml()?)?;
    fs::write(
        factory_dir.join("invariants.toml"),
        committed_invariants_toml()?,
    )?;
    Ok(())
}

fn active(root: &Path, file: FactoryStoreFile) -> PathBuf {
    root.join(file.relative_path())
}

fn original_load_error(root: &Path) -> LoadError {
    load_factory(root).expect_err("store does not load")
}

fn expect_load_error<T: std::fmt::Debug>(res: Result<T, SaveError>) -> TestResult<LoadError> {
    match res {
        Ok(value) => panic!("expected Load refusal, got Ok({value:?})"),
        Err(err) => err
            .load_error()
            .cloned()
            .ok_or_else(|| format!("expected Load refusal, got {err}").into()),
    }
}

#[test]
fn save_against_missing_files_creates_them_and_succeeds() -> TestResult {
    // Whole factory/ directory absent.
    let tmp = TempRoot::new("missing-all")?;
    let root = tmp.path();
    let load_err = original_load_error(root);
    assert_eq!(load_err.kind, LoadErrorKind::Missing);

    save_factory_file(
        root,
        FactoryStoreFile::FactoryToml,
        &committed_factory_toml()?,
    )?;
    assert_eq!(
        fs::read_to_string(root.join("factory/factory.toml"))?,
        committed_factory_toml()?
    );

    save_factory_file(
        root,
        FactoryStoreFile::InvariantsToml,
        &committed_invariants_toml()?,
    )?;
    let (_, _, version) = load_factory(root).map_err(|e| e.to_string())?;

    // Updating an existing, cleanly loading store also succeeds via the same entry point.
    let updated = updated_factory_toml()?;
    save_factory_file(root, FactoryStoreFile::FactoryToml, &updated)?;
    let (_, _, new_version) = load_factory(root).map_err(|e| e.to_string())?;
    assert_ne!(version, new_version, "version tracks the saved bytes");

    // One missing file while the other exists: missing target is created.
    let tmp2 = TempRoot::new("missing-one")?;
    fs::create_dir_all(tmp2.path().join("factory"))?;
    fs::write(
        tmp2.path().join("factory/invariants.toml"),
        committed_invariants_toml()?,
    )?;
    assert_eq!(
        original_load_error(tmp2.path()).kind,
        LoadErrorKind::Missing
    );
    save_factory_file(
        tmp2.path(),
        FactoryStoreFile::FactoryToml,
        &committed_factory_toml()?,
    )?;
    load_factory(tmp2.path()).map_err(|e| e.to_string())?;
    Ok(())
}

#[test]
fn save_against_zero_byte_file_is_not_fresh_and_stays_byte_identical() -> TestResult {
    for file in [
        FactoryStoreFile::FactoryToml,
        FactoryStoreFile::InvariantsToml,
    ] {
        for empty in [&b""[..], &b"   \n\t"[..]] {
            let tmp = TempRoot::new("zero-byte")?;
            let root = tmp.path();
            write_pair(root)?;
            fs::write(active(root, file), empty)?;

            let original = original_load_error(root);
            assert_ne!(
                original.kind,
                LoadErrorKind::Missing,
                "zero-byte store must not classify as missing"
            );
            assert_eq!(original.kind, LoadErrorKind::Unreadable);

            let returned =
                expect_load_error(save_factory_file(root, file, &updated_factory_toml()?))?;
            assert_eq!(returned, original, "returns the original LoadError");
            assert_eq!(
                fs::read(active(root, file))?,
                empty,
                "file stays byte-identical"
            );
        }
    }
    Ok(())
}

#[test]
fn save_against_unreadable_or_parse_failed_file_returns_original_error_untouched() -> TestResult {
    let cases: Vec<(&str, FactoryStoreFile, &[u8])> = vec![
        (
            "parse-failed factory.toml",
            FactoryStoreFile::FactoryToml,
            b"schema = \"nope\"\nthis is [not toml",
        ),
        (
            "parse-failed invariants.toml",
            FactoryStoreFile::InvariantsToml,
            b"[ceilings]\nrun_minutes = \"abc\"",
        ),
        (
            "non-UTF8 unreadable factory.toml",
            FactoryStoreFile::FactoryToml,
            b"\xff\xfe\x00\xfdnot utf8",
        ),
    ];
    for (label, file, bytes) in cases {
        let tmp = TempRoot::new("unreadable")?;
        let root = tmp.path();
        write_pair(root)?;
        fs::write(active(root, file), bytes)?;

        let original = original_load_error(root);
        assert_ne!(original.kind, LoadErrorKind::Missing, "{label}");

        let returned = expect_load_error(save_factory_file(root, file, &updated_factory_toml()?))?;
        assert_eq!(returned, original, "original LoadError for {label}");
        assert_eq!(fs::read(active(root, file))?, bytes, "{label} untouched");
    }

    // A directory occupying the active path is an existing, unreadable path,
    // even when the loader reports other TOMLs missing.
    let tmp = TempRoot::new("dir-at-path")?;
    let root = tmp.path();
    fs::create_dir_all(active(root, FactoryStoreFile::FactoryToml))?;
    let load = expect_load_error(save_factory_file(
        root,
        FactoryStoreFile::FactoryToml,
        &committed_factory_toml()?,
    ))?;
    assert_ne!(load.kind, LoadErrorKind::Missing);
    assert!(active(root, FactoryStoreFile::FactoryToml).is_dir());

    // Permission-denied bytes (when not running as root): also refused, unchanged.
    let tmp = TempRoot::new("chmod-000")?;
    let root = tmp.path();
    write_pair(root)?;
    let target = active(root, FactoryStoreFile::FactoryToml);
    let before = fs::read(&target)?;
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o000))?;
        if fs::read(&target).is_err() {
            let err = save_factory_file(
                root,
                FactoryStoreFile::FactoryToml,
                &updated_factory_toml()?,
            );
            assert!(matches!(err, Err(SaveError::Load(_))));
        }
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644))?;
    }
    assert_eq!(fs::read(&target)?, before);
    Ok(())
}

#[test]
fn missing_and_unreadable_files_take_different_save_branches() -> TestResult {
    let missing = TempRoot::new("branch-missing")?;
    let unreadable = TempRoot::new("branch-unreadable")?;
    write_pair(unreadable.path())?;
    let corrupt = b"not = [valid";
    fs::write(
        active(unreadable.path(), FactoryStoreFile::FactoryToml),
        corrupt,
    )?;

    let missing_kind = original_load_error(missing.path()).kind;
    let unreadable_kind = original_load_error(unreadable.path()).kind;
    assert_eq!(missing_kind, LoadErrorKind::Missing);
    assert_ne!(unreadable_kind, LoadErrorKind::Missing);

    save_factory_file(
        missing.path(),
        FactoryStoreFile::FactoryToml,
        &committed_factory_toml()?,
    )?;

    let returned = expect_load_error(save_factory_file(
        unreadable.path(),
        FactoryStoreFile::FactoryToml,
        &committed_factory_toml()?,
    ))?;
    assert_ne!(returned.kind, missing_kind);
    assert_eq!(
        fs::read(active(unreadable.path(), FactoryStoreFile::FactoryToml))?,
        corrupt
    );
    Ok(())
}

#[test]
fn recovery_archives_bytes_to_timestamped_path_without_changing_active_file() -> TestResult {
    let tmp = TempRoot::new("recover-only")?;
    let root = tmp.path();
    write_pair(root)?;
    let corrupt = b"\xff\xfe corrupt owner bytes\n";
    let active_path = active(root, FactoryStoreFile::FactoryToml);
    fs::write(&active_path, corrupt)?;
    let before_load_err = original_load_error(root);

    let handle = recover_factory_file(root, FactoryStoreFile::FactoryToml)?;

    // Archive and active paths are distinct; archive is outside `factory/`
    // so archives never enter the factory version or definition walk.
    assert_ne!(handle.archive_path(), handle.active_path());
    assert_eq!(handle.active_path(), active_path.as_path());
    assert!(handle
        .archive_path()
        .starts_with(root.join(".spiral/factory-recovery")));

    // Timestamped archive file name: `<millis>-<seq>-factory.toml`.
    let name = handle
        .archive_path()
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let parts: Vec<&str> = name.splitn(3, '-').collect();
    assert_eq!(parts.len(), 3, "archive name shape: {name}");
    assert_eq!(parts[0].len(), 13, "millisecond timestamp prefix: {name}");
    assert!(parts[0].bytes().all(|b| b.is_ascii_digit()));
    assert_eq!(parts[2], "factory.toml");

    // Archiving alone wrote NO replacement: active bytes are byte-identical
    // and the store still fails to load (never presents as a fresh install).
    assert_eq!(fs::read(&active_path)?, corrupt);
    assert_eq!(fs::read(handle.archive_path())?, corrupt);
    assert_eq!(original_load_error(root), before_load_err);

    // A second recovery gets a distinct archive path; a missing active file
    // cannot be archived and creates nothing.
    let handle2 = recover_factory_file(root, FactoryStoreFile::FactoryToml)?;
    assert_ne!(handle.archive_path(), handle2.archive_path());
    assert_eq!(fs::read(handle2.archive_path())?, corrupt);

    let tmp2 = TempRoot::new("recover-missing")?;
    let err = recover_factory_file(tmp2.path(), FactoryStoreFile::FactoryToml)
        .expect_err("missing active file cannot be archived");
    assert!(matches!(err, SaveError::Io { .. }));
    assert!(!active(tmp2.path(), FactoryStoreFile::FactoryToml).exists());
    Ok(())
}

#[test]
fn replacement_requires_recovery_and_refuses_still_unreadable_or_changed_active() -> TestResult {
    let tmp = TempRoot::new("replace-flow")?;
    let root = tmp.path();
    write_pair(root)?;
    let active_path = active(root, FactoryStoreFile::FactoryToml);
    let corrupt = b"corrupt [toml";
    fs::write(&active_path, corrupt)?;

    // Save before recovery fails; recovery returns the handle; replacement
    // is a separate call.
    assert!(save_factory_file(
        root,
        FactoryStoreFile::FactoryToml,
        &committed_factory_toml()?
    )
    .is_err());
    let handle = recover_factory_file(root, FactoryStoreFile::FactoryToml)?;
    assert_eq!(fs::read(&active_path)?, corrupt);

    // Active path became unreadable at the byte level (a directory now):
    // replacement refuses and does not touch it.
    fs::remove_file(&active_path)?;
    fs::create_dir(&active_path)?;
    if fs::read(&active_path).is_err() {
        let load = expect_load_error(replace_recovered_factory_file(
            &handle,
            &committed_factory_toml()?,
        ))?;
        assert_eq!(load.kind, LoadErrorKind::Unreadable);
        assert!(
            active_path.is_dir(),
            "refusal did not replace the active path"
        );
    }

    // Active bytes changed after archiving (concurrent write): refuse.
    fs::remove_dir(&active_path)?;
    let intervening = b"concurrent writer bytes";
    fs::write(&active_path, intervening)?;
    let err = replace_recovered_factory_file(&handle, &committed_factory_toml()?);
    assert!(matches!(err, Err(SaveError::Load(_))));
    assert_eq!(fs::read(&active_path)?, intervening);

    // Active restored to exactly the archived unreadable bytes: replacement
    // succeeds and the store loads again with real content.
    fs::write(&active_path, corrupt)?;
    let good = updated_factory_toml()?;
    replace_recovered_factory_file(&handle, &good)?;
    assert_eq!(fs::read_to_string(&active_path)?, good);
    load_factory(root).map_err(|e| e.to_string())?;

    // If the archive was removed, replacement refuses.
    let handle3 = recover_factory_file(root, FactoryStoreFile::FactoryToml)?;
    fs::remove_file(handle3.archive_path())?;
    let before = fs::read(&active_path)?;
    assert!(replace_recovered_factory_file(&handle3, &committed_factory_toml()?).is_err());
    assert_eq!(fs::read(&active_path)?, before);
    Ok(())
}
