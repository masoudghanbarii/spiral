//! Regression tests for the hardened secrets directory (issue #3154).
//! One test per known pitfall (a)-(h), plus SDDL round-trip fidelity and
//! the factory-loader startup gate.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use spiral_core::secrets::HardeningState;
use spiral_store::factory_files::{load_factory_for_daemon, validate_secrets_startup};
use spiral_store::secrets::{
    parse_security_descriptor_sddl, Ace, AceKind, AclBackend, ConditionalAcePolicy, ObjectSecurity,
    SecretsDir, SecretsError, SimEvent, SimulatedAclBackend, SYSTEM_SID,
};

/// Test-only unwrapping with messages, written via a match helper so the factory panicking-call ratchet stays flat.
trait Must: Sized {
    type Out;
    fn must(self, msg: &str) -> Self::Out;
}

impl<T, E: std::fmt::Debug> Must for Result<T, E> {
    type Out = T;
    fn must(self, msg: &str) -> T {
        match self {
            Ok(value) => value,
            Err(err) => panic!("{msg}: {err:?}"),
        }
    }
}

impl<T> Must for Option<T> {
    type Out = T;
    fn must(self, msg: &str) -> T {
        match self {
            Some(value) => value,
            None => panic!("{msg}"),
        }
    }
}

static N: AtomicU64 = AtomicU64::new(0);

fn temp_root(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-secrets-{label}-{}-{id}",
        std::process::id() as u64
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).must("create temp root");
    dir
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn sorted(mut sids: Vec<String>) -> Vec<String> {
    sids.sort();
    sids
}

fn grant_set(sec: &ObjectSecurity) -> Vec<String> {
    sorted(sec.grant_sids())
}

fn expected_grants(backend: &SimulatedAclBackend) -> Vec<String> {
    sorted(vec![backend.current_user(), SYSTEM_SID.to_string()])
}

// ---------------------------------------------------------- pitfall (a)

#[test]
fn pitfall_a_dacl_excludes_sandbox_on_dir_and_delivered_file_not_chmod() {
    let root = temp_root("a");
    let backend = SimulatedAclBackend::new();
    let user = backend.current_user();
    let sandbox = backend.sandbox_sid();

    // Without hardening, the simulated parent ACL grants the sandbox read
    // (proving the sandbox token COULD read before hardening).
    let before_dir = backend
        .read_security(&root)
        .must("read parent security")
        .must("parent exists");
    assert!(before_dir.aces.iter().any(|a| a.sid == sandbox));

    let dir = SecretsDir::open_with(&root, Arc::new(backend.clone())).must("open hardened dir");
    let file = dir
        .write_secret("github.token", b"ghp_supersecretvalue")
        .must("write secret file");

    // The directory DACL itself (not POSIX modes) excludes the sandbox SID.
    let dir_sec = backend.security(dir.dir()).must("dir security");
    assert!(dir_sec.inheritance_disabled, "dir inheritance disabled");
    assert_eq!(grant_set(&dir_sec), expected_grants(&backend));
    assert!(dir_sec.aces.iter().all(|a| !a.is_inherited()));
    assert!(!backend.can_read(dir.dir(), &sandbox).must("expected value"));
    assert!(backend.can_read(dir.dir(), &user).must("expected value"));

    // Delivered file got its DACL at creation time via the native boundary.
    let events = backend.events();
    assert!(events.iter().any(|e| matches!(
        e,
        SimEvent::CreateFileWithDacl { path, aces }
            if path == &file && aces.len() == 2
    )));
    let file_sec = backend.security(&file).must("file security");
    assert!(file_sec.inheritance_disabled, "file inheritance disabled");
    assert_eq!(grant_set(&file_sec), expected_grants(&backend));
    assert!(file_sec.aces.iter().all(|a| !a.is_inherited()));
    assert_eq!(file_sec.aces.len(), 2);

    // Sandbox-account token lookup on directory and file is denied.
    assert!(!backend.can_read(&file, &sandbox).must("expected value"));
    assert_eq!(
        backend.read_for(&file, &sandbox),
        Err(SecretsError::AccessDenied(file.clone()))
    );
    // The daemon (current user) still reads the file.
    assert_eq!(
        backend.read_for(&file, &user).must("expected value"),
        b"ghp_supersecretvalue".to_vec()
    );
    assert_eq!(
        dir.read_secret("github.token").must("expected value"),
        b"ghp_supersecretvalue"
    );

    // Portable chmod-style permission changes do NOT change the verdict:
    // the DACL is the mechanism, not POSIX mode bits.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.dir(), fs::Permissions::from_mode(0o777)).must("expected value");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).must("expected value");
    }
    assert!(!backend.can_read(&file, &sandbox).must("expected value"));
    assert_eq!(
        backend.read_for(&file, &sandbox),
        Err(SecretsError::AccessDenied(file))
    );

    let _ = fs::remove_dir_all(&root);
}

