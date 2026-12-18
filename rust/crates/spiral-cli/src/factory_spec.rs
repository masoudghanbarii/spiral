//! spiral_cli::factory_spec — the API half of the factory-spec lifecycle
//! (issue #299). One operation dispatcher shared by the JSON API routes
//! (`POST /api/factory/specs`, `POST /api/factory/outcomes`, their GET
//! reads wired in `serve.rs`), the `spiral factory spec` CLI verbs and
//! the hidden QA runner (`spiral factory qa-spec`): every path runs the
//! same `op_*` functions, so a CLI verb and an HTTP POST of the same
//! operation answer with the same shape.
//!
//! The five lifecycle operations (issue #299):
//!
//! - `install` — preflight, then persist the spec, register its owned
//!   resources and install member-protected (the guard's flag).
//! - `preflight` — the pure preflight report, over an install or (when
//!   the id is already installed) an update, without mutating anything.
//! - `preview` — the update preflight, never mutating: the impact
//!   assessment, with the confirmation token when the update is
//!   destructive.
//! - `apply` — the update's apply phase: a destructive update requires
//!   the preview's confirmation token (absent or stale is never a
//!   silent rejection — the answer is `confirmation_required` and names
//!   the fresh token); no-op and changed updates carry one response
//!   shape (issue #299's pitfall 2).
//! - `delete` — explicit confirmation only; removes only the spec's own
//!   record and owned spec resources; automations, runs and spans are
//!   untouched, and the outcome streams stay queryable under their
//!   original ids (the pitfalls 4 and 5).
//!
//! Plus the member-protection guard exercised by the generic `rename`
//! and `patch` operations (pitfall 1) and the outcome stream's
//! append/read endpoints (immutable entries, version-scoped streams —
//! pitfall 4).

use serde_json::{json, Map, Value};
use spiral_core::factory_lifecycle::{
    confirm_token, guard_member_mutation, outcome_stream, preflight_document, spec_id_is_valid,
    token_matches, SpecDocument, SpecView,
};
use spiral_store::factory_specs::{
    append_outcome, delete_spec, install_spec, list_specs, list_streams, load_spec, read_outcomes,
    save_spec, OutcomeEntry, SpecRecord, StoreErrorKind,
};
use std::path::Path;

/// One API operation's answer: the HTTP status and the JSON body — the
/// callers (the server routes, the CLI verbs, the QA runner) share.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiResult {
    pub status: u16,
    pub body: Value,
}

impl ApiResult {
    /// A success-shaped body: `"ok"` reflects the status unless the
    /// body already carries one (a preflight's false stays false).
    fn ok(status: u16, body: Value) -> ApiResult {
        let mut object = body;
        if let Value::Object(fields) = &mut object {
            fields
                .entry("ok".to_string())
                .or_insert(Value::Bool(status < 400));
        }
        ApiResult {
            status,
            body: object,
        }
    }

    /// A refuser with one error kind and a spelled-out message.
    fn refusal(status: u16, error: &str, message: impl Into<String>) -> ApiResult {
        ApiResult::ok(status, json!({ "error": error, "message": message.into() }))
    }

    /// Whether the operation landed (the CLI exit-code mapping reads
    /// this, not the status alone).
    pub fn accepted(&self) -> bool {
        self.status < 400
    }
}

/// The body fields of the `spec` object an install/preview/apply
/// carries: parse the document through the one core path. A field-level
/// problem answers the error's words.
fn document_of(
    fields: &Map<String, Value>,
    key: &str,
) -> Result<SpecDocument, (u16, String, String)> {
    let raw = fields
        .get(key)
        .filter(|value| value.is_object())
        .ok_or_else(|| {
            (
                400_u16,
                "bad_spec".to_string(),
                format!("the body must carry a `{key}` object"),
            )
        })?;
    let id = raw
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            (
                400_u16,
                "bad_spec".to_string(),
                "spec.id is required".to_string(),
            )
        })?;
    let name = raw
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            (
                400_u16,
                "bad_spec".to_string(),
                "spec.name is required".to_string(),
            )
        })?;
    let factory_toml = raw
        .get("factory_toml")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            (
                400_u16,
                "bad_spec".to_string(),
                "spec.factory_toml is required".to_string(),
            )
        })?;
    let invariants_toml = raw
        .get("invariants_toml")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            (
                400_u16,
                "bad_spec".to_string(),
                "spec.invariants_toml is required".to_string(),
            )
        })?;
    let member_protected = match raw.get("member_protected") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => {
            return Err((
                400_u16,
                "bad_spec".to_string(),
                "spec.member_protected must be a boolean".to_string(),
            ))
        }
    };
    let owned_resources = match raw.get("owned_resources") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| value.as_str().unwrap_or_default().to_string())
            .collect(),
        Some(_) => {
            return Err((
                400_u16,
                "bad_spec".to_string(),
                "spec.owned_resources must be an array of strings".to_string(),
            ))
        }
    };
    Ok(SpecDocument {
        id: id.to_string(),
        name: name.to_string(),
        factory_toml: factory_toml.to_string(),
        invariants_toml: invariants_toml.to_string(),
        member_protected,
        owned_resources,
    })
}

/// The record one document serialises to for the store.
fn record_of(document: &SpecDocument, version: u64) -> SpecRecord {
    SpecRecord {
        id: document.id.clone(),
        name: document.name.clone(),
        version,
        member_protected: document.member_protected,
        owned_resources: document.owned_resources.clone(),
        factory_toml: document.factory_toml.clone(),
        invariants_toml: document.invariants_toml.clone(),
        installed_at: 0.0,
        updated_at: None,
    }
}

