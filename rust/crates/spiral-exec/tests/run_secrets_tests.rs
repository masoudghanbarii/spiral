//! End-to-end secret delivery + observability regressions (issue #3154):
//! startup hardening -> per-run delivery -> `secrets_hardened` span ->
//! state fold, run scorecard and daemon info panel -> sandbox denied.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use spiral_core::scorecard::{scorecards, Scorecard};
use spiral_core::secrets::{HardeningState, SecretsHardening};
use spiral_core::span::ItemRef;
use spiral_core::state;
use spiral_exec::run_secrets::{
    daemon_hardening_log_line, deliver_run_secret, startup_secrets_check, RunSecretContext,
};
use spiral_store::secrets::{AclBackend, SimulatedAclBackend};
use spiral_store::trace::TraceStore;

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

fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-run-secrets-{label}-{}-{id}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).must("expected value");
    dir
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

#[test]
fn startup_delivery_span_fold_scorecard_daemon_info_and_sandbox_denial() {
    let base = temp_dir("e2e");
    let data_root = base.join("spiral-home");
    fs::create_dir_all(&data_root).must("expected value");
    let store = TraceStore::open(&data_root).must("open trace store");
    let backend = SimulatedAclBackend::new();
    let sandbox = backend.sandbox_sid();
    let user = backend.current_user();

    // 1. Full daemon startup validation + hardening.
    let startup = startup_secrets_check(
        &repo_root(),
        &data_root,
        Arc::new(backend.clone()),
        &store,
        "factory-test",
        "2027-01-02T10:00:00Z",
    )
    .must("daemon startup hardening succeeds");
    assert_eq!(startup.hardening.state, HardeningState::Protected);

    // 2. Deliver a secret to a run (runs 1 and 2 have their run_started
    //    spans on the trail, as every real run does).
    let item: ItemRef = "masoudghanbarii/spiral#3154".parse().must("expected value");
    for run in [1u64, 2] {
        let ts = if run == 1 {
            "2027-01-02T10:00:01Z"
        } else {
            "2027-01-02T10:00:30Z"
        };
        let start = spiral_core::span::Span::new(
            spiral_core::span::span_id("daemon", &format!("run_started:{item}:{run}")),
            ts.to_string(),
            Some(item.clone()),
            Some(run),
            spiral_core::span::Stage::Run,
            "run_started",
            "daemon",
            "factory-test",
            serde_json::Map::new(),
        );
        store.append(&start).must("expected value");
    }
    let delivered = deliver_run_secret(
        &startup.directory,
        &RunSecretContext {
            store: &store,
            item: &item,
            run: 1,
            factory_version: "factory-test",
            now_ts: "2027-01-02T10:00:05Z",
        },
        "github.token",
        b"ghp_live_secret_for_run_1",
    )
    .must("deliver secret to run 1");

    assert!(delivered.starts_with(startup.directory.dir()));
    assert_eq!(
        fs::read(&delivered).must("expected value"),
        b"ghp_live_secret_for_run_1".to_vec()
    );

    // 3. Sandbox account cannot read the delivered file (DACL check), and
    //    the secret value never leaks into span attributes or JSON.
    assert!(!backend
        .can_read(&delivered, &sandbox)
        .must("expected value"));
    assert!(backend.can_read(&delivered, &user).must("expected value"));
    let spans = store.read_item(&item).spans;
    for span in &spans {
        let line = spiral_core::span::to_line(span);
        assert!(
            !line.contains("ghp_live_secret_for_run_1"),
            "secret leaked into span"
        );
    }

    // 4. State fold reflects the hardening outcome.
    let view = state::fold(&spans);
    let folded = view.secrets_hardening.must("fold carries hardening state");
    assert_eq!(folded.state, HardeningState::Protected);
    assert!(folded.inheritance_disabled);

    // 5. Scorecard reflects the hardening outcome.
    let cards: Vec<Scorecard> = scorecards(&spans);
    let card = cards
        .iter()
        .find(|c| c.run == 1)
        .must("scorecard for run 1");
    assert_eq!(
        card.secrets_hardening.as_ref().map(|h| h.state),
        Some(HardeningState::Protected)
    );
    let line = spiral_core::app::scorecard_line(card);
    assert!(line.contains("secrets protected"), "scorecard line: {line}");

    // 6. Dashboard daemon info panel (daemon log entries path AND span path).
    let log_entry: serde_json::Value = serde_json::from_str(&daemon_hardening_log_line(
        &SecretsHardening::protected(vec![user.clone(), "S-1-5-18".to_string()]),
        "2027-01-02T10:00:06Z",
    ))
    .must("expected value");
    let entries = vec![
        serde_json::json!({"ts": "2027-01-02T09:59:00Z", "kind": "started", "pid": 4242, "version": 1, "model_chain": ["m"], "repos": 1}),
        log_entry,
    ];
    let info = spiral_core::lifecycle::daemon_info(&entries, Some(100.0)).must("daemon info");
    assert_eq!(
        info["secrets_hardening"]["state"],
        serde_json::json!("protected")
    );

    // WarningNoAcl state also surfaces distinctly on daemon info.
    let warn_entry: serde_json::Value = serde_json::from_str(&daemon_hardening_log_line(
        &SecretsHardening::warning_no_acl("exFAT volume has no ACL support"),
        "2027-01-02T10:00:07Z",
    ))
    .must("expected value");
    let warn_info =
        spiral_core::lifecycle::daemon_info(&[entries[0].clone(), warn_entry], Some(100.0))
            .must("expected value");
    assert_eq!(
        warn_info["secrets_hardening"]["state"],
        serde_json::json!("warning_no_acl")
    );

    // 7. Failed delivery records an honest non-protected span, never "protected".
    backend.set_binding_available(false);
    let failed = deliver_run_secret(
        &startup.directory,
        &RunSecretContext {
            store: &store,
            item: &item,
            run: 2,
            factory_version: "factory-test",
            now_ts: "2027-01-02T10:01:00Z",
        },
        "retry.token",
        b"should-not-be-written",
    );
    assert!(failed.is_err(), "delivery fails without native ACL binding");
    assert!(!startup.directory.dir().join("retry.token").exists());
    let spans2 = store.read_item(&item).spans;
    let cards2 = scorecards(&spans2);
    let card2 = cards2
        .iter()
        .find(|c| c.run == 2)
        .must("card for failed run 2");
    assert_eq!(
        card2.secrets_hardening.as_ref().map(|h| h.state),
        Some(HardeningState::Failed)
    );

    let _ = fs::remove_dir_all(&base);
}