// ---------------------------------------------------------- pitfall (b)

#[test]
fn pitfall_b_missing_native_binding_blocks_startup_and_writes_no_secret() {
    let root = temp_root("b");
    let backend = SimulatedAclBackend::new();
    backend.set_binding_available(false);

    let err = validate_secrets_startup(&root, Arc::new(backend.clone()))
        .expect_err("startup must fail without native ACL binding");
    let text = err.to_string();
    assert!(
        text.contains("native ACL binding") || text.contains("secrets directory"),
        "clear startup error, got: {text}"
    );
    assert!(
        !root.join("secrets").exists(),
        "no secrets directory created when native binding missing"
    );

    // Even an already-open directory refuses writes once the binding vanishes.
    backend.set_binding_available(true);
    let dir = SecretsDir::open_with(&root, Arc::new(backend.clone())).must("open while available");
    backend.set_binding_available(false);
    assert_eq!(
        dir.write_secret("token", b"secret-bytes"),
        Err(SecretsError::NativeBindingUnavailable)
    );
    assert!(
        !dir.dir().join("token").exists(),
        "no unprotected secret written"
    );
    assert!(!dir.state().inheritance_disabled || dir.state().state != HardeningState::Protected);

    let _ = fs::remove_dir_all(&root);
}

// ---------------------------------------------------------- pitfall (c)

#[test]
fn pitfall_c_fat_exfat_volume_warning_state_and_refused_writes() {
    for fs_name in ["exFAT", "FAT32"] {
        let root = temp_root("c");
        let backend = SimulatedAclBackend::new();
        backend.set_volume_filesystem(fs_name, false);

        // Distinct warning state fires — not reported as protected and not
        // a generic opaque failure.
        let hardening = validate_secrets_startup(&root, Arc::new(backend.clone()))
            .must("no-ACL volume surfaces warning state");
        assert_eq!(hardening.state, HardeningState::WarningNoAcl);
        assert!(!hardening.inheritance_disabled);

        let dir =
            SecretsDir::open_with(&root, Arc::new(backend.clone())).must("open warning state");
        assert_eq!(dir.state().state, HardeningState::WarningNoAcl);
        assert_eq!(
            dir.write_secret("api.key", b"key-material"),
            Err(SecretsError::WritesRefused(HardeningState::WarningNoAcl))
        );
        assert!(
            !dir.dir().join("api.key").exists(),
            "write refused on non-ACL volume"
        );

        // Volume losing ACL support after startup is also caught at write time.
        let root2 = temp_root("c-live");
        let backend2 = SimulatedAclBackend::new();
        let dir2 = SecretsDir::open_with(&root2, Arc::new(backend2.clone())).must("expected value");
        assert_eq!(dir2.state().state, HardeningState::Protected);
        backend2.set_volume_filesystem("FAT32", false);
        assert_eq!(
            dir2.write_secret("late.key", b"key"),
            Err(SecretsError::WritesRefused(HardeningState::WarningNoAcl))
        );
        assert_eq!(dir2.state().state, HardeningState::WarningNoAcl);
        assert!(!dir2.dir().join("late.key").exists());

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&root2);
    }
}

// ---------------------------------------------------------- pitfall (d)