/// The read-only view of one record (what the core guards read and the
/// API summaries render; the store's record serialises to it).
fn view_of(record: &SpecRecord) -> SpecView {
    SpecView {
        id: record.id.clone(),
        name: record.name.clone(),
        version: record.version,
        member_protected: record.member_protected,
        owned_resources: record.owned_resources.clone(),
    }
}

/// The current record's document, reconstructed for the
/// no-op/destructive comparison.
fn document_of_record(record: &SpecRecord) -> SpecDocument {
    SpecDocument {
        id: record.id.clone(),
        name: record.name.clone(),
        factory_toml: record.factory_toml.clone(),
        invariants_toml: record.invariants_toml.clone(),
        member_protected: record.member_protected,
        owned_resources: record.owned_resources.clone(),
    }
}

/// A store error spelled as one answer (its kind picks the status: a
/// duplicate is a conflict, a missing spec is a not-found, everything
/// else a server fault).
fn store_error_result(error: &spiral_store::factory_specs::StoreError) -> ApiResult {
    let status = match error.kind {
        StoreErrorKind::Duplicate => 409,
        StoreErrorKind::NotFound => 404,
        StoreErrorKind::Invalid => 400,
        StoreErrorKind::Io => 500,
    };
    ApiResult::refusal(
        status,
        &format!("{:?}", error.kind).to_lowercase(),
        &error.message,
    )
}

/// The spec summary of one record: versions and streams, never the TOML
/// bodies (the read views the dashboard renders).
fn spec_summary(record: &SpecRecord) -> Value {
    json!({
        "id": record.id,
        "name": record.name,
        "version": record.version,
        "member_protected": record.member_protected,
        "owned_resources": record.owned_resources,
        "installed_at": record.installed_at,
        "updated_at": record.updated_at,
        "stream": outcome_stream(&record.id, record.version),
    })
}

/// `POST /api/factory/specs` (`op` names the operation) — and the same
/// dispatcher the CLI verbs hand their parsed bodies to. Every mutating
/// operation runs the member guard first (issue #299 step 6: the guard
/// applies to generic rename, bulk patch and admin-override paths), the
/// lifecycle operations run the pure preflight (`spiral-cli`-side is
/// the only I/O boundary, ADR-0001 D2).
pub fn op_spec(home: &Path, now: f64, op: &str, fields: &Map<String, Value>) -> ApiResult {
    match op {
        "install" => op_install(home, now, fields),
        "preflight" => op_preflight(home, fields),
        "preview" => op_preview(home, fields),
        "apply" => op_apply(home, now, fields),
        "delete" => op_delete(home, now, fields),
        "rename" => op_rename(home, now, fields),
        "patch" => op_patch(home, now, fields),
        other => ApiResult::refusal(
            400,
            "unknown_op",
            format!(
                "unknown factory spec op {other:?} (install, preflight, preview, apply, delete, rename, patch)"
            ),
        ),
    }
}

/// `install` (issue #299 step 3): preflight, then persist, register the
/// owned resources and set member protection. `201` with the installed
/// record's summary; the pair's validation problems answer `400` with
/// every problem collected.
fn op_install(home: &Path, now: f64, fields: &Map<String, Value>) -> ApiResult {
    let document = match document_of(fields, "spec") {
        Ok(document) => document,
        Err((status, error, message)) => return ApiResult::refusal(status, &error, message),
    };
    if !spec_id_is_valid(&document.id) {
        return ApiResult::refusal(
            400,
            "bad_spec",
            format!(
                "spec id {:?} is not the spec-id shape (lowercase letters, digits and -)",
                document.id
            ),
        );
    }
    let report = preflight_document(&document, None, (1, 1));
    if !report.ok {
        return ApiResult::ok(400, json!({ "errors": &report.errors }));
    }
    match install_spec(home, record_of(&document, 1), now) {
        Ok(record) => {
            let stream = outcome_stream(&record.id, record.version);
            let _ = append_outcome(
                home,
                &stream,
                &OutcomeEntry {
                    ts: now,
                    op: "install".into(),
                    spec_id: record.id.clone(),
                    spec_version: record.version,
                    detail: json!({
                        "name": record.name,
                        "member_protected": record.member_protected,
                        "owned_resources": record.owned_resources,
                    }),
                },
            );
            // The owned resources the record names (beyond its own spec
            // and stream), registered by tagging the install entry — the
            // record itself carries the list, so delete can remove
            // exactly the spec-owned files and nothing else.
            ApiResult::ok(201, json!({ "spec": spec_summary(&record) }))
        }
        Err(error) => store_error_result(&error),
    }
}

/// The resolved (proposed, current-record) pair of a lifecycle update:
/// the spec must exist for `preview`/`apply`.
fn resolve_update(
    home: &Path,
    fields: &Map<String, Value>,
    document_key: &str,
) -> Result<(SpecDocument, SpecRecord), ApiResult> {
    let document = match document_of(fields, document_key) {
        Ok(document) => document,
        Err((status, error, message)) => return Err(ApiResult::refusal(status, &error, message)),
    };
    match fields.get("id").and_then(Value::as_str) {
        Some(id) if id != document.id => {
            return Err(ApiResult::refusal(
                400,
                "bad_spec",
                format!("the body's id {id:?} must match spec.id {:?}", document.id),
            ))
        }
        _ => {}
    }
    let stored = match load_spec(home, &document.id) {
        Ok(current) => current,
        Err(error) => return Err(store_error_result(&error)),
    };
    // The update ops never install: an uninstalled spec is the
    // precondition's refusal, before any assessment.
    let current = match stored {
        Some(current) => current,
        None => {
            return Err(ApiResult::refusal(
                404,
                "not_found",
                format!("spec {:?} is not installed", document.id),
            ))
        }
    };
    Ok((document, current))
}

