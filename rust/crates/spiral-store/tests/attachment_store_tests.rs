//! Filesystem regression tests for per-run attachment isolation
//! (issue #1720): pitfalls 6a (recency), 6b (explicit references), 6d
//! (traversal / symlink escapes at ingest and resolve), 6e (stale root
//! reuse on retry), explicit grants, and worktree materialization/audit.

use std::fs;
use std::path::Path;

use spiral_core::attachment::{
    run_rel_dir, work_item_dir, AttachmentError, AttachmentPolicy, AttachmentScope, CrossRunGrant,
};
use spiral_core::factory::Mode;
use spiral_store::attachment_store::AttachmentStore;

fn item(n: u64) -> spiral_core::span::ItemRef {
    format!("octo/spiral#{n}").parse().unwrap()
}

fn on() -> AttachmentPolicy {
    AttachmentPolicy {
        mode: Mode::On,
        allow_shared: false,
    }
}

fn scope(run: u64) -> AttachmentScope {
    AttachmentScope::new("fedcba987654", item(42), run)
}

#[test]
fn pitfall_6a_newer_other_run_never_returned_and_no_recency_api() {
    let tmp = tempfile::tempdir().unwrap();
    let store = AttachmentStore::new(tmp.path());

    store
        .ingest(
            &scope(100),
            "aaaaaaaaaaaaaaaa",
            "comment",
            "body://run100",
            b"run 100 body",
        )
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(25));
    // Second run writes a newer attachment with the same message id AND a
    // message id run 100 does not have.
    store
        .ingest(
            &scope(200),
            "bbbbbbbbbbbbbbbb",
            "comment",
            "body://run200",
            b"run 200 NEWER",
        )
        .unwrap();
    store
        .ingest(
            &scope(200),
            "bbbbbbbbbbbbbbbb",
            "only-in-200",
            "body://new",
            b"newer only",
        )
        .unwrap();

    // Run 100 resolves only its own bytes.
    let got = store
        .resolve(&scope(100), "attachment://comment", &on(), &[])
        .expect("run 100 has comment");
    assert_eq!(store.read_content(&got).unwrap(), b"run 100 body");
    assert_eq!(got.scope.run, 100);

    // Asking for a message only newer run 200 has never returns run 200's file.
    let missing = store.resolve(&scope(100), "only-in-200", &on(), &[]);
    assert!(matches!(missing, Err(AttachmentError::OutOfScope { .. })));

    // Recency lookup API returns an error unconditionally.
    assert!(matches!(
        store.resolve_latest(&scope(100)),
        Err(AttachmentError::RecencyLookupDisabled)
    ));

    // allow_shared = true still does not serve without an explicit grant.
    let shared = AttachmentPolicy {
        mode: Mode::On,
        allow_shared: true,
    };
    assert!(store
        .resolve(&scope(100), "only-in-200", &shared, &[])
        .is_err());

    // Explicit grant serves only the exact granted key and hash.
    let manifest200 = store.load_manifest(&item(42), 200, "fedcba987654").unwrap();
    let entry = manifest200.entry("only-in-200").unwrap();
    let grant = CrossRunGrant {
        factory_version: "fedcba987654".into(),
        item: item(42),
        run: 200,
        message_id: "only-in-200".into(),
        sha256: entry.sha256.clone(),
    };
    let granted = store
        .resolve(&scope(100), "only-in-200", &shared, &[grant])
        .expect("explicit grant works");
    assert_eq!(granted.scope.run, 200);
    assert_eq!(store.read_content(&granted).unwrap(), b"newer only");
}

#[test]
fn pitfall_6b_vague_and_latest_prompt_references_cannot_resolve() {
    let tmp = tempfile::tempdir().unwrap();
    let store = AttachmentStore::new(tmp.path());
    store
        .ingest(&scope(1), "aaaaaaaaaaaaaaa1", "msg-own", "s", b"mine")
        .unwrap();
    store
        .ingest(&scope(2), "aaaaaaaaaaaaaaa2", "msg-other", "s", b"other")
        .unwrap();

    for vague in [
        "the latest attachment",
        "attachment://latest",
        "latest",
        "newest",
        "most recent",
    ] {
        assert!(
            store.resolve(&scope(1), vague, &on(), &[]).is_err(),
            "{vague} must fail"
        );
    }
    assert!(store.resolve(&scope(1), "msg-other", &on(), &[]).is_err());
    let own = store
        .resolve(&scope(1), "attachment://msg-own", &on(), &[])
        .unwrap();
    assert_eq!(store.read_content(&own).unwrap(), b"mine");
}