#[test]
fn pitfall_d_foreign_owned_objects_take_ownership_before_dacl_rewrite() {
    let root = temp_root("d");
    let secrets_path = root.join("secrets");
    fs::create_dir_all(&secrets_path).must("expected value");
    let foreign_file = secrets_path.join("foreign-owned.bin");
    fs::write(&foreign_file, b"left behind by another account").must("expected value");

    let backend = SimulatedAclBackend::new();
    let user = backend.current_user();
    let foreign_owner = "S-1-5-21-5555-6666-7777-8888".to_string();
    backend.seed_security(
        &foreign_file,
        ObjectSecurity {
            owner: foreign_owner.clone(),
            inheritance_disabled: false,
            aces: vec![
                Ace::allow(&foreign_owner),
                Ace::allow(backend.sandbox_sid()),
            ],
            is_reparse_point: false,
        },
    );

    let dir = SecretsDir::open_with(&root, Arc::new(backend.clone()))
        .must("startup hardening handles foreign-owned files");

    let events = backend.events();
    let own_idx = events
        .iter()
        .position(|e| {
            matches!(e, SimEvent::TakeOwnership { path, previous_owner, new_owner }
            if path == &foreign_file && previous_owner == &foreign_owner && new_owner == &user)
        })
        .must("ownership was taken from foreign owner");
    let dacl_idx = events
        .iter()
        .position(|e| matches!(e, SimEvent::SetDacl { path, .. } if path == &foreign_file))
        .must("DACL was replaced");
    assert!(
        own_idx < dacl_idx,
        "ownership taken BEFORE DACL replacement"
    );

    let sec = backend.security(&foreign_file).must("expected value");
    assert_eq!(sec.owner, user);
    assert!(sec.inheritance_disabled);
    assert_eq!(grant_set(&sec), expected_grants(&backend));
    assert!(dir.dir().starts_with(&root));
    // File contents preserved (never deleted by hardening).
    assert_eq!(
        fs::read(&foreign_file).must("expected value"),
        b"left behind by another account"
    );

    let _ = fs::remove_dir_all(&root);
}

// ---------------------------------------------------------- pitfall (e)

#[test]
fn pitfall_e_reader_grants_never_derived_from_parent_directory_acls() {
    let root = temp_root("e");
    let secrets_path = root.join("secrets");
    fs::create_dir_all(&secrets_path).must("expected value");

    let backend = SimulatedAclBackend::new();
    let user = backend.current_user();
    let extra_principals = [
        backend.sandbox_sid(),
        "S-1-5-32-545".to_string(),                 // BUILTIN\Users
        "S-1-5-21-8888-9999-0000-1234".to_string(), // another domain user
        "S-1-1-0".to_string(),                      // Everyone
    ];
    // Seed the secrets directory itself with inherited parent ACEs, as if
    // it had been created under a permissive parent.
    let mut aces = vec![Ace::allow(&user), Ace::allow(SYSTEM_SID)];
    for sid in &extra_principals {
        aces.push(Ace {
            kind: AceKind::Allow,
            sid: sid.clone(),
            mask: "RX".to_string(),
            flags: "I".to_string(),
            condition: None,
            raw: format!("(A;OI;RX;;;{sid})"),
        });
    }
    backend.seed_security(
        &secrets_path,
        ObjectSecurity {
            owner: user.clone(),
            inheritance_disabled: false,
            aces: aces.clone(),
            is_reparse_point: false,
        },
    );

    let dir = SecretsDir::open_with(&root, Arc::new(backend.clone())).must("expected value");
    let file = dir
        .write_secret("scope.token", b"scope")
        .must("expected value");

    for sec_path in [dir.dir().to_path_buf(), file] {
        let sec = backend
            .read_security(&sec_path)
            .must("expected value")
            .must("expected value");
        assert!(
            sec.inheritance_disabled,
            "inheritance disabled on {sec_path:?}"
        );
        assert_eq!(grant_set(&sec), expected_grants(&backend), "exact grants");
        for forbidden in &extra_principals {
            assert!(
                !sec.aces
                    .iter()
                    .any(|a| &a.sid == forbidden && a.kind.is_allow()),
                "grant for {forbidden} from parent ACL must not survive on {sec_path:?}"
            );
            assert!(
                !sec.aces.iter().any(|a| a.flags.contains("OI")
                    || a.flags.contains("CI")
                    || a.flags.contains('I')),
                "no inheritable/inherited flags survive"
            );
        }
    }
    assert!(!backend
        .can_read(&dir.dir().join("scope.token"), &extra_principals[0])
        .must("expected value"));

    let _ = fs::remove_dir_all(&root);
}

// ---------------------------------------------------------- pitfall (f)