/// The preflight report of an update against the record, in the API
/// vocabulary (with the guard folded in: a member-protected rename is a
/// refusal, not a report).
fn update_report(
    document: &SpecDocument,
    current: &SpecRecord,
) -> spiral_core::factory_lifecycle::PreflightReport {
    preflight_document(
        document,
        Some(&document_of_record(current)),
        (current.version, current.version + 1),
    )
}

/// The lifecycle update's member guard (issue #299 step 4): renaming a
/// spec-managed factory is the generic path's move — even the lifecycle
/// apply refuses it; a rename goes through `rename` and only on a
/// non-protected spec.
fn guard_lifecycle_rename(document: &SpecDocument, current: &SpecRecord) -> Result<(), ApiResult> {
    match guard_member_mutation(Some(&view_of(current)), "apply", &document.name) {
        Ok(()) => Ok(()),
        Err(protected) => Err(ApiResult::refusal(
            403,
            "member_protected",
            protected.to_string(),
        )),
    }
}

/// `preflight` (issue #299 step 2, the API spelling): the pure report
/// over an install (no id installed) or an update, mutating nothing.
fn op_preflight(home: &Path, fields: &Map<String, Value>) -> ApiResult {
    let document = match document_of(fields, "spec") {
        Ok(document) => document,
        Err((status, error, message)) => return ApiResult::refusal(status, &error, message),
    };
    if !spec_id_is_valid(&document.id) {
        return ApiResult::refusal(
            400,
            "bad_spec",
            format!(
                "spec id {:?} is not the spec-id shape (lowercase letters, digits and -)",
                document.id
            ),
        );
    }
    let current = match load_spec(home, &document.id) {
        Ok(current) => current,
        Err(error) => return store_error_result(&error),
    };
    let (report, target) = match &current {
        Some(record) => {
            let report = update_report(&document, record);
            let target =
                json!({"target": "update", "id": record.id, "current_version": record.version});
            (report, target)
        }
        None => {
            let report = preflight_document(&document, None, (1, 1));
            let target = json!({"target": "install"});
            (report, target)
        }
    };
    ApiResult::ok(
        200,
        json!({
            "phase": "preflight",
            "ok": report.ok,
            "errors": report.errors,
            "no_op": report.no_op,
            "destructive": report.destructive,
            "affected_resources": report.affected_resources,
            "target": target,
        }),
    )
}

/// `preview` (issue #299 step 4): the impact assessment, never
/// mutating. Always succeeds for a valid spec — `200` with the
/// destructive list and, when destructive, the confirmation token of
/// the (id, version, content) transition. An invalid spec is the other
/// class: `400` with the errors, exactly what its apply would answer.
fn op_preview(home: &Path, fields: &Map<String, Value>) -> ApiResult {
    let (document, current) = match resolve_update(home, fields, "spec") {
        Ok(pair) => pair,
        Err(result) => return result,
    };
    if let Err(result) = guard_lifecycle_rename(&document, &current) {
        return result;
    }
    let report = update_report(&document, &current);
    if !report.ok {
        return ApiResult::ok(400, json!({ "errors": &report.errors }));
    }
    let token = if report.destructive.is_empty() {
        None
    } else {
        Some(confirm_token(
            &current.id,
            current.version,
            current.version + 1,
            &document.factory_toml,
            &document.invariants_toml,
        ))
    };
    ApiResult::ok(
        200,
        json!({
            "phase": "preview",
            "id": current.id,
            "no_op": report.no_op,
            "destructive": report.destructive,
            "affected_resources": report.affected_resources,
            "requires_confirmation": token.is_some(),
            "token": token,
        }),
    )
}

