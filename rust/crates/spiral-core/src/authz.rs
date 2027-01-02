//! spiral_core::authz - credential-scoped authorization (issue #124).
//!
//! The shared authorization vocabulary the JSON API and the real-time
//! stream check every credential against: scopes are the ordered strings
//! `action:resource` a credential holds (`read:workitems`, `write:runs`,
//! …, with `action:*` and the bare `*` wildcards), a credential is a
//! parsed identity document (id + scopes + an optional resource
//! allow-list) and a permission is (action, resource[, item]) - the
//! resource-level check every route class shares: standard JSON
//! endpoints, file downloads, log retrieval and WebSocket subscriptions.
//!
//! The server layer (`spiral_cli::serve`) owns the I/O: reading headers
//! and the credential registry, refusing requests. This module is pure
//! bytes and strings in, decisions out (ADR-0001 D2).
//!
//! Two failure modes the issue names are first-class here, because they
//! live in this module by construction:
//!
//! - **multi-header scope collection** - a request may repeat
//!   `X-Spiral-Scopes`; [`collect_scope_headers`] merges every
//!   occurrence (and every token inside it), never reading only the
//!   first;
//! - **field-level gating** - the optional response fields a caller may
//!   see (task provenance, creator/role identity, origin ticket, run
//!   internals) require the [`FIELD_SCOPE`] scope; [`strip_provenance`]
//!   removes them from a serialized payload when the credential lacks it.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The field-scope of the gated optional response fields (issue #124):
/// task details (the #113 provenance stamp) and role/creator identity
/// (the #106 attribution) are only serialized to callers holding
/// `read:provenance`.
pub const FIELD_SCOPE: &str = "read:provenance";

/// The optional response fields a caller without [`FIELD_SCOPE`] never
/// sees: the task-to-run provenance (created_by_run, created_by_automation
/// the task details of the #113 stamp) and the creator/owner identity
/// fields (issue #106's attribution - the role assignments side), plus
/// the originating external ticket the run started from (#121) and the
/// child results a paused parent holds, which name parent and child
/// (#4686).
pub const PROVENANCE_FIELDS: [&str; 8] = [
    "source_identity",
    "source_label",
    "creator_identity",
    "origin_ticket",
    "created_by_run",
    "created_by_automation",
    "held_children",
    "issue_url",
];

/// A parsed credential (issue #124): the identity, the ordered scope
/// list it presents, and - when the issuer restricted it - the resource
/// allow-list (item refs such as `owner/repo#12`, resource names such
/// as `workitems`, or the `*` wildcard). An empty allow-list is
/// unrestricted: the scopes alone govern.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credential {
    /// The credential's identity (its registry id, or the presentation
    /// label `header` for scope headers without a registry key). Never
    /// empty after a successful parse.
    pub id: String,
    /// The ordered scope list (first appearance wins, never duplicated).
    pub scopes: Vec<String>,
    /// The resource allow-list; empty means unrestricted.
    #[serde(default)]
    pub resources: Vec<String>,
}

impl Credential {
    /// Parse one credential document of the registry file (or a test
    /// presentation): `{"id", "scopes": [...], "resources": [...]}`,
    /// resources optional. Every scope must parse
    /// ([`parse_scope_text`]); a missing or empty id is refused.
    pub fn parse(document: &Value) -> Result<Credential, String> {
        let Some(obj) = document.as_object() else {
            return Err("credential must be a JSON object".to_string());
        };
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "credential is missing a string id".to_string())?
            .trim()
            .to_string();
        if id.is_empty() {
            return Err("credential id is empty".to_string());
        }
        let mut scopes = Vec::new();
        let scope_values: &[Value] = obj
            .get("scopes")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        for value in scope_values {
            let text = value
                .as_str()
                .ok_or_else(|| format!("credential {id}: a scope must be a string"))?;
            for token in split_tokens(text) {
                let token = token.to_string();
                if !scopes.contains(&token) {
                    scopes.push(token);
                }
            }
        }
        let mut resources = Vec::new();
        let resource_values: &[Value] = obj
            .get("resources")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        for value in resource_values {
            let text = value
                .as_str()
                .ok_or_else(|| format!("credential {id}: a resource must be a string"))?;
            for token in split_tokens(text) {
                let token = token.to_string();
                if !resources.contains(&token) {
                    resources.push(token);
                }
            }
        }
        Ok(Credential {
            id,
            scopes,
            resources,
        })
    }

    /// The action/resource permission check: the credential's scopes
    /// govern ([`scopes_allow`]).
    pub fn allows(&self, action: &str, resource: &str) -> bool {
        scopes_allow(&self.scopes, action, resource)
    }

    /// The resource-level check: `true` when the allow-list is empty
    /// (unrestricted) or names a covering entry. An item-scoped route
    /// (`logs`, `trace`, `retry`, a one-item stream subscription) checks
    /// the item ref - `owner/repo#12`; a fleet-wide route checks the
    /// route's resource name. `*` covers everything; a restricted
    /// credential may also name the resource itself to reach every item
    /// of it.
    pub fn resource_allowed(&self, resource: &str, item: Option<&str>) -> bool {
        if self.resources.is_empty() {
            return true;
        }
        let mut wanted: Vec<&str> = item.into_iter().collect();
        wanted.push(resource);
        self.resources
            .iter()
            .any(|entry| entry == "*" || wanted.iter().any(|w| w == entry))
    }

    /// The field gate: does the credential hold [`FIELD_SCOPE`]?
    pub fn reads_provenance(&self) -> bool {
        self.allows("read", "provenance")
    }
}