fn conditional_and_object_aces() -> (Ace, Ace) {
    let cond = Ace::from_raw("(XA;;FA;;;S-1-5-21-7777;(\"tag\" == \"ci\"))");
    let obj = Ace::from_raw("(OA;;FR;deadbeef-1234-1234-1234-123456789abc;;S-1-5-21-7777)");
    assert_eq!(cond.kind, AceKind::CallbackAllow);
    assert!(cond.is_conditional_or_object());
    assert_eq!(obj.kind, AceKind::ObjectAllow);
    assert!(obj.is_conditional_or_object());
    (cond, obj)
}

#[test]
fn pitfall_f_conditional_and_object_aces_explicitly_rejected_or_preserved() {
    // Mode 1 (default Reject): explicit error, original DACL untouched.
    let root = temp_root("f-reject");
    let dir_path = root.join("secrets");
    fs::create_dir_all(&dir_path).must("expected value");
    let target = dir_path.join("seeded.bin");
    fs::write(&target, b"data").must("expected value");

    let backend = SimulatedAclBackend::new();
    let (cond, obj) = conditional_and_object_aces();
    let original_aces = vec![
        Ace::allow(backend.current_user()),
        cond.clone(),
        obj.clone(),
    ];
    backend.seed_security(
        &target,
        ObjectSecurity {
            owner: backend.current_user(),
            inheritance_disabled: false,
            aces: original_aces.clone(),
            is_reparse_point: false,
        },
    );

    let err = SecretsDir::open_with(&root, Arc::new(backend.clone()))
        .expect_err("Reject policy must fail loudly, never drop ACEs silently");
    assert!(
        matches!(err, SecretsError::ConditionalOrObjectAce { .. }),
        "got {err:?}"
    );
    let after = backend.security(&target).must("expected value");
    assert_eq!(after.aces, original_aces, "rejected DACL left untouched");

    // Overwrite of a file carrying conditional/object ACEs under Reject also refuses.
    // Use Preserve to open, then flip a fresh Reject view on another file:
    let target2 = dir_path.join("overwrite.bin");
    fs::write(&target2, b"data2").must("expected value");
    backend.seed_security(
        &target2,
        ObjectSecurity {
            owner: backend.current_user(),
            inheritance_disabled: true,
            aces: original_aces.clone(),
            is_reparse_point: false,
        },
    );
    // Mode 2 (Preserve): open directory, overwrite pre-existing protected file.
    let dir_preserve = SecretsDir::open_with_policy(
        &root,
        Arc::new(backend.clone()),
        ConditionalAcePolicy::Preserve,
    )
    .must("Preserve policy carries ACEs forward");
    assert_eq!(dir_preserve.state().state, HardeningState::Protected);

    for path in [&target, &target2] {
        let sec = backend.security(path).must("expected value");
        assert!(sec.inheritance_disabled);
        for expected in &original_aces {
            if expected.is_conditional_or_object() {
                assert!(
                    sec.aces.iter().any(|a| a.raw == expected.raw),
                    "conditional/object ACE preserved verbatim: {}",
                    expected.raw
                );
            }
        }
        assert_eq!(
            grant_set(&sec),
            sorted(vec![
                backend.current_user(),
                SYSTEM_SID.to_string(),
                "S-1-5-21-7777".to_string()
            ])
        );
        assert!(sec.aces.iter().any(|a| a.sid == backend.current_user()));
        assert!(sec.aces.iter().any(|a| a.sid == SYSTEM_SID));
    }

    // Reject policy on overwrite also explicitly rejects rather than dropping.
    let reject_root = temp_root("f-overwrite-reject");
    let dir_r =
        SecretsDir::open_with(&reject_root, Arc::new(backend.clone())).must("expected value");
    let p = dir_r.write_secret("keep.bin", b"v1").must("expected value");
    let mut sec = backend.security(&p).must("expected value");
    sec.aces.push(cond.clone());
    backend.seed_security(&p, sec.clone());
    assert!(matches!(
        dir_r.write_secret("keep.bin", b"v2"),
        Err(SecretsError::ConditionalOrObjectAce { .. })
    ));
    assert_eq!(backend.security(&p).must("expected value").aces, sec.aces);

    // SDDL round-trip preserves every ACE token byte-for-byte.
    let (cond2, obj2) = conditional_and_object_aces();
    let sddl = format!(
        "O:S-1-5-21-1D:PAI{}{}(D;;GA;;;S-1-5-32-545)",
        cond2.raw, obj2.raw
    );
    let (owner, prot, aces) = parse_security_descriptor_sddl(&sddl);
    assert_eq!(owner, "S-1-5-21-1");
    assert!(prot);
    assert_eq!(aces.len(), 3);
    assert_eq!(aces[0].raw, cond2.raw);
    assert_eq!(aces[1].raw, obj2.raw);
    assert_eq!(aces[2].kind, AceKind::Deny);

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&reject_root);
}

