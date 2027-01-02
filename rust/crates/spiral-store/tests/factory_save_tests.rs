//! Guarded store writes (issue #5987): `save_factory_file` treats only a
//! genuinely absent file as fresh, returns the original `LoadError` for
//! unreadable / zero-byte / parse-failed files without writing a byte, and
//! allows replacement only after explicit timestamped recovery.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use spiral_store::factory_files::{
    load_factory, recover_factory_file, replace_recovered_factory_file, save_factory_file,
    FactoryStoreFile, LoadErrorKind, SaveError,
};

static N: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> Self {
        let id = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "spiral-factory-save-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp root creates");
        Self(dir)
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

fn committed_factory_toml() -> String {
    fs::read_to_string(repo_root().join("factory/factory.toml")).expect("committed factory.toml")
}

fn committed_invariants_toml() -> String {
    fs::read_to_string(repo_root().join("factory/invariants.toml")).expect("committed invariants")
}

/// A valid edit of `factory.toml`: trailing comment keeps every parsed
/// field identical while changing the factory version hash.
fn updated_factory_toml() -> String {
    format!(
        "{}\n# updated by guarded save test\n",
        committed_factory_toml()
    )
}

fn write_pair(root: &Path) {
    let factory_dir = root.join("factory");
    fs::create_dir_all(&factory_dir).expect("factory dir");
    fs::write(factory_dir.join("factory.toml"), committed_factory_toml()).expect("factory.toml");
    fs::write(
        factory_dir.join("invariants.toml"),
        committed_invariants_toml(),
    )
    .expect("invariants.toml");
}

fn active(root: &Path, file: FactoryStoreFile) -> PathBuf {
    root.join(file.relative_path())
}

fn original_load_error(root: &Path) -> spiral_store::factory_files::LoadError {
    load_factory(root).expect_err("store does not load")
}

#[test]
fn save_against_missing_files_creates_them_and_succeeds() {
    // Whole factory/ directory absent.
    let tmp = TempRoot::new("missing-all");
    let root = tmp.path();
    let load_err = original_load_error(root);
    assert_eq!(load_err.kind, LoadErrorKind::Missing);

    save_factory_file(
        root,
        FactoryStoreFile::FactoryToml,
        &committed_factory_toml(),
    )
    .expect("missing factory.toml is a fresh start");
    assert_eq!(
        fs::read_to_string(root.join("factory/factory.toml")).unwrap(),
        committed_factory_toml()
    );

    save_factory_file(
        root,
        FactoryStoreFile::InvariantsToml,
        &committed_invariants_toml(),
    )
    .expect("missing invariants.toml is a fresh start");
    let (_, _, version) = load_factory(root).expect("store loads after both files created");

    // Updating an existing, cleanly loading store also succeeds via the same entry point.
    let updated = updated_factory_toml();
    save_factory_file(root, FactoryStoreFile::FactoryToml, &updated).expect("clean store updates");
    let (_, _, new_version) = load_factory(root).expect("store still loads");
    assert_ne!(version, new_version, "version tracks the saved bytes");

    // One missing file while the other exists: missing target is created.
    let tmp2 = TempRoot::new("missing-one");
    fs::create_dir_all(tmp2.path().join("factory")).unwrap();
    fs::write(
        tmp2.path().join("factory/invariants.toml"),
        committed_invariants_toml(),
    )
    .unwrap();
    assert_eq!(
        original_load_error(tmp2.path()).kind,
        LoadErrorKind::Missing
    );
    save_factory_file(
        tmp2.path(),
        FactoryStoreFile::FactoryToml,
        &committed_factory_toml(),
    )
    .expect("missing target file is created");
    load_factory(tmp2.path()).expect("complete store loads");
}

#[test]
fn save_against_zero_byte_file_is_not_fresh_and_stays_byte_identical() {
    for file in [
        FactoryStoreFile::FactoryToml,
        FactoryStoreFile::InvariantsToml,
    ] {
        for empty in [&b""[..], &b"   \n\t"[..]] {
            let tmp = TempRoot::new("zero-byte");
            let root = tmp.path();
            write_pair(root);
            fs::write(active(root, file), empty).unwrap();

            let original = original_load_error(root);
            assert_ne!(
                original.kind,
                LoadErrorKind::Missing,
                "zero-byte store must not classify as missing"
            );
            assert_eq!(original.kind, LoadErrorKind::Unreadable);

            let err = save_factory_file(root, file, &updated_factory_toml())
                .expect_err("zero-byte file refuses save");
            let SaveError::Load(returned) = err else {
                panic!("expected Load error, got {err:?}");
            };
            assert_eq!(returned, original, "returns the original LoadError");
            assert_eq!(
                fs::read(active(root, file)).unwrap(),
                empty,
                "file stays byte-identical"
            );
        }
    }
}