/// One presentable scope token: `"action:resource"` - or the bare `*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    action: String,
    resource: String,
    wildcard: bool,
}

/// Parse one scope token (or several: whitespace and comma separated -
/// a header value may carry them all): returns every successfully
/// parsed scope, skipping the malformed ones for lenient merging (the
/// server layer refuses a request whose presentation is unusable).
pub fn parse_scope_text(text: &str) -> Vec<Scope> {
    split_tokens(text).filter_map(parse_scope_token).collect()
}

fn parse_scope_token(text: &str) -> Option<Scope> {
    if text == "*" {
        return Some(Scope {
            action: "*".to_string(),
            resource: "*".to_string(),
            wildcard: true,
        });
    }
    let (action, resource) = text.split_once(':')?;
    if action.is_empty() || resource.is_empty() {
        return None;
    }
    let wildcard = resource == "*";
    Some(Scope {
        action: action.to_string(),
        resource: if wildcard {
            "*".to_string()
        } else {
            resource.to_string()
        },
        wildcard,
    })
}

fn split_tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|t| !t.is_empty())
}

/// Scope tokens of one or more header occurrences, merged (issue #124):
/// every occurrence and token in it, in first-appearance order,
/// deduplicated. The regression pin: a request that repeats
/// `X-Spiral-Scopes` widens to the union - the server must never read
/// only the first header.
pub fn collect_scopes(values: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in values {
        for token in split_tokens(value) {
            if !out.iter().any(|s| s == token) {
                out.push(token.to_string());
            }
        }
    }
    out
}

/// Resource allow-list tokens of one or more header occurrences - the
/// same merge rule as [`collect_scopes`].
pub fn collect_resources(values: &[&str]) -> Vec<String> {
    collect_scopes(values)
}

/// Does one of `scopes` govern `(action, resource)`? A scope covers
/// when it is the bare `*`, or its action matches (or is `*`) and its
/// resource matches (or is `*`).
pub fn scopes_allow(scopes: &[String], action: &str, resource: &str) -> bool {
    scopes.iter().any(|text| match parse_scope_token(text) {
        Some(scope) => {
            (scope.action == "*" || scope.action == action)
                && (scope.wildcard || scope.resource == "*" || scope.resource == resource)
        }
        None => false,
    })
}

/// Remove the gated optional fields (issue #124) from a serialized
/// payload: every `items[]` object loses [`PROVENANCE_FIELDS`] when the
/// caller's credential does not hold [`FIELD_SCOPE`]. No-op otherwise.
pub fn strip_provenance(payload: &mut Value) {
    let Some(items) = payload.get_mut("items").and_then(Value::as_array_mut) else {
        return;
    };
    for item in items {
        if let Some(obj) = item.as_object_mut() {
            for field in PROVENANCE_FIELDS {
                obj.remove(field);
            }
        }
    }
}

// ----------------------------------------------------- websocket (issue #124)

/// The RFC 6455 GUID of the WebSocket accept computation.
pub const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// `Sec-WebSocket-Accept` of a handshake key (RFC 6455 §4.2.2):
/// `base64(sha1(key + 258EAFA5-E914-47DA-95CA-C5AB0DC85B11))`.
pub fn websocket_accept(client_key: &str) -> String {
    let mut text = client_key.as_bytes().to_vec();
    text.extend_from_slice(WS_GUID.as_bytes());
    base64_encode(&sha1(&text))
}