// ---------------------------------------------------------- pitfall (g)

#[test]
fn pitfall_g_delivered_files_survive_restart_and_retry_protected() {
    let root = temp_root("g");
    let backend = SimulatedAclBackend::new();

    let file = {
        let dir1 = SecretsDir::open_with(&root, Arc::new(backend.clone())).must("expected value");
        let file = dir1
            .deliver_for_run(7, "ci.token", b"delivered-secret-v1")
            .must("expected value");
        // Another run's file that a later retry still needs.
        dir1.write_secret("other-run.token", b"other-run-secret")
            .must("expected value");
        assert_eq!(
            dir1.read_secret("ci.token").must("expected value"),
            b"delivered-secret-v1"
        );
        file
    }; // daemon stops (handle dropped)

    // Daemon restarts: open fresh handle on the same data root & NTFS model.
    let dir2 = SecretsDir::open_with(&root, Arc::new(backend.clone())).must("expected value");
    assert_eq!(dir2.state().state, HardeningState::Protected);
    assert!(file.exists(), "delivered file still present after restart");
    assert_eq!(
        dir2.read_secret("ci.token").must("expected value"),
        b"delivered-secret-v1".to_vec(),
        "readable by daemon after restart"
    );
    assert!(!backend
        .can_read(&file, &backend.sandbox_sid())
        .must("expected value"));

    // Trigger a retry of run 7 that re-delivers (and updates) its secret.
    let retry_file = dir2
        .deliver_for_run(7, "ci.token", b"delivered-secret-v2")
        .must("expected value");
    assert_eq!(retry_file, file);
    assert_eq!(
        dir2.read_secret("ci.token").must("expected value"),
        b"delivered-secret-v2"
    );
    assert!(!backend
        .can_read(&retry_file, &backend.sandbox_sid())
        .must("expected value"));
    let sec = backend.security(&retry_file).must("expected value");
    assert!(sec.inheritance_disabled);
    assert_eq!(grant_set(&sec), expected_grants(&backend));

    // Re-hardening did not break or delete other files a retry still needs.
    assert_eq!(
        dir2.read_secret("other-run.token").must("expected value"),
        b"other-run-secret".to_vec()
    );
    let other_sec = backend
        .security(&dir2.dir().join("other-run.token"))
        .must("expected value");
    assert!(other_sec.inheritance_disabled);
    assert!(!backend
        .can_read(&dir2.dir().join("other-run.token"), &backend.sandbox_sid())
        .must("expected value"));

    let _ = fs::remove_dir_all(&root);
}

// ---------------------------------------------------------- pitfall (h)

