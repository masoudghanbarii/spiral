//! spiral_cli::credential_api — the provider-credential management routes
//! (issue #294). The desktop app and the dashboard reach the same five
//! operations through the loopback server's JSON API:
//!
//!   GET  /api/credentials              list the metadata rows
//!   GET  /api/credentials/{id}         one credential's metadata
//!   POST /api/credentials              create (seals the secret once)
//!   POST /api/credentials/{id}/rotate  bump the version (seals anew)
//!   POST /api/credentials/{id}/delete  remove the record whole
//!
//! Every response carries metadata only — the id, member, provider,
//! status, timestamps and version — never the plaintext secret, never
//! the sealed bytes, the nonce or the tag. The plaintext travels one
//! way, into the request, and is sealed at rest under the master key
//! ([`spiral_store::credentials::KeySource`], the `SPIRAL_CREDPROXY_KEY`
//! environment variable or the `SPIRAL_CREDPROXY_KEY_FILE` key file —
//! the same derivation the credential proxy uses); it is never echoed
//! back, logged or attributed to anything but the `credential.created`
//! span the append runs after the mutation lands.
//!
//! The lifecycle events are one span each (`credential.created`,
//! `credential.rotated`, `credential.deleted`) into the trace store of
//! the same spiral home — the audit trail the dashboard and the app's
//! fleet view read. A failed span append fails the request (non-2xx)
//! even though the mutation has landed: an unaudited credential write
//! is never reported as a success. A retried create after such a
//! failure duplicates the credential (the store is the truth, the
//! idempotency note in the docs covers the rest).
//!
//! Read-only over the master key: list and get never derive it, so a
//! server with no key configured serves the management UI's reads and
//! refuses the writes with a named error.

use serde_json::{json, Value};
use std::path::PathBuf;

use crate::serve::{send, Options, Request};
use spiral_core::span::{span_id, Span, Stage};
use spiral_store::credentials::{CredentialStore, KeySource};
use spiral_store::trace::TraceStore;

/// Where the master key comes from (issue #294): the environment
/// variable, or — when set — a key file whose bytes are hashed. The
/// names are the credential proxy's own, so one operator setup serves
/// both surfaces.
pub const KEY_VAR: &str = "SPIRAL_CREDPROXY_KEY";
pub const KEY_FILE_VAR: &str = "SPIRAL_CREDPROXY_KEY_FILE";

/// One parsed credential route (issue #294): the dispatch names which
/// operation runs, and for the item-scoped ones, the credential id
/// (percent-decoded like every other route segment).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialRoute {
    /// `GET /api/credentials`.
    List,
    /// `GET /api/credentials/{id}`.
    Get(String),
    /// `POST /api/credentials`.
    Create,
    /// `POST /api/credentials/{id}/rotate`.
    Rotate(String),
    /// `POST /api/credentials/{id}/delete`.
    Delete(String),
}

/// The `{id}` segment between `prefix` and `suffix`, percent-decoded;
/// `None` for anything else (the same shape the serve routes parse).
fn id_segment(path: &str, prefix: &str, suffix: &str) -> Option<String> {
    let encoded = path.strip_prefix(prefix)?.strip_suffix(suffix)?;
    (!encoded.is_empty()).then(|| crate::serve::percent_decode(encoded))
}

/// Which credential route a method+path names, if any. `None` for
/// anything else — the caller answers 404/501 as usual.
pub fn route(method: &str, path: &str) -> Option<CredentialRoute> {
    match (method, path) {
        ("GET", "/api/credentials") => Some(CredentialRoute::List),
        ("POST", "/api/credentials") => Some(CredentialRoute::Create),
        _ => {
            if method == "GET" {
                return Some(CredentialRoute::Get(id_segment(
                    path,
                    "/api/credentials/",
                    "",
                )?));
            }
            if method == "POST" {
                if let Some(id) = id_segment(path, "/api/credentials/", "/rotate") {
                    return Some(CredentialRoute::Rotate(id));
                }
                return Some(CredentialRoute::Delete(id_segment(
                    path,
                    "/api/credentials/",
                    "/delete",
                )?));
            }
            None
        }
    }
}