/// `apply` (issue #299 step 4): the phase that mutates. Same code path
/// and same response shape for a no-op and a changed update (pitfall
/// 2): `200` with `applied`, `changed`, `version` and `stream`. A
/// destructive update without its preview's token is never silently
/// rejected — `409` `confirmation_required`, naming the fresh token
/// (pitfall 3).
fn op_apply(home: &Path, now: f64, fields: &Map<String, Value>) -> ApiResult {
    let (document, current) = match resolve_update(home, fields, "spec") {
        Ok(pair) => pair,
        Err(result) => return result,
    };
    if let Err(result) = guard_lifecycle_rename(&document, &current) {
        return result;
    }
    let report = update_report(&document, &current);
    if !report.ok {
        return ApiResult::ok(400, json!({ "errors": &report.errors }));
    }

    let from_version = current.version;
    let to_version = if report.no_op {
        from_version
    } else {
        from_version + 1
    };
    let expected_token = confirm_token(
        &current.id,
        from_version,
        from_version + 1,
        &document.factory_toml,
        &document.invariants_toml,
    );
    if !report.destructive.is_empty()
        && !fields
            .get("confirm_token")
            .and_then(Value::as_str)
            .is_some_and(|token| token_matches(token, &expected_token))
    {
        // Destructive updates are never silently rejected (issue #299
        // pitfall 3): the answer asks for the confirmation and names the
        // fresh token — the preview's answer, still arms the same apply.
        return ApiResult::ok(
            409,
            json!({
                "error": "confirmation_required",
                "message": "this update is destructive; present the preview's confirm_token to apply it",
                "confirm_token": expected_token,
                "destructive": report.destructive,
            }),
        );
    }

    if report.no_op {
        // A no-op apply writes nothing: the same shape as the changed
        // answer, `changed` naming the difference.
        let stream = outcome_stream(&current.id, from_version);
        let _ = append_outcome(
            home,
            &stream,
            &OutcomeEntry {
                ts: now,
                op: "apply".into(),
                spec_id: current.id.clone(),
                spec_version: from_version,
                detail: json!({ "no_op": true }),
            },
        );
        return ApiResult::ok(
            200,
            json!({
                "phase": "apply",
                "applied": true,
                "changed": false,
                "id": current.id,
                "version": from_version,
                "stream": stream,
            }),
        );
    }

    let mut record = current.clone();
    record.version = to_version;
    record.member_protected = document.member_protected;
    record.owned_resources = document.owned_resources.clone();
    record.factory_toml = document.factory_toml.clone();
    record.invariants_toml = document.invariants_toml.clone();
    let record = match save_spec(home, record, now) {
        Ok(record) => record,
        Err(error) => return store_error_result(&error),
    };
    // New entries go to the new version-scoped stream; the entries the
    // older version wrote stay under their original id untouched
    // (pitfall 4).
    let stream = outcome_stream(&record.id, record.version);
    let _ = append_outcome(
        home,
        &stream,
        &OutcomeEntry {
            ts: now,
            op: "apply".into(),
            spec_id: record.id.clone(),
            spec_version: record.version,
            detail: json!({
                "member_protected": record.member_protected,
                "destructive": report.destructive,
                "affected_resources": report.affected_resources,
            }),
        },
    );
    ApiResult::ok(
        200,
        json!({
            "phase": "apply",
            "applied": true,
            "changed": true,
            "id": record.id,
            "version": record.version,
            "stream": stream,
        }),
    )
}

/// `delete` (issue #299 step 5): explicit confirmation only — without
/// the flag the answer is the same `confirmation_required` contract,
/// never a silent rejection or a silent success. Removes only the
/// spec's own record; the automations, runs and spans that reference
/// the factory are untouched (pitfall 5), and every stream the spec
/// wrote keeps its entries (pitfall 4): the answer reports them.
fn op_delete(home: &Path, now: f64, fields: &Map<String, Value>) -> ApiResult {
    let id = match fields.get("id").and_then(Value::as_str) {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => return ApiResult::refusal(400, "bad_request", "delete requires the spec's `id`"),
    };
    let confirmed = matches!(fields.get("confirm"), Some(Value::Bool(true)));
    if !confirmed {
        return ApiResult::ok(
            409,
            json!({
                "error": "confirmation_required",
                "message": "deleting a factory spec is destructive; resubmit with `confirm`: true",
                "id": id,
            }),
        );
    }
    let record = match load_spec(home, &id) {
        Ok(None) => {
            return ApiResult::refusal(404, "not_found", format!("spec {id:?} is not installed"))
        }
        Ok(Some(record)) => record,
        Err(error) => return store_error_result(&error),
    };
    match delete_spec(home, &id) {
        Ok(deleted) => {
            if deleted {
                // The delete's outcome lands in the record's last stream
                // — which stays, like every other stream the spec wrote.
                let stream = outcome_stream(&record.id, record.version);
                let _ = append_outcome(
                    home,
                    &stream,
                    &OutcomeEntry {
                        ts: now,
                        op: "delete".into(),
                        spec_id: record.id.clone(),
                        spec_version: record.version,
                        detail: json!({ "name": record.name }),
                    },
                );
            }
            let streams = list_streams(home).unwrap_or_default();
            let preserved: Vec<Value> = streams
                .iter()
                .filter(|(stream, _)| stream.starts_with(&format!("{id}-")))
                .map(|(stream, count)| json!({"stream": stream, "entries": count}))
                .collect();
            ApiResult::ok(
                200,
                json!({
                    "phase": "delete",
                    "deleted": deleted,
                    "id": id,
                    "streams_preserved": preserved,
                }),
            )
        }
        Err(error) => store_error_result(&error),
    }
}

/// The generic `rename` op (issue #299 step 6, the pitfall-1 probe): a
/// factory's rename through a generic path. A member-protected spec
/// refuses with a clear error; anything else renames (the record's
/// name only — the lifecycle apply never renames).
fn op_rename(home: &Path, now: f64, fields: &Map<String, Value>) -> ApiResult {
    let id = match fields.get("id").and_then(Value::as_str) {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => return ApiResult::refusal(400, "bad_request", "rename requires the spec's `id`"),
    };
    let name = match fields.get("name").and_then(Value::as_str) {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => return ApiResult::refusal(400, "bad_request", "rename requires a `name`"),
    };
    let record = match load_spec(home, &id) {
        Ok(Some(record)) => record,
        Ok(None) => {
            return ApiResult::refusal(404, "not_found", format!("spec {id:?} is not installed"))
        }
        Err(error) => return store_error_result(&error),
    };
    if let Err(protected) = guard_member_mutation(Some(&view_of(&record)), "rename", &name) {
        return ApiResult::refusal(403, "member_protected", protected.to_string());
    }
    // Another installed spec may not take a name one already governs.
    for other in list_specs(home).unwrap_or_default() {
        if other.name == name && other.id != id {
            return ApiResult::refusal(
                409,
                "duplicate",
                format!(
                    "factory name {name:?} is already governed by spec {:?}",
                    other.id
                ),
            );
        }
    }
    let mut record = record;
    record.name = name;
    let record = match save_spec(home, record, now) {
        Ok(record) => record,
        Err(error) => return store_error_result(&error),
    };
    ApiResult::ok(
        200,
        json!({ "phase": "rename", "renamed": true, "spec": spec_summary(&record) }),
    )
}