#[test]
fn save_against_unreadable_or_parse_failed_file_returns_original_error_untouched() {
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
        let tmp = TempRoot::new("unreadable");
        let root = tmp.path();
        write_pair(root);
        fs::write(active(root, file), bytes).unwrap();

        let original = original_load_error(root);
        assert_ne!(original.kind, LoadErrorKind::Missing, "{label}");

        let err = save_factory_file(root, file, &updated_factory_toml())
            .expect_err("corrupt/unreadable store refuses save");
        let SaveError::Load(returned) = err else {
            panic!("expected Load error for {label}, got {err:?}");
        };
        assert_eq!(returned, original, "original LoadError for {label}");
        assert_eq!(
            fs::read(active(root, file)).unwrap(),
            bytes,
            "{label} untouched"
        );
    }

    // A directory occupying the active path is an existing, unreadable path,
    // even when the loader reports other TOMLs missing.
    let tmp = TempRoot::new("dir-at-path");
    let root = tmp.path();
    fs::create_dir_all(active(root, FactoryStoreFile::FactoryToml)).unwrap();
    let err = save_factory_file(
        root,
        FactoryStoreFile::FactoryToml,
        &committed_factory_toml(),
    )
    .expect_err("directory at active path refuses save");
    let load = err.load_error().expect("Load refusal");
    assert_ne!(load.kind, LoadErrorKind::Missing);
    assert!(active(root, FactoryStoreFile::FactoryToml).is_dir());

    // Permission-denied bytes (when not running as root): also refused, unchanged.
    let tmp = TempRoot::new("chmod-000");
    let root = tmp.path();
    write_pair(root);
    let target = active(root, FactoryStoreFile::FactoryToml);
    let before = fs::read(&target).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&target).is_err() {
            let err =
                save_factory_file(root, FactoryStoreFile::FactoryToml, &updated_factory_toml())
                    .expect_err("permission-denied file refuses save");
            assert!(matches!(err, SaveError::Load(_)));
        }
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
    }
    assert_eq!(fs::read(&target).unwrap(), before);
}

#[test]
fn missing_and_unreadable_files_take_different_save_branches() {
    let missing = TempRoot::new("branch-missing");
    let unreadable = TempRoot::new("branch-unreadable");
    write_pair(unreadable.path());
    let corrupt = b"not = [valid";
    fs::write(
        active(unreadable.path(), FactoryStoreFile::FactoryToml),
        corrupt,
    )
    .unwrap();

    let missing_kind = original_load_error(missing.path()).kind;
    let unreadable_kind = original_load_error(unreadable.path()).kind;
    assert_eq!(missing_kind, LoadErrorKind::Missing);
    assert_ne!(unreadable_kind, LoadErrorKind::Missing);

    save_factory_file(
        missing.path(),
        FactoryStoreFile::FactoryToml,
        &committed_factory_toml(),
    )
    .expect("missing branch creates the file");

    let err = save_factory_file(
        unreadable.path(),
        FactoryStoreFile::FactoryToml,
        &committed_factory_toml(),
    )
    .expect_err("unreadable branch refuses");
    assert_ne!(err.load_error().unwrap().kind, missing_kind);
    assert_eq!(
        fs::read(active(unreadable.path(), FactoryStoreFile::FactoryToml)).unwrap(),
        corrupt
    );
}