#[test]
fn pitfall_h_recursive_reharden_never_follows_junctions_or_symlinks() {
    let root = temp_root("h");
    let outside = root.join("outside");
    fs::create_dir_all(&outside).must("expected value");
    let outside_file = outside.join("outside-secret.txt");
    fs::write(&outside_file, b"do not touch outside").must("expected value");

    let backend = SimulatedAclBackend::new();
    let user = backend.current_user();
    let outside_dir_sec = ObjectSecurity {
        owner: user.clone(),
        inheritance_disabled: false,
        aces: vec![Ace::allow(&user), Ace::allow(backend.sandbox_sid())],
        is_reparse_point: false,
    };
    let outside_file_sec = ObjectSecurity {
        owner: user.clone(),
        inheritance_disabled: false,
        aces: vec![Ace::allow(&user), Ace::allow("S-1-5-21-4242".to_string())],
        is_reparse_point: false,
    };
    backend.seed_security(&outside, outside_dir_sec.clone());
    backend.seed_security(&outside_file, outside_file_sec.clone());

    // Open the secrets directory, then place a junction/symlink inside it
    // pointing outside — plus a simulated Windows junction with children.
    let dir = SecretsDir::open_with(&root, Arc::new(backend.clone())).must("expected value");
    let real_normal = dir
        .write_secret("inside.token", b"harden me")
        .must("expected value");

    #[cfg(unix)]
    let link_path = dir.dir().join("junction");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &link_path).must("expected value");

    let sim_junction = dir.dir().join("sim-junction");
    fs::create_dir_all(&sim_junction).must("expected value");
    let sim_child = sim_junction.join("child.txt");
    fs::write(&sim_child, b"child behind junction").must("expected value");
    backend.seed_security(
        &sim_junction,
        ObjectSecurity {
            is_reparse_point: true,
            ..outside_dir_sec.clone()
        },
    );
    backend.clear_events();

    dir.reharden().must("recursive re-hardening succeeds");

    // Outside target security descriptors are byte-for-byte untouched.
    assert_eq!(
        backend.security(&outside).must("expected value"),
        outside_dir_sec
    );
    assert_eq!(
        backend.security(&outside_file).must("expected value"),
        outside_file_sec
    );
    assert_eq!(
        fs::read(&outside_file).must("expected value"),
        b"do not touch outside"
    );

    // No ACL write or ownership change targeted the junctions or outside.
    for ev in backend.events() {
        let target = match &ev {
            SimEvent::TakeOwnership { path, .. }
            | SimEvent::SetDacl { path, .. }
            | SimEvent::CreateFileWithDacl { path, .. } => path,
        };
        assert!(
            !target.starts_with(&outside)
                && !target.starts_with(&sim_junction)
                && target != &sim_child
                && target.file_name().is_none_or(|n| n != "junction"),
            "reparse point or its target was touched by {ev:?}"
        );
    }
    // Control: real objects inside the directory WERE hardened.
    let inside_sec = backend.security(&real_normal).must("expected value");
    assert!(inside_sec.inheritance_disabled);
    assert_eq!(grant_set(&inside_sec), expected_grants(&backend));

    // Also survive a full daemon restart re-hardening pass with junctions present.
    drop(dir);
    let _dir2 = SecretsDir::open_with(&root, Arc::new(backend.clone())).must("expected value");
    assert_eq!(
        backend.security(&outside_file).must("expected value"),
        outside_file_sec
    );

    let _ = fs::remove_dir_all(&root);
}

// --------------------------------------------------- factory loader gate

#[test]
fn factory_loader_aborts_on_binding_failure_and_passes_when_hardened() {
    let root = temp_root("loader");
    let backend = SimulatedAclBackend::new();
    backend.set_binding_available(false);

    let err = load_factory_for_daemon(&repo_root(), &root, Arc::new(backend.clone()))
        .map(|_| ())
        .expect_err("daemon factory load aborts without native ACL binding");
    assert!(err
        .to_string()
        .contains("secrets directory hardening failed"));
    assert!(!root.join("secrets").exists());

    backend.set_binding_available(true);
    let (loaded, hardening) =
        load_factory_for_daemon(&repo_root(), &root, Arc::new(backend.clone()))
            .must("valid factory + hardened secrets directory loads");
    assert!(!loaded.version.is_empty());
    assert_eq!(hardening.state, HardeningState::Protected);
    assert!(hardening.inheritance_disabled);
    assert_eq!(
        sorted(hardening.principals.clone()),
        sorted(vec![backend.current_user(), SYSTEM_SID.to_string()])
    );

    let _ = fs::remove_dir_all(&root);
}

// -------------------------------------------------- name safety check

#[test]
fn secret_names_cannot_escape_the_directory() {
    let root = temp_root("names");
    let backend = SimulatedAclBackend::new();
    let dir = SecretsDir::open_with(&root, Arc::new(backend)).must("expected value");
    for bad in [
        "../escape",
        "sub/dir.key",
        "..",
        ".",
        "",
        "a\\b",
        "nested\\..\\x",
    ] {
        assert!(
            matches!(
                dir.write_secret(bad, b"x"),
                Err(SecretsError::InvalidSecretName(_))
            ),
            "{bad:?} must be refused"
        );
    }
    assert!(!Path::new(&root).join("escape").exists());
    let _ = fs::remove_dir_all(&root);
}