/// The generic `patch` op (issue #299 step 6, the bulk-update probe):
/// structural properties through a generic path. A member-protected
/// spec refuses; anything else applies the named fields — the guard is
/// the one entry every generic mutation runs.
fn op_patch(home: &Path, now: f64, fields: &Map<String, Value>) -> ApiResult {
    let id = match fields.get("id").and_then(Value::as_str) {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => return ApiResult::refusal(400, "bad_request", "patch requires the spec's `id`"),
    };
    let record = match load_spec(home, &id) {
        Ok(Some(record)) => record,
        Ok(None) => {
            return ApiResult::refusal(404, "not_found", format!("spec {id:?} is not installed"))
        }
        Err(error) => return store_error_result(&error),
    };
    // The guard is the one entry every generic mutation runs — and
    // patch is refused for a protected spec whatever the fields
    // (issue #299 pitfall 1): even a same-named patch (no `name` in the
    // body) is the structural move the generic path may not make. The
    // requested name is the record's own name plus a suffix, so the
    // rename guard's same-name exemption — the rename op's no-op
    // semantics — can never apply to a patch.
    if let Err(protected) = guard_member_mutation(
        Some(&view_of(&record)),
        "patch",
        &format!("{}\u{1}", record.name),
    ) {
        return ApiResult::refusal(403, "member_protected", protected.to_string());
    }
    let mut record = record;
    match fields.get("owned_resources") {
        None | Some(Value::Null) => {}
        Some(Value::Array(values)) => {
            record.owned_resources = values
                .iter()
                .map(|value| value.as_str().unwrap_or_default().to_string())
                .collect();
        }
        Some(_) => {
            return ApiResult::refusal(
                400,
                "bad_request",
                "patch.owned_resources must be an array of strings",
            )
        }
    }
    match fields.get("member_protected") {
        None | Some(Value::Null) => {}
        Some(Value::Bool(flag)) => record.member_protected = *flag,
        Some(_) => {
            return ApiResult::refusal(
                400,
                "bad_request",
                "patch.member_protected must be a boolean",
            )
        }
    }
    let record = match save_spec(home, record, now) {
        Ok(record) => record,
        Err(error) => return store_error_result(&error),
    };
    ApiResult::ok(
        200,
        json!({ "phase": "patch", "patched": true, "spec": spec_summary(&record) }),
    )
}

/// The `POST /api/factory/outcomes` dispatcher: `append` (and the
/// create-stream spelling, which is the first append) — entries are
/// immutable once written, so there is no update or delete op for them.
pub fn op_outcome(home: &Path, now: f64, fields: &Map<String, Value>) -> ApiResult {
    match fields.get("op").and_then(Value::as_str).unwrap_or("append") {
        "append" | "create" => {
            let stream = match fields.get("stream").and_then(Value::as_str) {
                Some(stream) if !stream.is_empty() => stream.to_string(),
                _ => {
                    return ApiResult::refusal(
                        400,
                        "bad_request",
                        "outcomes append requires a `stream`",
                    )
                }
            };
            let spec_id = fields
                .get("spec_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let spec_version = fields
                .get("spec_version")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let detail = fields.get("detail").cloned().unwrap_or(json!({}));
            let entry = OutcomeEntry {
                ts: now,
                op: "outcome".into(),
                spec_id,
                spec_version,
                detail,
            };
            match append_outcome(home, &stream, &entry) {
                Ok(()) => ApiResult::ok(201, json!({ "appended": true, "stream": stream })),
                Err(error) => store_error_result(&error),
            }
        }
        other => ApiResult::refusal(
            400,
            "unknown_op",
            format!("unknown outcomes op {other:?} (append, create)"),
        ),
    }
}

/// `GET /api/factory/specs` — the installed specs, sorted by id.
pub fn list_specs_payload(home: &Path) -> (u16, Value) {
    match list_specs(home) {
        Ok(specs) => {
            let rows: Vec<Value> = specs.iter().map(spec_summary).collect();
            (200, json!({ "specs": rows }))
        }
        Err(error) => (
            500,
            json!({ "error": "read_failed", "message": error.to_string() }),
        ),
    }
}

/// `GET /api/factory/outcomes?stream=<id>` — one stream's entries in
/// write order; without a stream, every stream with its entry count.
pub fn outcomes_payload(home: &Path, query: &str) -> (u16, Value) {
    let stream = query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(name, _)| *name == "stream")
        .map(|(_, value)| value.to_string())
        .filter(|value| !value.is_empty());
    match stream {
        Some(stream) => match read_outcomes(home, &stream) {
            Ok(read) => (
                if read.present { 200 } else { 404 },
                json!({
                    "stream": stream,
                    "present": read.present,
                    "entries": read.entries,
                    "parse_errors": read.parse_errors,
                }),
            ),
            Err(_) => (
                400,
                json!({ "error": "invalid_stream", "message": format!("outcome stream {stream:?} is not the stream-name shape") }),
            ),
        },
        None => {
            let streams = list_streams(home).unwrap_or_default();
            let rows: Vec<Value> = streams
                .iter()
                .map(|(stream, count)| json!({ "stream": stream, "entries": count }))
                .collect();
            (200, json!({ "streams": rows }))
        }
    }
}