#[test]
fn recovery_archives_bytes_to_timestamped_path_without_changing_active_file() {
    let tmp = TempRoot::new("recover-only");
    let root = tmp.path();
    write_pair(root);
    let corrupt = b"\xff\xfe corrupt owner bytes\n";
    let active_path = active(root, FactoryStoreFile::FactoryToml);
    fs::write(&active_path, corrupt).unwrap();
    let before_load_err = original_load_error(root);

    let handle =
        recover_factory_file(root, FactoryStoreFile::FactoryToml).expect("recovery archives bytes");

    // Archive and active paths are distinct; archive is outside `factory/`
    // so archives never enter the factory version or definition walk.
    assert_ne!(handle.archive_path(), handle.active_path());
    assert_eq!(handle.active_path(), active_path.as_path());
    assert!(handle
        .archive_path()
        .starts_with(root.join(".spiral/factory-recovery")));

    // Timestamped archive file name: `<millis>-<seq>-factory.toml`.
    let name = handle.archive_path().file_name().unwrap().to_str().unwrap();
    let parts: Vec<&str> = name.splitn(3, '-').collect();
    assert_eq!(parts.len(), 3, "archive name shape: {name}");
    assert_eq!(parts[0].len(), 13, "millisecond timestamp prefix: {name}");
    assert!(parts[0].bytes().all(|b| b.is_ascii_digit()));
    assert_eq!(parts[2], "factory.toml");

    // Archiving alone wrote NO replacement: active bytes are byte-identical
    // and the store still fails to load (never presents as a fresh install).
    assert_eq!(fs::read(&active_path).unwrap(), corrupt);
    assert_eq!(fs::read(handle.archive_path()).unwrap(), corrupt);
    assert_eq!(original_load_error(root), before_load_err);

    // A second recovery gets a distinct archive path; a missing active file
    // cannot be archived and creates nothing.
    let handle2 = recover_factory_file(root, FactoryStoreFile::FactoryToml).unwrap();
    assert_ne!(handle.archive_path(), handle2.archive_path());
    assert_eq!(fs::read(handle2.archive_path()).unwrap(), corrupt);

    let tmp2 = TempRoot::new("recover-missing");
    let err = recover_factory_file(tmp2.path(), FactoryStoreFile::FactoryToml)
        .expect_err("missing active file cannot be archived");
    assert!(matches!(err, SaveError::Io { .. }));
    assert!(!active(tmp2.path(), FactoryStoreFile::FactoryToml).exists());
}

#[test]
fn replacement_requires_recovery_and_refuses_still_unreadable_or_changed_active() {
    let tmp = TempRoot::new("replace-flow");
    let root = tmp.path();
    write_pair(root);
    let active_path = active(root, FactoryStoreFile::FactoryToml);
    let corrupt = b"corrupt [toml";
    fs::write(&active_path, corrupt).unwrap();

    // Save before recovery fails; recovery returns the handle; replacement
    // is a separate call.
    assert!(save_factory_file(
        root,
        FactoryStoreFile::FactoryToml,
        &committed_factory_toml()
    )
    .is_err());
    let handle = recover_factory_file(root, FactoryStoreFile::FactoryToml).unwrap();
    assert_eq!(fs::read(&active_path).unwrap(), corrupt);

    // Active path became unreadable at the byte level (a directory now):
    // replacement refuses and does not touch it.
    fs::remove_file(&active_path).unwrap();
    fs::create_dir(&active_path).unwrap();
    if fs::read(&active_path).is_err() {
        let err = replace_recovered_factory_file(&handle, &committed_factory_toml())
            .expect_err("still-unreadable active path refuses replacement");
        assert_eq!(
            err.load_error().expect("Load refusal").kind,
            LoadErrorKind::Unreadable
        );
        assert!(
            active_path.is_dir(),
            "refusal did not replace the active path"
        );
    }

    // Active bytes changed after archiving (concurrent write): refuse.
    fs::remove_dir(&active_path).unwrap();
    let intervening = b"concurrent writer bytes";
    fs::write(&active_path, intervening).unwrap();
    let err = replace_recovered_factory_file(&handle, &committed_factory_toml())
        .expect_err("changed active bytes refuse replacement");
    assert!(matches!(err, SaveError::Load(_)));
    assert_eq!(fs::read(&active_path).unwrap(), intervening);

    // Active restored to exactly the archived unreadable bytes: replacement
    // succeeds and the store loads again with real content.
    fs::write(&active_path, corrupt).unwrap();
    let good = updated_factory_toml();
    replace_recovered_factory_file(&handle, &good).expect("replacement after recovery succeeds");
    assert_eq!(fs::read_to_string(&active_path).unwrap(), good);
    load_factory(root).expect("replaced store loads cleanly");

    // If the archive was removed, replacement refuses.
    let handle3 = recover_factory_file(root, FactoryStoreFile::FactoryToml).unwrap();
    fs::remove_file(handle3.archive_path()).unwrap();
    let before = fs::read(&active_path).unwrap();
    assert!(replace_recovered_factory_file(&handle3, &committed_factory_toml()).is_err());
    assert_eq!(fs::read(&active_path).unwrap(), before);
}