/// One JSON response. Every handler answers through this closure —
/// the shape the other write routes keep.
fn json(code: u16, value: Value) -> Vec<u8> {
    send(
        code,
        value.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

fn home_of(options: &Options) -> PathBuf {
    crate::serve::resolve_home(options)
}

/// The master key of the request: the env var, or the key file. An
/// unset pair is an error the writes name (the reads never call this).
fn key_source() -> Result<KeySource, Vec<u8>> {
    if let Some(path) = std::env::var_os(KEY_FILE_VAR) {
        if !path.is_empty() {
            return Ok(KeySource::File(path.into()));
        }
    }
    if std::env::var_os(KEY_VAR).is_some() {
        return Ok(KeySource::Environment(KEY_VAR.to_string()));
    }
    Err(json(
        500,
        json!({"ok": false, "error": "master_key",
         "message": "no master key — set SPIRAL_CREDPROXY_KEY or SPIRAL_CREDPROXY_KEY_FILE"}),
    ))
}

/// The store opened at the home's `credproxy/credentials.json`.
fn open_store(options: &Options) -> Result<CredentialStore, Vec<u8>> {
    let path = home_of(options).join("credproxy").join("credentials.json");
    CredentialStore::open(&path).map_err(|e| {
        json(
            500,
            json!({"ok": false, "error": "credential_store", "message": format!("{e}")}),
        )
    })
}

/// The JSON body as an object (`Ok(None)` for an empty body — the
/// delete route sends none); oversize refusals and unparsable bodies
/// are errors before any effect.
fn body_object(request: &Request) -> Result<Option<serde_json::Map<String, Value>>, Vec<u8>> {
    if request.too_large {
        return Err(json(
            413,
            json!({"ok": false, "error": "body_too_large",
                "message": "the request body is over the credentials endpoint's size cap"}),
        ));
    }
    if request.body.is_empty() {
        return Ok(None);
    }
    match serde_json::from_slice::<Value>(&request.body) {
        Ok(Value::Object(map)) => Ok(Some(map)),
        Ok(_) | Err(_) => Err(json(
            400,
            json!({"ok": false, "error": "bad_body",
                "message": "the credentials body must be one JSON object"}),
        )),
    }
}

/// One trimmed string field, capped — the guard against pathologically
/// long provider names in the audit spans.
fn field(map: &serde_json::Map<String, Value>, name: &str) -> Option<String> {
    map.get(name)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(200).collect())
}

/// One lifecycle span into the trace store (issue #294): the kind
/// (`credential.created` / `.rotated` / `.deleted`), the credential's
/// id, provider and member as attributes, fleet-level (no item, no
/// run). `Err` is the io failure the caller turns into a non-2xx.
fn append_lifecycle_span(
    home: &PathBuf,
    kind: &str,
    credential_id: &str,
    provider: &str,
    member: &str,
    version: u64,
) -> Result<(), String> {
    let store = TraceStore::open(home).map_err(|e| format!("{e}"))?;
    let now = crate::serve::system_now_f64();
    let mut attrs = serde_json::Map::new();
    attrs.insert("credential_id".into(), json!(credential_id));
    attrs.insert("provider".into(), json!(provider));
    attrs.insert("member".into(), json!(member));
    attrs.insert("version".into(), json!(version));
    let span = Span::new(
        span_id("spiral", &format!("{kind}:{credential_id}:{now}")),
        spiral_core::lifecycle::iso(Some(now)).unwrap_or_else(|| format!("{now}")),
        None,
        None,
        Stage::Run,
        kind.to_string(),
        "spiral",
        "unknown",
        attrs,
    );
    store.append(&span).map(|_| ()).map_err(|e| format!("{e}"))
}

// ------------------------------------------------------------- handlers

/// `GET /api/credentials` — every metadata row, document order.
pub fn api_list(options: &Options) -> Vec<u8> {
    let rows = match open_store(options) {
        Ok(store) => store.list_credentials(),
        Err(response) => return response,
    };
    json(200, json!({"ok": true, "credentials": rows}))
}

/// `GET /api/credentials/{id}` — one metadata row, or a named 404.
pub fn api_get(options: &Options, credential_id: &str) -> Vec<u8> {
    let row = match open_store(options) {
        Ok(store) => store.credential_meta(credential_id),
        Err(response) => return response,
    };
    match row {
        Some(row) => json(200, json!({"ok": true, "credential": row})),
        None => json(
            404,
            json!({"ok": false, "error": "not_found",
                "message": format!("no credential {credential_id:?} in the store")}),
        ),
    }
}

/// `POST /api/credentials` — create: seal the secret once, answer with
/// metadata only. The response never carries the secret; the plaintext
/// appears in no log line and no span attribute.
pub fn api_create(options: &Options, request: &Request) -> Vec<u8> {
    let body = match body_object(request) {
        Ok(Some(map)) => map,
        Ok(None) => {
            return json(
                400,
                json!({"ok": false, "error": "bad_body",
                    "message": "the create body needs member, provider and secret"}),
            )
        }
        Err(response) => return response,
    };
    let Some(member) = field(&body, "member") else {
        return json(
            400,
            json!({"ok": false, "error": "bad_body", "message": "member is required"}),
        );
    };
    let Some(provider) = field(&body, "provider") else {
        return json(
            400,
            json!({"ok": false, "error": "bad_body", "message": "provider is required"}),
        );
    };
    let Some(secret) = field(&body, "secret") else {
        return json(
            400,
            json!({"ok": false, "error": "bad_body", "message": "secret is required"}),
        );
    };
    let key = match key_source() {
        Ok(key) => key,
        Err(response) => return response,
    };
    let mut store = match open_store(options) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let now = crate::serve::system_now_f64();
    let id = match store.add_credential(&member, &provider, &secret, &key, now) {
        Ok(id) => id,
        Err(e) => {
            return json(
                400,
                json!({"ok": false, "error": "refused", "message": format!("{e}")}),
            )
        }
    };
    let row = store.credential_meta(&id).unwrap_or_else(|| json!({}));
    let home = home_of(options);
    match append_lifecycle_span(&home, "credential.created", &id, &provider, &member, 1) {
        Ok(()) => json(201, json!({"ok": true, "credential": row})),
        Err(message) => json(
            500,
            json!({"ok": false, "error": "trace_span",
                "message": format!("the credential was created but the audit span failed: {message}"),
                "credential": row}),
        ),
    }
}

/// `POST /api/credentials/{id}/rotate` — bump the version: seal the
/// new secret, keep the credential's identity. Metadata only back.
pub fn api_rotate(options: &Options, credential_id: &str, request: &Request) -> Vec<u8> {
    let body = match body_object(request) {
        Ok(Some(map)) => map,
        Ok(None) => {
            return json(
                400,
                json!({"ok": false, "error": "bad_body", "message": "secret is required"}),
            )
        }
        Err(response) => return response,
    };
    let Some(secret) = field(&body, "secret") else {
        return json(
            400,
            json!({"ok": false, "error": "bad_body", "message": "secret is required"}),
        );
    };
    let key = match key_source() {
        Ok(key) => key,
        Err(response) => return response,
    };
    let mut store = match open_store(options) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let now = crate::serve::system_now_f64();
    let meta = match store.credential_meta(credential_id) {
        Some(row) => row,
        None => {
            return json(
                404,
                json!({"ok": false, "error": "not_found",
                    "message": format!("no credential {credential_id:?} in the store")}),
            )
        }
    };
    let provider = meta["provider"].as_str().unwrap_or_default().to_string();
    let member = meta["member"].as_str().unwrap_or_default().to_string();
    match store.bump_version(credential_id, &secret, &key, now) {
        Ok(version) => {
            let row = store
                .credential_meta(credential_id)
                .unwrap_or_else(|| json!({}));
            let home = home_of(options);
            match append_lifecycle_span(
                &home,
                "credential.rotated",
                credential_id,
                &provider,
                &member,
                version,
            ) {
                Ok(()) => json(200, json!({"ok": true, "credential": row})),
                Err(message) => json(
                    500,
                    json!({"ok": false, "error": "trace_span",
                        "message": format!("the credential was rotated but the audit span failed: {message}"),
                        "credential": row}),
                ),
            }
        }
        Err(e) => {
            let code = if matches!(e, spiral_store::credentials::CredError::NotFound(_)) {
                404
            } else {
                409
            };
            json(
                code,
                json!({"ok": false, "error": "refused", "message": format!("{e}")}),
            )
        }
    }
}

/// `POST /api/credentials/{id}/delete` — remove the record whole. The
/// body may be empty; any body must still be one JSON object.
pub fn api_delete(options: &Options, credential_id: &str, request: &Request) -> Vec<u8> {
    if let Err(response) = body_object(request) {
        return response;
    }
    let mut store = match open_store(options) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let meta = match store.credential_meta(credential_id) {
        Some(row) => row,
        None => {
            return json(
                404,
                json!({"ok": false, "error": "not_found",
                    "message": format!("no credential {credential_id:?} in the store")}),
            )
        }
    };
    let provider = meta["provider"].as_str().unwrap_or_default().to_string();
    let member = meta["member"].as_str().unwrap_or_default().to_string();
    let now = crate::serve::system_now_f64();
    match store.delete_credential(credential_id, now) {
        Ok(_drain) => {
            let home = home_of(options);
            match append_lifecycle_span(
                &home,
                "credential.deleted",
                credential_id,
                &provider,
                &member,
                0,
            ) {
                Ok(()) => json(200, json!({"ok": true, "deleted": credential_id})),
                Err(message) => json(
                    500,
                    json!({"ok": false, "error": "trace_span",
                        "message": format!("the credential was deleted but the audit span failed: {message}")}),
                ),
            }
        }
        Err(e) => {
            let code = if matches!(e, spiral_store::credentials::CredError::NotFound(_)) {
                404
            } else {
                409
            };
            json(
                code,
                json!({"ok": false, "error": "refused", "message": format!("{e}")}),
            )
        }
    }
}

/// The route dispatch the serve loop calls: the route's answer, or
/// `None` when the caller takes it (no credential route matched).
pub fn dispatch(route: CredentialRoute, options: &Options, request: &Request) -> Vec<u8> {
    match route {
        CredentialRoute::List => api_list(options),
        CredentialRoute::Get(id) => api_get(options, &id),
        CredentialRoute::Create => api_create(options, request),
        CredentialRoute::Rotate(id) => api_rotate(options, &id, request),
        CredentialRoute::Delete(id) => api_delete(options, &id, request),
    }
}