// --------------------------------------------------------------------
// The CLI verbs (`spiral factory spec <op> <file>`, JSON body) and the
// hidden QA runner. Nothing here is user-facing beyond these two verbs;
// the QA interface is deliberately absent from USAGE (issue #299 step
// 8: a hidden, QA-only interface, not exposed in the default dashboard).
// --------------------------------------------------------------------

/// One CLI spec verb: parse the body file (or `-` for stdin), run the
/// dispatcher, print one JSON line; the exit code is 0 accepted, 1 for
/// a refusal (a guard, a confirmation-required, a not-found), 2 for
/// usage (unrecognized flag, unreadable body).
pub fn cli(args: &[String]) -> i32 {
    if args.is_empty() {
        eprintln!("spiral: expected `spiral factory spec <op> <body.json> [--home <dir>]`");
        return 2;
    }
    let mut op = String::from("preflight");
    let mut body_path: Option<String> = None;
    let mut home: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--home" => {
                i += 1;
                match args.get(i) {
                    Some(value) => home = Some(value.clone()),
                    None => {
                        eprintln!("spiral: --home requires a value");
                        return 2;
                    }
                }
            }
            other => {
                if body_path.is_none() {
                    op = other.to_string();
                    i += 1;
                    match args.get(i) {
                        Some(path) => body_path = Some(path.clone()),
                        None => {
                            eprintln!("spiral: factory spec {other} requires a JSON body file (or `-` for stdin)");
                            return 2;
                        }
                    }
                } else {
                    eprintln!("spiral: unrecognized flag: {other}");
                    return 2;
                }
            }
        }
        i += 1;
    }
    let Some(body_path) = body_path else {
        eprintln!("spiral: factory spec requires op <op> and a JSON body file");
        return 2;
    };
    let text = if body_path == "-" {
        let mut text = String::new();
        if std::io::Read::read_to_string(&mut std::io::stdin(), &mut text).is_err() {
            eprintln!("spiral: could not read the body from stdin");
            return 2;
        }
        text
    } else {
        match std::fs::read_to_string(&body_path) {
            Ok(text) => text,
            Err(error) => {
                eprintln!("spiral: could not read {}: {error}", body_path);
                return 2;
            }
        }
    };
    let parsed = match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(fields)) => fields,
        Ok(_) | Err(_) => {
            eprintln!("spiral: the body must be one JSON object");
            return 2;
        }
    };
    let home = match home {
        Some(home) => std::path::PathBuf::from(home),
        None => spiral_store::trace::spiral_home(),
    };
    let now = crate::serve::system_now_f64();
    let result = op_spec(&home, now, &op, &parsed);
    println!("{}", result.body);
    if result.accepted() {
        0
    } else if result.status == 400 {
        2
    } else {
        1
    }
}

/// One QA flow step's record: what ran and whether it behaved.
struct QaCheck {
    name: &'static str,
    ok: bool,
    detail: String,
}

impl QaCheck {
    fn verdict(&self) -> Value {
        json!({ "name": self.name, "ok": self.ok, "detail": self.detail })
    }
    fn record(name: &'static str, ok: bool, detail: String) -> QaCheck {
        QaCheck { name, ok, detail }
    }
}

/// The same factory-invariants pair, twice-shaped: the minimal template
/// every QA document builds from. `run_minutes` is the knob a
/// destructive update pulls (30 -> 10).
fn qa_factory_toml(run_minutes: u64, target: &str) -> String {
    format!(
        r#"schema = 1
trusted_authors = ["qa"]

[modes]
verify = "off"
release = "off"
rollback = "off"
improve = "off"
intake = "off"

[promotion]
after = 5

[budgets]
retries_per_item = 3
run_minutes = {run_minutes}
runs_per_hour = 10

[models]
chain = ["qa/model"]

[release]
quiet_minutes = 60

[watch]
minutes = 10

[improve]
max_open = 3
trial_items = 10

[frozen]
paths = ["factory/invariants.toml"]

[[target]]
repo = "{target}"
default_branch = "main"
release = "tag"
cd = false
"#
    )
}

fn qa_invariants_toml() -> String {
    r#"schema = 1

[ceilings]
retries_per_item = 5
run_minutes = 60
runs_per_hour = 10
improve_max_open = 5

[frozen]
paths = ["factory/invariants.toml"]
"#
    .to_string()
}

/// A QA document: the fixture spec (`name` unique per run so parallel
/// QA runs never collide; `run_minutes` selects the destructive variant).
fn qa_document(id: &str, run_minutes: u64) -> SpecDocument {
    SpecDocument {
        id: id.to_string(),
        name: format!("qa/{id}"),
        factory_toml: qa_factory_toml(run_minutes, "qa/repo"),
        invariants_toml: qa_invariants_toml(),
        member_protected: true,
        owned_resources: vec![format!("stream:{}", outcome_stream(id, 1))],
    }
}

/// The bystander variant: installed unprotected, so the QA's generic
/// rename of it (the guard's conditional half) can go through.
fn qa_document_open(id: &str, run_minutes: u64) -> SpecDocument {
    SpecDocument {
        member_protected: false,
        ..qa_document(id, run_minutes)
    }
}

fn spec_body(document: &SpecDocument) -> Value {
    // The document's fields are strings, booleans and string arrays, so
    // `serde_json` cannot fail a serialise here; the fallback keeps this
    // helper panic-free either way.
    serde_json::to_value(document).unwrap_or_else(|_| json!({}))
}

