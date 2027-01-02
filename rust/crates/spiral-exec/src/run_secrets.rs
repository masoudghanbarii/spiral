//! spiral_exec::run_secrets — per-run secret delivery from the hardened
//! secrets directory, recorded on the trace (issue #3154).
//!
//! The job runner calls [`deliver_run_secret`] when handing credentials
//! to an isolated run. Delivery happens ONLY inside the hardened
//! `secrets` directory (DACL: current user + `SYSTEM`, inheritance
//! disabled, per-file DACL at creation time), never inside the run's
//! worktree and never via POSIX `chmod`. Every delivery emits a
//! `secrets_hardened` span on the item's trace so the state fold and run
//! scorecards record where the run's secrets came from.
//!
//! Daemon startup calls [`startup_secrets_check`], which runs the
//! factory-loader hardening gate and produces both the trace span (fleet
//! level) and the daemon-log JSON line the dashboard's daemon info panel
//! reads. A missing native ACL binding or failed hardening returns `Err`
//! and aborts startup; no secret file is ever written unprotected.

use spiral_core::secrets::{hardening_span, HardeningState, SecretsHardening};
use spiral_core::span::ItemRef;
use spiral_store::factory_files::{self, LoadError};
use spiral_store::secrets::{AclBackend, SecretsDir, SecretsError};
use spiral_store::trace::TraceStore;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Result of a startup secrets-hardening check: the directory handle
/// (when writable or in warning state) and the recorded state.
pub struct StartupSecrets {
    pub directory: SecretsDir,
    pub hardening: SecretsHardening,
}

/// Run the factory definition validation + secrets startup gate, emit a
/// fleet-level `secrets_hardened` span to `trace`, and return the
/// directory handle plus its hardening state.
///
/// Missing native binding or failed hardening returns `Err(LoadError)`
/// (startup aborts; nothing was written). A FAT/exFAT volume returns
/// `Ok` with `hardening.state == HardeningState::WarningNoAcl` and a
/// `SecretsDir` that refuses all secret writes.
pub fn startup_secrets_check(
    repo_root: &Path,
    data_root: &Path,
    backend: Arc<dyn AclBackend>,
    trace: &TraceStore,
    factory_version: &str,
    now_ts: &str,
) -> Result<StartupSecrets, LoadError> {
    // Validate the factory definition and run the startup hardening gate
    // first. `load_factory_for_daemon` hardens on ACL volumes and aborts
    // on binding/ACL failure; on non-ACL volumes we still open the handle
    // in WarningNoAcl state so the caller can emit the warning span and
    // keep writes refused.
    let (_loaded, hardening) =
        factory_files::load_factory_for_daemon(repo_root, data_root, backend.clone())?;
    let directory = SecretsDir::open_with(data_root, backend).map_err(|e| LoadError {
        errors: vec![format!(
            "secrets directory hardening failed at startup: {e}"
        )],
        kind: factory_files::LoadErrorKind::Unreadable,
    })?;
    let span = hardening_span(None, None, now_ts, factory_version, &hardening);
    trace.append(&span).map_err(|e| LoadError {
        errors: vec![format!("failed to record secrets hardening span: {e}")],
        kind: factory_files::LoadErrorKind::Unreadable,
    })?;
    Ok(StartupSecrets {
        directory,
        hardening,
    })
}

/// Daemon log JSON line for a hardening outcome. The dashboard's
/// `daemon_info` (`lifecycle.rs`) reads `kind == "secrets_hardened"`
/// entries and surfaces `secrets_hardening` in the daemon info panel.
pub fn daemon_hardening_log_line(hardening: &SecretsHardening, now_ts: &str) -> String {
    serde_json::json!({
        "ts": now_ts,
        "kind": spiral_core::secrets::HARDENING_SPAN_KIND,
        "state": hardening.state.as_str(),
        "hardening": hardening,
    })
    .to_string()
}

/// Trace identity of a run receiving a delivered secret.
pub struct RunSecretContext<'a> {
    pub store: &'a TraceStore,
    pub item: &'a ItemRef,
    pub run: u64,
    pub factory_version: &'a str,
    pub now_ts: &'a str,
}

/// Deliver (or re-deliver on retry) one secret file to `ctx.run` from the
/// hardened secrets directory and append a per-run `secrets_hardened`
/// span to `ctx.store`.
///
/// Re-delivery is non-destructive to other delivered files and leaves the
/// file readable by the daemon and protected from sandbox accounts. If
/// hardening or delivery fails, an error is returned and no per-run
/// "protected" span is emitted; a failed/warning span is recorded so the
/// trace never claims protection that does not exist.
pub fn deliver_run_secret(
    secrets: &SecretsDir,
    ctx: &RunSecretContext<'_>,
    name: &str,
    contents: &[u8],
) -> Result<PathBuf, SecretsError> {
    match secrets.deliver_for_run(ctx.run, name, contents) {
        Ok(path) => {
            let hardening = secrets.state();
            let mut span = hardening_span(
                Some(ctx.item.clone()),
                Some(ctx.run),
                ctx.now_ts,
                ctx.factory_version,
                &hardening,
            );
            span.attrs.insert(
                "secret_file".to_string(),
                serde_json::Value::String(name.to_string()),
            );
            span.attrs.insert(
                "secrets_dir".to_string(),
                serde_json::Value::String(secrets.dir().to_string_lossy().into_owned()),
            );
            ctx.store
                .append(&span)
                .map_err(|e| SecretsError::Io(format!("append hardening span: {e}")))?;
            Ok(path)
        }
        Err(err) => {
            // Record the failure state honestly (never `Protected`) so the
            // fold and scorecards reflect what actually happened.
            let failed = match err {
                SecretsError::WritesRefused(HardeningState::WarningNoAcl) => {
                    SecretsHardening::warning_no_acl(err.to_string())
                }
                _ => SecretsHardening::failed(err.to_string()),
            };
            let span = hardening_span(
                Some(ctx.item.clone()),
                Some(ctx.run),
                ctx.now_ts,
                ctx.factory_version,
                &failed,
            );
            let _ = ctx.store.append(&span);
            Err(err)
        }
    }
}