/// One unmasked server text frame (a complete payload, single FIN
/// frame): for payloads over 125 bytes the 16-bit extended length
/// follows. Server frames are never masked (RFC 6455 §5.1).
pub fn ws_text_frame(payload: &str) -> Vec<u8> {
    let mut out = vec![0x81];
    let bytes = payload.as_bytes();
    match bytes.len() {
        0..=125 => out.push(bytes.len() as u8),
        126..=65535 => {
            out.push(126);
            out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
        }
        _ => {
            out.push(127);
            out.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
        }
    }
    out.extend_from_slice(bytes);
    out
}

/// A parsed client frame: the opcode (`0x8` close, `0x9` ping, …) and
/// the unmasked payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsFrame {
    pub opcode: u8,
    pub payload: Vec<u8>,
}

/// Parse the frame at the front of `data`: returns the frame and how
/// many bytes it consumed; `None` on a truncated or malformed prefix.
/// `masked` tells the peer direction: a server reads client frames
/// (RFC 6455 §5.1 masks every client frame - a maskless client frame is
/// refused) and its own server frames parse unmasked.
pub fn ws_parse_frame(data: &[u8], masked: bool) -> Option<(WsFrame, usize)> {
    if data.len() < 2 {
        return None;
    }
    let opcode = data[0] & 0x0f;
    let mask_present = data[1] & 0x80 != 0;
    let mut at = 2;
    let len = match data[1] & 0x7f {
        126 => {
            if data.len() < at + 2 {
                return None;
            }
            let len = u16::from_be_bytes([data[2], data[3]]) as usize;
            at += 2;
            len
        }
        127 => {
            if data.len() < at + 8 {
                return None;
            }
            let mut quad = [0u8; 8];
            quad.copy_from_slice(&data[at..at + 8]);
            at += 8;
            usize::try_from(u64::from_be_bytes(quad)).ok()?
        }
        n => n as usize,
    };
    let mask: Option<[u8; 4]> = if mask_present {
        if data.len() < at + 4 {
            return None;
        }
        let mut key = [0u8; 4];
        key.copy_from_slice(&data[at..at + 4]);
        at += 4;
        Some(key)
    } else {
        None
    };
    if masked && mask.is_none() {
        return None; // a client frame is always masked (RFC 6455 §5.1)
    }
    if data.len() < at + len {
        return None;
    }
    let mut payload = data[at..at + len].to_vec();
    if let Some(mask) = mask {
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
    }
    Some((WsFrame { opcode, payload }, at + len))
}

// --------------------------------------------------------------- sha1 + base64