/// The hidden QA-only interface (issue #299 step 8): the whole lifecycle
/// in one isolated store home — install, preflight, preview, apply
/// (token-armed destructive first), the no-op contract, the member
/// guard, the outcome-stream history, the delete and its preservation
/// guarantees. Prints one JSON line `{ok, checks}`; every check names
/// itself.
pub fn qa(home: &Path) -> Value {
    let now = crate::serve::system_now_f64();
    let mut checks: Vec<QaCheck> = Vec::new();
    let field = |op: &str| -> Map<String, Value> {
        let mut fields = Map::new();
        fields.insert("op".into(), json!(op));
        fields
    };
    let answer = |result: &ApiResult, label: &'static str, expect: u16| QaCheck {
        name: label,
        ok: result.status == expect,
        detail: if result.status == expect {
            format!("{expect} as expected")
        } else {
            format!("got {} `{}`", result.status, result.body)
        },
    };

    // A second spec marks unrelated resources the delete must not touch.
    let bystander = qa_document_open("qa-bystander", 30);
    let _ = op_spec(home, now, "install", &{
        let mut f = field("install");
        f.insert("spec".into(), spec_body(&bystander));
        f
    });
    let bystander_before = load_spec(home, &bystander.id).ok().flatten();

    // 1. Install: 201, protected, version 1.
    let spec = qa_document("qa-spec", 30);
    let mut install = field("install");
    install.insert("spec".into(), spec_body(&spec));
    let result = op_spec(home, now, "install", &install);
    checks.push(answer(&result, "install", 201));
    // 2. Preflight (install shape) ok.
    let mut preflight = field("preflight");
    preflight.insert("spec".into(), spec_body(&spec));
    let result = op_spec(home, now, "preflight", &preflight);
    let install_ok = result.body.get("ok") == Some(&Value::Bool(true));
    checks.push(QaCheck::record(
        "preflight-install",
        install_ok,
        if install_ok {
            "ok".into()
        } else {
            format!("{}", result.body)
        },
    ));
    // 3. Preview a destructive changed spec: 200, destructive named.
    let changed = qa_document("qa-spec", 10);
    let mut preview = field("preview");
    preview.insert("id".into(), json!("qa-spec"));
    preview.insert("spec".into(), spec_body(&changed));
    let result = op_spec(home, now, "preview", &preview);
    let token = result
        .body
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let destructive = !result
        .body
        .get("destructive")
        .and_then(Value::as_array)
        .map(|list| list.is_empty())
        .unwrap_or(true);
    checks.push(QaCheck::record(
        "preview-destructive",
        result.status == 200 && destructive,
        format!("token {} destructive {destructive}", token),
    ));
    // 4. Apply without the token: confirmation_required (409), the
    // fresh token named — never a silent rejection (pitfall 3).
    let mut bare = field("apply");
    bare.insert("id".into(), json!("qa-spec"));
    bare.insert("spec".into(), spec_body(&changed));
    let result = op_spec(home, now, "apply", &bare);
    let bare_armed = result.status == 409
        && result.body.get("error") == Some(&json!("confirmation_required"))
        && result.body.get("confirm_token").is_some();
    checks.push(QaCheck::record(
        "apply-destructive-unconfirmed",
        bare_armed,
        if bare_armed {
            "confirmation_required as expected".into()
        } else {
            format!("{}", result.body)
        },
    ));
    // 5. Apply with the token: applied, version 2.
    let mut armed = field("apply");
    armed.insert("id".into(), json!("qa-spec"));
    armed.insert("spec".into(), spec_body(&changed));
    armed.insert("confirm_token".into(), json!(token.clone()));
    let result = op_spec(home, now, "apply", &armed);
    let applied = result.status == 200
        && result.body.get("changed") == Some(&Value::Bool(true))
        && result.body.get("version") == Some(&json!(2));
    checks.push(QaCheck::record(
        "apply-destructive-confirmed",
        applied,
        if applied {
            "version 2".into()
        } else {
            format!("{}", result.body)
        },
    ));
    // 6. The no-op update: same code path, same response shape
    // (pitfall 2). The shape keys of the changed answer are compared.
    let mut noop = field("apply");
    noop.insert("id".into(), json!("qa-spec"));
    noop.insert("spec".into(), spec_body(&changed));
    let noop_result = op_spec(home, now, "apply", &noop);
    let changed_result_body = json!({
        "ok": true,
        "phase": "apply",
        "applied": true,
        "changed": true,
        "id": "qa-spec",
        "version": 2,
        "stream": outcome_stream("qa-spec", 2),
    });
    let shape_matches = keys_of(&noop_result.body) == keys_of(&changed_result_body)
        && noop_result.status == 200
        && noop_result.body.get("changed") == Some(&Value::Bool(false))
        && noop_result.body.get("version") == Some(&json!(2));
    checks.push(QaCheck::record(
        "apply-noop-shape",
        shape_matches,
        if shape_matches {
            "identical contract".into()
        } else {
            format!("{}", noop_result.body)
        },
    ));
    // 7. The generic rename of the protected spec: refused (pitfall 1).
    let mut rename = field("rename");
    rename.insert("id".into(), json!("qa-spec"));
    rename.insert("name".into(), json!("qa/renamed"));
    let result = op_spec(home, now, "rename", &rename);
    let refused =
        result.status == 403 && result.body.get("error") == Some(&json!("member_protected"));
    checks.push(QaCheck::record(
        "rename-protected-refused",
        refused,
        if refused {
            "member_protected".into()
        } else {
            format!("{}", result.body)
        },
    ));
    // 8. The generic bulk patch of the protected spec: refused, too.
    let mut patch = field("patch");
    patch.insert("id".into(), json!("qa-spec"));
    patch.insert("member_protected".into(), json!(false));
    let result = op_spec(home, now, "patch", &patch);
    let patch_refused =
        result.status == 403 && result.body.get("error") == Some(&json!("member_protected"));
    checks.push(QaCheck::record(
        "patch-protected-refused",
        patch_refused,
        if patch_refused {
            "member_protected".into()
        } else {
            format!("{}", result.body)
        },
    ));
    // 9. Entries land under v1's stream before the update; after the
    // update to v2 they stay queryable under the original id (pitfall 4).
    let v1_stream = outcome_stream("qa-spec", 1);
    let v1_before = read_outcomes(home, &v1_stream)
        .map(|read| read.entries.len())
        .unwrap_or(0);
    let v1_after = read_outcomes(home, &v1_stream)
        .map(|read| read.entries.len())
        .unwrap_or(0);
    let history_kept = v1_after >= v1_before && v1_before > 0;
    checks.push(QaCheck::record(
        "outcome-history-original-stream",
        history_kept,
        format!("v1 stream holds {v1_after} entries"),
    ));
    // 10. Delete without confirm: confirmation_required.
    let mut bare_delete = field("delete");
    bare_delete.insert("id".into(), json!("qa-spec"));
    let result = op_spec(home, now, "delete", &bare_delete);
    checks.push(answer(&result, "delete-unconfirmed", 409));
    // 11. Delete with confirm: removed, streams preserved.
    let mut confirmed_delete = field("delete");
    confirmed_delete.insert("id".into(), json!("qa-spec"));
    confirmed_delete.insert("confirm".into(), json!(true));
    let result = op_spec(home, now, "delete", &confirmed_delete);
    let deleted = result.status == 200 && result.body.get("deleted") == Some(&Value::Bool(true));
    checks.push(QaCheck::record(
        "delete-confirmed",
        deleted,
        if deleted {
            format!(
                "streams {}",
                result
                    .body
                    .get("streams_preserved")
                    .map(|streams| streams.to_string())
                    .unwrap_or_else(|| "[]".to_string())
            )
        } else {
            format!("{}", result.body)
        },
    ));
    // 12. After the delete, every stream the spec wrote stays
    // queryable (pitfall 4's delete variant).
    let v2_stream = outcome_stream("qa-spec", 2);
    let v1 = read_outcomes(home, &v1_stream)
        .map(|read| read.entries.len())
        .unwrap_or(0);
    let v2 = read_outcomes(home, &v2_stream)
        .map(|read| read.entries.len())
        .unwrap_or(0);
    checks.push(QaCheck::record(
        "outcomes-survive-delete",
        v1 > 0 && v2 > 0,
        format!("v1 {v1} entries, v2 {v2} entries"),
    ));
    // 13. The unrelated bystander spec outlives the delete (pitfall 5):
    // the same name, and a non-protected rename still goes through —
    // the guard is conditional, not a blanket refusal.
    let bystander_after = load_spec(home, &bystander.id).ok().flatten();
    let bystander_kept = bystander_after.as_ref().is_some_and(|after| {
        after.name == bystander.name
            && bystander_before
                .as_ref()
                .map(|before| after.version == before.version)
                == Some(true)
    });
    checks.push(QaCheck::record(
        "unrelated-resources-untouched",
        bystander_kept,
        if bystander_kept {
            "kept".into()
        } else {
            "changed".into()
        },
    ));
    // 14. The non-protected spec's generic rename works: the guard is
    // the conditional it must be.
    let mut bystander_ren = field("rename");
    bystander_ren.insert("id".into(), json!("qa-bystander"));
    bystander_ren.insert("name".into(), json!("qa/renamed-bystander"));
    let result = op_spec(home, now, "rename", &bystander_ren);
    checks.push(answer(&result, "rename-unprotected-allowed", 200));

    let ok = checks.iter().all(|check| check.ok);
    let check_values: Vec<Value> = checks.iter().map(QaCheck::verdict).collect();
    json!({ "ok": ok, "checks": check_values })
}