#[test]
fn pitfall_6d_traversal_and_symlink_escapes_rejected_at_ingest_and_resolve() {
    let tmp = tempfile::tempdir().unwrap();
    let store = AttachmentStore::new(tmp.path());
    store
        .ingest(&scope(1), "aaaaaaaaaaaaaaaa", "m1", "s", b"run1-secret")
        .unwrap();
    store
        .ingest(&scope(2), "bbbbbbbbbbbbbbbb", "m2", "s", b"run2-secret")
        .unwrap();

    // Ingest traversal message ids are refused before any file is written.
    for bad in ["../2/m2", "..", "a/b", "/abs", "x\\y", "a\0b"] {
        assert!(
            store
                .ingest(&scope(1), "aaaaaaaaaaaaaaaa", bad, "s", b"evil")
                .is_err(),
            "{bad:?}"
        );
    }
    assert!(!tmp.path().join("attachments").join("evil").exists());

    // Symlinked message directory and symlinked `content` pointing at run 2
    // are refused on resolve even with a valid manifest entry.
    let run1_dir = store.run_dir(&item(42), 1);
    #[cfg(unix)]
    {
        // Manifest entry exists for `sneaky` with matching bytes/hash, but
        // its directory was swapped for a symlink to run 2's directory.
        store
            .ingest(&scope(1), "aaaaaaaaaaaaaaaa", "sneaky", "s", b"run2-secret")
            .unwrap();
        let sneaky_dir = run1_dir.join("sneaky");
        fs::remove_dir_all(&sneaky_dir).unwrap();
        std::os::unix::fs::symlink(store.run_dir(&item(42), 2).join("m2"), &sneaky_dir).unwrap();
        assert!(matches!(
            store.resolve(&scope(1), "sneaky", &on(), &[]),
            Err(AttachmentError::SymlinkEscape { .. })
        ));

        // Symlink `content` inside a real message dir -> SymlinkEscape.
        store
            .ingest(
                &scope(1),
                "aaaaaaaaaaaaaaaa",
                "sneaky-file",
                "s",
                b"run2-secret",
            )
            .unwrap();
        let content_path = run1_dir.join("sneaky-file/content");
        fs::remove_file(&content_path).unwrap();
        std::os::unix::fs::symlink(
            store.run_dir(&item(42), 2).join("m2/content"),
            &content_path,
        )
        .unwrap();
        assert!(is_symlink(&content_path));
        assert!(matches!(
            store.resolve(&scope(1), "sneaky-file", &on(), &[]),
            Err(AttachmentError::SymlinkEscape { .. })
        ));
    }

    // Symlink source passed to ingest_file is refused.
    let src_file = tmp.path().join("source.txt");
    fs::write(&src_file, b"real source").unwrap();
    let link_src = tmp.path().join("link-src.txt");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&src_file, &link_src).unwrap();
    #[cfg(unix)]
    assert!(matches!(
        store.ingest_file(&scope(1), "aaaaaaaaaaaaaaaa", "from-link", "s", &link_src),
        Err(AttachmentError::SymlinkEscape { .. })
    ));

    // Forged manifest.json containing `../` rel_path is rejected at load and resolve.
    // Restore `manifest.json` first by re-ingesting so later steps have a clean run root.
    let mut m1 = store.load_manifest(&item(42), 1, "fedcba987654").unwrap();
    m1.entries
        .push(spiral_core::attachment::AttachmentManifestEntry {
            message_id: "evil".into(),
            source: "s".into(),
            sha256: "a".repeat(64),
            bytes: 1,
            rel_path: format!("attachments/{}/../2/m2/content", work_item_dir(&item(42))),
        });
    m1.chain_hash = m1.compute_chain();
    fs::write(
        run1_dir.join("manifest.json"),
        serde_json::to_vec_pretty(&m1).unwrap(),
    )
    .unwrap();
    assert!(store.load_manifest(&item(42), 1, "fedcba987654").is_err());
    assert!(store.resolve(&scope(1), "evil", &on(), &[]).is_err());

    // ingest_file never reads out of another run's attachment root.
    let other_content = store.run_dir(&item(42), 2).join("m2/content");
    assert!(matches!(
        store.ingest_file(
            &scope(1),
            "aaaaaaaaaaaaaaaa",
            "copy-foreign",
            "s",
            &other_content
        ),
        Err(AttachmentError::OutOfScope { .. })
    ));
}