/// SHA-1 of `data` (FIPS 180-1) - the pure primitive the WebSocket
/// accept digest needs. Not new crypto: the protocol's fixed algorithm.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_len = (data.len() as u64) * 8;
    let mut block: Vec<u8> = data.to_vec();
    block.push(0x80);
    while block.len() % 64 != 56 {
        block.push(0);
    }
    block.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in block.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, slot) in w.iter_mut().enumerate().take(16) {
            *slot = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let mut a = h[0];
        let mut b = h[1];
        let mut c = h[2];
        let mut d = h[3];
        let mut e = h[4];
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Standard base64 (RFC 4648, with padding): the pure encoder the
/// accept header needs.
fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).map_or(0, |b| *b as u32);
        let b2 = chunk.get(2).map_or(0, |b| *b as u32);
        let word = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(word >> 18) as usize & 63] as char);
        out.push(ALPHABET[(word >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(word >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[word as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_scope_headers_merge_every_occurrence() {
        // issue #124: two `X-Spiral-Scopes` header occurrences, each
        // with several tokens, all collected - never just the first.
        let scopes = collect_scopes(&["read:workitems write:runs", "read:provenance, read:stream"]);
        assert_eq!(
            scopes,
            vec![
                "read:workitems".to_string(),
                "write:runs".to_string(),
                "read:provenance".to_string(),
                "read:stream".to_string(),
            ]
        );
        assert!(scopes_allow(&scopes, "read", "provenance"));
        assert!(scopes_allow(&scopes, "write", "runs"));
        assert!(!scopes_allow(&scopes, "write", "workitems"));
    }

    #[test]
    fn scope_parse_and_wildcards() {
        assert!(parse_scope_text("*").iter().all(|_| true));
        assert!(scopes_allow(&["*".to_string()], "write", "anything"));
        assert!(scopes_allow(&["read:*".to_string()], "read", "anything"));
        assert!(!scopes_allow(&["read:*".to_string()], "write", "anything"));
        assert!(!scopes_allow(
            &["read:work*x".to_string()],
            "read",
            "workitems"
        ));
        assert!(parse_scope_text("nodivider").is_empty());
        assert!(parse_scope_text("read:").is_empty());
        assert!(parse_scope_text(":runs").is_empty());
    }

    #[test]
    fn credential_parse_documents() {
        let cred = Credential::parse(&serde_json::json!({
            "id": "automation-a",
            "scopes": ["read:runs write:runs", "read:stream"],
            "resources": ["masoudghanbarii/spiral#122"]
        }))
        .unwrap();
        assert_eq!(cred.id, "automation-a");
        assert_eq!(cred.scopes, vec!["read:runs", "write:runs", "read:stream"]);
        assert_eq!(cred.resources, vec!["masoudghanbarii/spiral#122"]);
        assert!(cred.allows("read", "runs"));
        assert!(!cred.allows("read", "workitems"));
        assert!(cred.resource_allowed("runs", Some("masoudghanbarii/spiral#122")));
        assert!(!cred.resource_allowed("runs", Some("masoudghanbarii/spiral#999")));
        assert!(!cred.resource_allowed("workitems", None));
        assert!(!cred.reads_provenance());
    }

    #[test]
    fn credential_parse_refuses_broken_documents() {
        for (doc, why) in [
            (serde_json::json!(null), "not an object"),
            (serde_json::json!({}), "no id"),
            (serde_json::json!({"id": " "}), "blank id"),
            (
                serde_json::json!({"id": "x", "scopes": [7]}),
                "non-string scope",
            ),
        ] {
            assert!(Credential::parse(&doc).is_err(), "{why} accepted");
        }
    }

    #[test]
    fn strip_provenance_removes_gated_fields_only() {
        let mut payload = serde_json::json!({
            "items": [
                {"item": "a", "state": "Queued", "created_by_automation": "m1", "created_by_run": 3,
                 "creator_identity": "r", "origin_ticket": "t", "source_identity": "x",
                 "source_label": "l", "issue_url": "u", "retries": 1},
                {"item": "b"}
            ],
            "parse_errors": 0
        });
        strip_provenance(&mut payload);
        let item = &payload["items"][0];
        for field in PROVENANCE_FIELDS {
            assert!(item.get(field).is_none(), "{field} leaked");
        }
        assert_eq!(item["item"], serde_json::json!("a"));
        assert_eq!(item["retries"], serde_json::json!(1));
        assert_eq!(payload["items"][1]["item"], serde_json::json!("b"));
        // the top level and non-item payloads survive
        assert_eq!(payload["parse_errors"], serde_json::json!(0));
        let mut other = serde_json::json!({"runs": [{"created_by_run": 1}]});
        strip_provenance(&mut other);
        assert_eq!(other["runs"][0]["created_by_run"], serde_json::json!(1));
    }

    #[test]
    fn websocket_accept_rfc6455_vector() {
        // RFC 6455 §1.3: the example client key and the expected accept.
        let accept = websocket_accept("dGhlIHNhbXBsZSBub25jZQ==");
        assert_eq!(accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        let accept2 = websocket_accept("x3JJHMbDL1EzLkh9GBhXDw==");
        assert_eq!(accept2, "HSmrc0sMlYUkAGmm5OPpG2HaGWk=");
    }

    #[test]
    fn ws_frames_round_trip() {
        // text frames (server-to-client, unmasked) parse back whole.
        for payload in ["", "hi", "x".repeat(200).as_str(), "…json…"] {
            let payload = payload.to_string();
            let bytes = ws_text_frame(&payload);
            let (frame, used) = ws_parse_frame(&bytes, false).unwrap();
            assert_eq!(used, bytes.len());
            assert_eq!(frame.opcode, 0x1);
            assert_eq!(String::from_utf8(frame.payload).unwrap(), payload);
        }
        // a masked client ping parses; its payload unmasks.
        let mut ping = vec![0x89, 0x83, 0x01, 0x02, 0x03, 0x04];
        ping.extend_from_slice(&[0x68, 0x65, 0x6c]);
        let (frame, used) = ws_parse_frame(&ping, true).unwrap();
        assert_eq!(used, ping.len());
        assert_eq!(frame.opcode, 0x9);
        assert_eq!(frame.payload, vec![0x68 ^ 0x01, 0x65 ^ 0x02, 0x6c ^ 0x03]);
        // client frames without masking are refused (RFC 6455 §5.1):
        // the parser only accepts what the server receives.
        assert!(
            ws_parse_frame(&[0x81, 0x02, 0x61, 0x62], true).is_none(),
            "an unmasked client frame parsed"
        );
        assert!(
            ws_parse_frame(&[0x81, 0x7f], true).is_none(),
            "truncated prefix"
        );
    }
}