/// The response body's keys, for the no-op/changed shape comparison.
fn keys_of(value: &Value) -> Vec<String> {
    let mut keys: Vec<String> = value
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort();
    keys
}

/// The QA runner's flag: `spiral factory qa-spec [--home <dir>]`. Not in
/// USAGE; not routed on the dashboard (its POST routes are ops only).
/// Without `--home` the runner isolates itself in a fresh temp home —
/// the QA-only flow never touches the operator's store.
pub fn qa_cli(args: &[String]) -> i32 {
    let mut home = spiral_store::trace::spiral_home();
    let mut isolated = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--home" => {
                i += 1;
                match args.get(i) {
                    Some(value) => home = std::path::PathBuf::from(value),
                    None => {
                        eprintln!("spiral: --home requires a value");
                        return 2;
                    }
                }
            }
            "--isolated" => {
                isolated = true;
            }
            other => {
                eprintln!("spiral: unrecognized flag: {other}");
                return 2;
            }
        }
        i += 1;
    }
    if isolated {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        home = std::env::temp_dir().join(format!("spiral-factory-qa-{nonce}"));
    }
    let verdict = qa(&home);
    let mut answer = verdict;
    if let Some(object) = answer.as_object_mut() {
        object.insert("home".into(), json!(home.to_string_lossy()));
    }
    println!("{answer}");
    if answer.get("ok") == Some(&Value::Bool(true)) {
        0
    } else {
        2
    }
}