#[cfg(unix)]
fn is_symlink(p: &Path) -> bool {
    fs::symlink_metadata(p)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

#[test]
fn pitfall_6e_retries_never_inherit_stale_root_and_hash_chain_flags_reuse() {
    let tmp = tempfile::tempdir().unwrap();
    let store = AttachmentStore::new(tmp.path());

    // First attempt (run 77) fails with an attachment.
    store
        .ingest(
            &scope(77),
            "1111111111111111",
            "stale-only",
            "s",
            b"old attempt bytes",
        )
        .unwrap();
    let old_file = store.run_dir(&item(42), 77).join("stale-only/content");
    assert!(old_file.exists());

    // Fresh run id retry (78): its root has no `stale-only` and resolution fails.
    store
        .ingest(
            &scope(78),
            "2222222222222222",
            "fresh-only",
            "s",
            b"new attempt bytes",
        )
        .unwrap();
    assert!(store.resolve(&scope(78), "stale-only", &on(), &[]).is_err());
    let m78 = store.load_manifest(&item(78), 78, "fedcba987654").unwrap();
    assert_eq!(m78.entries.len(), 1);
    assert_eq!(m78.entries[0].message_id, "fresh-only");

    // Reused run id with a new attempt token: stale root is wiped.
    store
        .ingest(
            &scope(77),
            "3333333333333333",
            "retry-fresh",
            "s",
            b"fresh attempt",
        )
        .unwrap();
    assert!(
        !old_file.exists(),
        "prior attempt's attachment root content must be wiped"
    );
    let m77_new = store.load_manifest(&item(42), 77, "fedcba987654").unwrap();
    assert_eq!(m77_new.attempt, "3333333333333333");
    assert!(m77_new.entry("stale-only").is_none());
    assert!(store.resolve(&scope(77), "stale-only", &on(), &[]).is_err());

    // Corrupting the hash chain flags reuse on load and blocks resolution.
    let mut tampered = m77_new;
    tampered.entries[0].sha256 = "0".repeat(64);
    fs::write(
        store.run_dir(&item(42), 77).join("manifest.json"),
        serde_json::to_vec_pretty(&tampered).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        store.load_manifest(&item(42), 77, "fedcba987654"),
        Err(AttachmentError::ManifestReuse { .. })
    ));
    // And `prepare_run_root` on next ingest treats an invalid chain as stale and wipes it.
    store
        .ingest(
            &scope(77),
            "3333333333333333",
            "after-corrupt",
            "s",
            b"clean",
        )
        .unwrap();
    assert!(store
        .load_manifest(&item(42), 77, "fedcba987654")
        .unwrap()
        .entry("retry-fresh")
        .is_none());
}

#[test]
fn worktree_materialization_and_post_agent_escape_detection_and_cleanup() {
    let tmp = tempfile::tempdir().unwrap();
    let store = AttachmentStore::new(tmp.path().join("home"));
    let m1 = store
        .ingest(&scope(1), "aaaaaaaaaaaaaaaa", "spec", "s", b"spec bytes")
        .unwrap();
    store
        .ingest(
            &scope(2),
            "bbbbbbbbbbbbbbbb",
            "spec",
            "s",
            b"other run spec",
        )
        .unwrap();

    let wt = tmp.path().join("worktree");
    fs::create_dir_all(&wt).unwrap();
    let written = store.materialize_into_worktree(&m1, &wt).unwrap();
    assert_eq!(written.len(), 1);
    let expected_rel = run_rel_dir(&item(42), 1).join("spec/content");
    assert_eq!(written[0], wt.join(&expected_rel));
    assert_eq!(fs::read(&written[0]).unwrap(), b"spec bytes");
    assert!(store.audit_worktree(&wt, &scope(1), &m1).is_empty());

    // Simulate an agent writing another run's attachment dir into its worktree
    // AND symlinking to run 2's content.
    let foreign_dir = wt
        .join("attachments")
        .join(work_item_dir(&item(42)))
        .join("2");
    fs::create_dir_all(&foreign_dir).unwrap();
    fs::write(foreign_dir.join("spec"), b"other run spec").unwrap();
    let own_msg = wt.join(run_rel_dir(&item(42), 1)).join("spec");
    let link = own_msg.join("stolen");
    #[cfg(unix)]
    std::os::unix::fs::symlink(store.run_dir(&item(42), 2).join("spec/content"), &link).unwrap();

    #[cfg(unix)]
    {
        let found = store.audit_worktree(&wt, &scope(1), &m1);
        assert!(
            found.len() >= 2,
            "foreign dir and symlink flagged: {found:?}"
        );
        let removed = store.clean_worktree_violations(&wt, &scope(1), &found);
        assert!(removed >= 2);
        assert!(!foreign_dir.exists());
        assert!(fs::symlink_metadata(&link).is_err());
        assert!(!wt
            .join("attachments")
            .join(work_item_dir(&item(42)))
            .join("2")
            .exists());
        // Cleaning removed the symlink, never run 2's real content.
        assert_eq!(
            fs::read(store.run_dir(&item(42), 2).join("spec/content")).unwrap(),
            b"other run spec"
        );
        assert!(store.audit_worktree(&wt, &scope(1), &m1).is_empty());
        // Own materialized attachment remains untouched.
        assert_eq!(
            fs::read(written[0].clone().parent().unwrap().join("content")).unwrap(),
            b"spec bytes"
        );
    }
}
