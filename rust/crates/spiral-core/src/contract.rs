//! spiral_core::contract - the schema-versioned API contract (issue #292)
//! between the components that speak Spiral's JSON: the loopback server of
//! `spiral serve`, the desktop app, the dashboard and the runner.
//!
//! Every request and response body carries a `schema_version` field; the
//! server answers in the version the negotiation fixes, and a client that
//! omits the field reads as version 1 - the envelope is additive, so
//! pre-#292 consumers round-trip unchanged. A body a future client sends
//! at a version the server does not support is refused with a clear
//! capability-mismatch error, never silently mis-read.
//!
//! The pieces and their jobs:
//!
//!   - [`SCHEMA_FIELD`], [`SCHEMA_VERSION`], [`HIGHEST_SCHEMA_VERSION`] -
//!     the envelope's field name and the server-side version bounds;
//!   - [`SchemaError`] - a nameable refusal: an unsupported version
//!     (requested above what the server speaks), an invalid one, or a
//!     route no registry entry carries;
//!   - [`negotiated_version`] / [`extract_version`] - the version read
//!     out of a request body's envelope field;
//!   - [`RouteSchema`], [`route_schema`], [`endpoint_fields`] - the
//!     schema registry: the named fields each POST route accepts at the
//!     negotiated version;
//!   - [`ClassifiedBody`] / [`classify_body`] - the one field gate every
//!     request workflow shares: version extraction plus the split of the
//!     body into the route's named fields and the opaque `extensions`
//!     map (an unknown-to-this-version field is accepted and persisted,
//!     not rejected and not dropped);
//!   - [`seal`] / [`sealed_version`] - the envelope the server stamps on
//!     every JSON response body;
//!   - [`CapabilityManifest`], [`Negotiation`], [`negotiate`] - the
//!     capability manifest a component publishes (the factory
//!     definition's modes and budgets feed the server's - see
//!     [`CapabilityManifest::from_factory`]) and the handshake that
//!     fixes the intersection of two manifests.
//!
//! Pure: takes data and returns data - no I/O, no clock, no spawning
//! (ADR-0001 D2). The HTTP edge lives in `spiral-cli::serve` (ADR-0001
//! D2); the persistence of extensions rides the existing records (the
//! trigger rule record and the span record).

use crate::factory::Factory;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// The envelope field every versioned request and response body carries
/// (issue #292).
pub const SCHEMA_FIELD: &str = "schema_version";
/// The key the record carries the request's opaque extensions under
/// (issue #292): a request body's keys outside the route's named
/// fields persist as the record's `extensions` - on the trigger rule
/// verbatim, on the span records as the one `attrs` entry - accepted,
/// never stripped and never rejected.
pub const EXTENSIONS_FIELD: &str = "extensions";
/// The schema version of the contract this build speaks: the additive
/// envelope, the capability handshake and the registry's v1 field sets.
pub const SCHEMA_VERSION: u64 = 1;
/// The highest schema version the server side accepts. A client whose
/// envelope asks for more is refused with [`SchemaError::Unsupported`] -
/// a version boundary the client can read, not a silent mismatch.
pub const HIGHEST_SCHEMA_VERSION: u64 = 1;

/// A schema negotiation refusal (issue #292): a body whose envelope names
/// a version this build does not speak, one that is not a version, or a
/// route whose schema no registry entry carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaError {
    /// The requested version is above [`HIGHEST_SCHEMA_VERSION`]. Both
    /// bounds ride the error, so the refusal is a readable capability
    /// mismatch, never a silent drop.
    Unsupported {
        /// The version the body's envelope asked for.
        requested: u64,
        /// The highest version the server side supports.
        supported: u64,
    },
    /// The envelope field is not a version (a non-integer, or zero).
    Invalid(Value),
    /// `route_schema` has no entry for the route a body named. A
    /// nameable programming-error refusal, not a silent one.
    UnknownRoute(String),
}

impl fmt::Display for SchemaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SchemaError::Unsupported {
                requested,
                supported,
            } => write!(
                f,
                "schema_version {requested} is above the highest supported version {supported}"
            ),
            SchemaError::Invalid(_) => write!(
                f,
                "schema_version must be a positive integer the server supports"
            ),
            SchemaError::UnknownRoute(route) => {
                write!(f, "no schema registry entry for {route}")
            }
        }
    }
}

/// The negotiated schema version of an envelope (issue #292): absent (a
/// pre-#292 client, or a client that learned only the default) is
/// version 1; a version this build speaks comes back as named; anything
/// else is the corresponding error. The negotiation floor: a client
/// below the server's version negotiates at what it asked for, and the
/// server answers in that version's fields.
pub fn negotiated_version(requested: Option<u64>) -> Result<u64, SchemaError> {
    match requested {
        None => Ok(SCHEMA_VERSION),
        Some(0) => Err(SchemaError::Invalid(Value::from(0u64))),
        Some(version) if version > HIGHEST_SCHEMA_VERSION => Err(SchemaError::Unsupported {
            requested: version,
            supported: HIGHEST_SCHEMA_VERSION,
        }),
        Some(version) => Ok(version),
    }
}

/// The version a request body names in its envelope field. `null` counts
/// as absent (the conventions of every optional body field, and a legacy
/// body that carried it null); anything that is not an integer version
/// is the error it deserves.
pub fn extract_version(fields: &Map<String, Value>) -> Result<u64, SchemaError> {
    match fields.get(SCHEMA_FIELD) {
        None | Some(Value::Null) => Ok(SCHEMA_VERSION),
        Some(Value::Number(number)) => match number.as_u64() {
            Some(version) => negotiated_version(Some(version)),
            // Not a u64 at all (a float or a negative): not a version.
            None => Err(SchemaError::Invalid(Value::String(number.to_string()))),
        },
        Some(other) => Err(SchemaError::Invalid(other.clone())),
    }
}

/// The registered schema of one POST route (issue #292): the named
/// fields a request body carries at a schema version. The names are the
/// contract; a field outside them is an opaque
/// [`ClassifiedBody::extensions`] entry at the same version - accepted
/// and persisted, not rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteSchema {
    /// The route the schema belongs to, its request path.
    pub route: &'static str,
    /// The schema-version fields the route's request body names.
    pub fields: &'static [&'static str],
    /// The schema version the entry's field set was written for.
    pub version: u64,
}

/// The schema registry (issue #292): every POST route's field set, keyed
/// by the request path. A body builder does not name its fields - it
/// names its route, and this table's entry at the negotiated version
/// governs what is a named field and what an opaque extension. One
/// entry per route today (the v1 sets); a future additive version
/// copies a route's entry at the new version.
const REGISTRY: &[RouteSchema] = &[
    RouteSchema {
        route: "/api/triggers",
        version: 1,
        fields: &[
            "id",
            "event",
            "repo",
            "item",
            "label",
            "target_stage",
            "action",
            "enabled",
        ],
    },
    RouteSchema {
        route: "/api/triggers/update",
        version: 1,
        fields: &[
            "id",
            "event",
            "repo",
            "item",
            "label",
            "target_stage",
            "action",
            "enabled",
        ],
    },
    RouteSchema {
        route: "/api/triggers/delete",
        version: 1,
        fields: &["id"],
    },
    RouteSchema {
        route: "/api/reviews",
        version: 1,
        fields: &["item", "reviewer", "decision", "token"],
    },
    RouteSchema {
        route: "/api/runs/retry",
        version: 1,
        fields: &["note", "follow_up"],
    },
    RouteSchema {
        route: "/api/runs/force-start",
        version: 1,
        fields: &["note", "operator"],
    },
    RouteSchema {
        route: "/api/runs/rename",
        version: 1,
        fields: &["title", "actor", "expected_revision", "operator", "note"],
    },
    RouteSchema {
        route: "/api/runs/pause",
        version: 1,
        fields: &["command", "actor", "reason", "lease_id"],
    },
    RouteSchema {
        route: "/api/runs/resume",
        version: 1,
        fields: &[
            "command",
            "actor",
            "reason",
            "lease_id",
            "idempotency_key",
            "follow_up",
        ],
    },
    RouteSchema {
        route: "/api/runs/stop",
        version: 1,
        fields: &["actor", "reason", "idempotency_key"],
    },
    RouteSchema {
        route: "/api/runs/continue",
        version: 1,
        fields: &["actor", "reason", "idempotency_key", "follow_up"],
    },
    RouteSchema {
        route: "/api/runs/cancel",
        version: 1,
        fields: &["command", "actor", "reason", "lease_id"],
    },
    RouteSchema {
        route: "/api/user_state",
        version: 1,
        fields: &["namespace", "key", "value", "ts", "cas"],
    },
];

/// The registry's entry for a route at a negotiated schema version: the
/// largest registered version at or below the negotiated one - the
/// additive read, a version above every registration folds back to the
/// newest entry the route carries. `None` for an unregistered route.
#[must_use]
pub fn route_schema(route: &str, version: u64) -> Option<&'static RouteSchema> {
    REGISTRY
        .iter()
        .filter(|schema| schema.route == route && schema.version <= version)
        .max_by_key(|schema| schema.version)
}

/// The named fields of a route's request body at the negotiated version
/// the one list every body builder shares. `None` for an unregistered
/// route.
#[must_use]
pub fn endpoint_fields(route: &str, version: u64) -> Option<&'static [&'static str]> {
    route_schema(route, version).map(|schema| schema.fields)
}

/// A request body classified at a negotiated schema version (issue
/// #292): the version the envelope fixed, the route's named fields, and
/// the body's remaining keys - opaque extensions, accepted and
/// persisted, never stripped and never rejected.
#[derive(Debug, Clone, PartialEq)]
pub struct ClassifiedBody {
    /// The negotiated schema version: what the envelope asked for (the
    /// default v1 for pre-#292 bodies, `null` included), inside the
    /// server's bounds.
    pub schema_version: u64,
    /// The body's fields at the route's registered names, the envelope
    /// field removed. Extension keys are not here.
    pub fields: Map<String, Value>,
    /// Body keys outside the route's registered names, verbatim. The
    /// persistence site decides which record these ride; the contract
    /// only guarantees that they arrive whole.
    pub extensions: Map<String, Value>,
}

/// The one field gate every POST workflow shares (issue #292): version
/// extraction, the registry lookup for `route` at the negotiated
/// version, and the named/extension split. Every refusal is nameable -
/// an unsupported or invalid version, an unregistered route - so a
/// shared body builder cannot silently change the set of fields a
/// workflow sends.
pub fn classify_body(
    fields: Map<String, Value>,
    route: &str,
) -> Result<ClassifiedBody, SchemaError> {
    let schema_version = extract_version(&fields)?;
    let Some(names) = endpoint_fields(route, schema_version) else {
        return Err(SchemaError::UnknownRoute(route.to_string()));
    };
    let mut classified = ClassifiedBody {
        schema_version,
        fields: Map::new(),
        extensions: Map::new(),
    };
    for (key, value) in fields {
        if key == SCHEMA_FIELD {
            continue;
        }
        if names.contains(&key.as_str()) {
            classified.fields.insert(key, value);
        } else {
            classified.extensions.insert(key, value);
        }
    }
    Ok(classified)
}

/// The server's seal over one JSON response body (issue #292): the
/// envelope field, stamped with the body's schema version. A body that
/// already names an integer version keeps its own - the negotiation
/// endpoint stamps the negotiated version itself. A non-object body
/// passes through unchanged (no such API response exists today; the
/// seal would wrap it and break its shape).
#[must_use]
pub fn seal(mut body: Value) -> Value {
    if let Value::Object(fields) = &mut body {
        let stamped = fields.get(SCHEMA_FIELD).and_then(Value::as_u64).is_some();
        if !stamped {
            fields.insert(SCHEMA_FIELD.to_string(), Value::from(SCHEMA_VERSION));
        }
    }
    body
}

/// The version a sealed body carries, `None` when the body is not an
/// object or names no envelope field.
#[must_use]
pub fn sealed_version(body: &Value) -> Option<u64> {
    body.as_object()
        .and_then(|fields| fields.get(SCHEMA_FIELD))
        .and_then(Value::as_u64)
}

// -------------------------------------------------------- capability manifest

/// The capabilities one component publishes (issue #292): the feature
/// flags and route-optional fields it supports. The factory definition's
/// modes and budgets feed the server's manifest
/// ([`CapabilityManifest::from_factory`]) - the daemon run-configuration
/// schema the manifest carries; a component that ships a new capability
/// flag lists it here, and the handshake picks it up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CapabilityManifest {
    /// The publishing component's name (`spiral-serve`, `spiral-app`,
    /// `spiral-runner`, the dashboard, …).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub component: String,
    /// The schema version the component speaks - the envelope version
    /// its requests are built at and its responses are stamped with.
    /// Zero (a manifest without the field) reads as the default v1.
    #[serde(default)]
    pub schema_version: u64,
    /// The feature flags the component supports, sorted. Factory modes
    /// ship as `capability.<name>=<mode>`, budgets as `budget.<key>=<n>`,
    /// the contract's own pieces as `contract.http-v1` and
    /// `contract.spans-v1`.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub capabilities: BTreeSet<String>,
    /// Per route (its request path), the optional body fields the
    /// component supports, sorted. The handshake intersects these per
    /// route; a manifest that names no route for a route the server
    /// carries keeps that route's registered fields - the v1 floor that
    /// leaves every pre-#292 consumer entitled to the fields it already
    /// sends.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub optional_fields: BTreeMap<String, BTreeSet<String>>,
}

impl CapabilityManifest {
    /// A manifest carrying only the contract's floor: this build's
    /// schema version, no flags beyond the two contract capabilities.
    #[must_use]
    pub fn minimal(component: &str) -> CapabilityManifest {
        CapabilityManifest {
            component: component.to_string(),
            schema_version: SCHEMA_VERSION,
            capabilities: contract_capabilities(),
            optional_fields: BTreeMap::new(),
        }
    }

    /// The server-side manifest populated from the factory definition
    /// (issue #292): every non-`off` `[modes]` capability ships as a
    /// `capability.<name>=<mode>` flag, every `[budgets]` key as
    /// `budget.<key>=<value>` - the daemon run-configuration schema - on
    /// top of the contract floor, and every schema-registry route
    /// publishes its named fields as the v1 floor. A factory that
    /// cannot be read folds to the minimal manifest: the manifest is a
    /// capability advertisement,
    /// never a load-time failure.
    #[must_use]
    pub fn from_factory(component: &str, factory: Option<&Factory>) -> CapabilityManifest {
        let mut manifest = CapabilityManifest::minimal(component);
        // The schema registry's routes (issue #292): the server
        // publishes every registered route together with its named
        // fields - the v1 floor the handshake keeps for a client that
        // names the route nothing new, and the advertisement GET
        // /api/manifest serves. Build-level, not factory-level: the
        // routes are this build's, with or without a readable factory.
        for schema in REGISTRY {
            manifest.optional_fields.insert(
                schema.route.to_string(),
                schema.fields.iter().map(|name| name.to_string()).collect(),
            );
        }
        let Some(factory) = factory else {
            return manifest;
        };
        // The `[modes]` table serialized: every non-`off` capability
        // ships as `capability.<name>=<mode>` - a stage a future factory
        // grows appears here without this module learning its name.
        if let Ok(Value::Object(modes)) = serde_json::to_value(factory.modes) {
            for (name, mode) in modes {
                if let Some(mode) = mode.as_str() {
                    if mode != "off" {
                        manifest
                            .capabilities
                            .insert(format!("capability.{name}={mode}"));
                    }
                }
            }
        }
        // The `[budgets]` table serialized: every budget as
        // `budget.<key>=<effective value>` - the defaults included, so
        // the manifest advertises the values the daemon enforces, not
        // the ones the file happens to spell.
        if let Ok(Value::Object(budgets)) = serde_json::to_value(factory.budgets) {
            for (key, value) in budgets {
                if let Some(count) = value.as_u64() {
                    manifest
                        .capabilities
                        .insert(format!("budget.{key}={count}"));
                }
            }
        }
        manifest
    }

    /// Does the manifest name this capability?
    #[must_use]
    pub fn supports(&self, capability: &str) -> bool {
        self.capabilities.contains(capability)
    }
}

/// The manifest schema's field names (issue #292): the keys the handshake
/// reads into a [`CapabilityManifest`]; any other body key rides the
/// handshake's echo as an opaque extension, persisted in the reply, never
/// dropped.
pub const MANIFEST_SCHEMA_FIELDS: [&str; 4] = [
    "component",
    "schema_version",
    "capabilities",
    "optional_fields",
];

/// The contract's own capabilities: the span schema this build reads and
/// writes, and the HTTP contract of this build.
fn contract_capabilities() -> BTreeSet<String> {
    BTreeSet::from([
        "contract.http-v1".to_string(),
        "contract.spans-v1".to_string(),
    ])
}

/// The outcome of the negotiation handshake (issue #292): the schema
/// version both sides settle on, the capabilities they share, and - per
/// route - the optional fields a subsequent request may carry.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Negotiation {
    /// The negotiated envelope version: the lower of the two sides'
    /// versions, v1 for a manifest without the field. The server
    /// answers at this version.
    pub schema_version: u64,
    /// The intersection of the two sides' capability flags, sorted.
    pub capabilities: BTreeSet<String>,
    /// Per route, the optional fields a negotiated request may carry:
    /// the intersection where both sides name the route, the server's
    /// set where only the server does, empty where only the client
    /// does (the server cannot have promised a route it did not
    /// publish).
    pub optional_fields: BTreeMap<String, BTreeSet<String>>,
    /// The client's capabilities the server does not support, sorted -
    /// a visible mismatch, never a silent drop: requests must not send
    /// these until the server learns them.
    pub unsupported: BTreeSet<String>,
}

/// The handshake (issue #292): server and client manifests in, the
/// negotiated intersection out. The negotiated version is the lower of
/// the two envelope versions (the client's manifest without the field
/// negotiates at v1); the capability intersection is what both may rely
/// on; a client-only flag lands in `unsupported`, read and visible.
#[must_use]
pub fn negotiate(server: &CapabilityManifest, client: &CapabilityManifest) -> Negotiation {
    let client_version = if client.schema_version == 0 {
        SCHEMA_VERSION
    } else {
        client.schema_version
    };
    let schema_version = client_version.min(server.schema_version.max(1));
    let capabilities: BTreeSet<String> = server
        .capabilities
        .intersection(&client.capabilities)
        .cloned()
        .collect();
    let unsupported: BTreeSet<String> = client
        .capabilities
        .difference(&server.capabilities)
        .cloned()
        .collect();
    let mut optional_fields = BTreeMap::new();
    let routes: BTreeSet<String> = server
        .optional_fields
        .keys()
        .chain(client.optional_fields.keys())
        .cloned()
        .collect();
    for route in routes {
        let fields = match (
            server.optional_fields.get(&route),
            client.optional_fields.get(&route),
        ) {
            (Some(server_set), Some(client_set)) => server_set
                .intersection(client_set)
                .cloned()
                .collect::<BTreeSet<_>>(),
            // The route the client does not name: the client is entitled
            // to the server's optional fields - the v1 floor that keeps
            // every pre-#292 consumer's fields.
            (Some(server_set), None) => server_set.clone(),
            (None, Some(_)) => BTreeSet::new(),
            (None, None) => BTreeSet::new(),
        };
        optional_fields.insert(route, fields);
    }
    Negotiation {
        schema_version,
        capabilities,
        optional_fields,
        unsupported,
    }
}

#[cfg(test)]
mod contract_tests {
    use super::*;

    /// The envelope default: a body without the field reads as v1, and
    /// so does a legacy body that carried it null.
    #[test]
    fn version_default_is_one() {
        assert_eq!(extract_version(&Map::new()), Ok(1));
        let mut fields = Map::new();
        fields.insert(SCHEMA_FIELD.into(), Value::Null);
        assert_eq!(extract_version(&fields), Ok(1));
        assert_eq!(negotiated_version(None), Ok(1));
    }

    /// A supported version negotiates as named; one above the server's
    /// bound refuses with both bounds readable; zero is invalid.
    #[test]
    fn version_bounds_and_refusals() {
        assert_eq!(negotiated_version(Some(1)), Ok(1));
        assert_eq!(
            negotiated_version(Some(2)),
            Err(SchemaError::Unsupported {
                requested: 2,
                supported: 1
            })
        );
        assert!(matches!(
            negotiated_version(Some(0)),
            Err(SchemaError::Invalid(_))
        ));
        let mut fields = Map::new();
        fields.insert(SCHEMA_FIELD.into(), serde_json::json!("one"));
        assert!(matches!(
            extract_version(&fields),
            Err(SchemaError::Invalid(_))
        ));
        fields.insert(SCHEMA_FIELD.into(), serde_json::json!(1.5));
        assert!(matches!(
            extract_version(&fields),
            Err(SchemaError::Invalid(_))
        ));
    }

    /// The registry: a registered route's fields come back per version,
    /// an unregistered route is none, and a version above every
    /// registration folds back to the newest entry (the additive read).
    #[test]
    fn registry_serves_the_routes_fields() {
        let named = endpoint_fields("/api/triggers", 1).unwrap_or(&[]);
        assert!(named.contains(&"id"));
        assert!(named.contains(&"event"));
        assert!(named.contains(&"enabled"));
        assert!(endpoint_fields("/api/no-such-route", 1).is_none());
        assert_eq!(
            endpoint_fields("/api/triggers", 9),
            endpoint_fields("/api/triggers", 1)
        );
    }

    /// The classifier: the envelope field is extracted, named fields go
    /// to `fields`, every other key to `extensions` - nothing dropped,
    /// nothing rejected.
    #[test]
    fn classifier_splits_named_and_extensions() {
        let body = serde_json::json!({
            "schema_version": 1,
            "id": "ci-note",
            "event": "run_failed",
            "enabled": true,
            "draft_owner": "me@example.com",
        });
        let object = body.as_object().unwrap_or(&Map::new()).clone();
        let classified =
            classify_body(object, "/api/triggers").unwrap_or_else(|e| panic!("classify {e}"));
        assert_eq!(classified.schema_version, 1);
        assert_eq!(classified.fields.len(), 3);
        assert!(classified.fields.contains_key("id"));
        assert_eq!(
            classified.extensions.get("draft_owner"),
            Some(&Value::from("me@example.com"))
        );
        assert!(!classified.extensions.contains_key("id"));
        assert!(!classified.extensions.contains_key(SCHEMA_FIELD));
    }

    /// The classifier refuses an unsupported version before the split -
    /// the clear capability mismatch, never a silent field drop.
    #[test]
    fn classifier_refuses_unsupported_version() {
        let body = serde_json::json!({"schema_version": 2, "id": "a"});
        let object = body.as_object().unwrap_or(&Map::new()).clone();
        assert_eq!(
            classify_body(object, "/api/triggers"),
            Err(SchemaError::Unsupported {
                requested: 2,
                supported: 1
            })
        );
    }

    /// The seal stamps the envelope; an already-stamped body keeps its
    /// version; a non-object body passes through unchanged.
    #[test]
    fn seal_stamps_the_envelope() {
        assert_eq!(
            sealed_version(&seal(serde_json::json!({"ok": true}))),
            Some(1)
        );
        let stamped = seal(serde_json::json!({"schema_version": 1, "ok": true}));
        assert_eq!(sealed_version(&stamped), Some(1));
        let array = seal(serde_json::json!([1, 2]));
        assert!(array.is_array());
        assert_eq!(sealed_version(&array), None);
    }

    /// The manifest floor and the factory population: the modes feed
    /// the capability flags, the budgets the run-configuration
    /// capabilities, and an absent factory leaves the floor.
    #[test]
    fn manifest_from_factory_and_floor() {
        let floor = CapabilityManifest::minimal("spiral-serve");
        assert_eq!(floor.schema_version, 1);
        assert!(floor.supports("contract.http-v1"));
        assert!(floor.supports("contract.spans-v1"));
        assert!(floor.optional_fields.is_empty());

        let factory = Factory::parse(
            "schema = 1\ntrusted_authors = [\"me\"]\n[modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"off\"\nimprove = \"off\"\nintake = \"off\"\ndelivery = \"off\"\noptimize = \"shadow\"\n[promotion]\nafter = 5\n[budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n[models]\nchain = [\"a\"]\n[release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n[improve]\nmax_open = 3\ntrial_items = 10\n[frozen]\npaths = []\n",
        ).unwrap_or_else(|e| panic!("fixture {e}"));
        let manifest = CapabilityManifest::from_factory("spiral-serve", Some(&factory));
        assert!(manifest.supports("capability.verify=on"));
        assert!(manifest.supports("capability.optimize=shadow"));
        assert!(!manifest.supports("capability.intake=off"));
        assert!(!manifest.supports("capability.scan=off"));
        assert!(manifest.supports("budget.retries_per_item=3"));
        // The serialized budgets carry the effective values: a key the
        // fixture omits still advertises its default.
        assert!(manifest.supports("budget.max_pending=12"));
        assert!(manifest.supports("budget.cooldown_seconds=420"));
        assert!(!manifest.supports("budget.script_seconds=7"));
        // The registry's routes publish their named fields - the server
        // side's v1 floor, whatever the fixture carried (issue #292).
        assert_eq!(
            manifest.optional_fields.get("/api/triggers"),
            Some(&BTreeSet::from([
                "id".to_string(),
                "event".to_string(),
                "repo".to_string(),
                "item".to_string(),
                "label".to_string(),
                "target_stage".to_string(),
                "action".to_string(),
                "enabled".to_string(),
            ]))
        );
        assert!(manifest.optional_fields.contains_key("/api/runs/retry"));
        assert_eq!(manifest.optional_fields.len(), REGISTRY.len());

        let none = CapabilityManifest::from_factory("spiral-serve", None);
        assert_eq!(none.capabilities, contract_capabilities());
        // The routes are the build's, not the factory's: the floor
        // publishes with the factory unreadable too.
        assert_eq!(none.optional_fields.len(), REGISTRY.len());
    }

    /// The handshake: the intersection of capabilities; a route both
    /// sides name intersects per route; a route only the server names
    /// keeps the server's set; a client-only flag lands in
    /// `unsupported` - read and visible.
    #[test]
    fn negotiate_intersects_both_sides() {
        let mut server = CapabilityManifest::minimal("spiral-serve");
        let mut server_capabilities = server.capabilities.clone();
        server_capabilities.insert("capability.verify=on".into());
        server_capabilities.insert("capability.optimize=shadow".into());
        server.capabilities = server_capabilities;
        server.optional_fields.insert(
            "/api/triggers".into(),
            BTreeSet::from([
                "repo".to_string(),
                "label".to_string(),
                "draft_owner".to_string(),
            ]),
        );

        let deal = negotiate(&server, &CapabilityManifest::minimal("spiral-app"));
        assert_eq!(deal.schema_version, 1);
        assert!(deal.capabilities.contains("contract.http-v1"));
        assert!(deal.unsupported.is_empty());
        let none_fields: BTreeSet<String> = BTreeSet::new();
        let floor = deal
            .optional_fields
            .get("/api/triggers")
            .unwrap_or(&none_fields);
        assert!(floor.contains("repo"));
        assert!(floor.contains("draft_owner"));

        let mut newer_client = CapabilityManifest::minimal("spiral-app");
        newer_client
            .capabilities
            .insert("capability.verify=on".into());
        newer_client
            .capabilities
            .insert("capability.draft_save=on".into());
        let mut named = newer_client.clone();
        named.optional_fields.insert(
            "/api/triggers".into(),
            BTreeSet::from([
                "repo".to_string(),
                "draft_owner".to_string(),
                "owner_note".to_string(),
            ]),
        );
        let deal = negotiate(&server, &named);
        assert!(deal.capabilities.contains("capability.verify=on"));
        assert!(!deal.capabilities.contains("capability.draft_save=on"));
        assert!(deal.unsupported.contains("capability.draft_save=on"));
        let none_fields: BTreeSet<String> = BTreeSet::new();
        let fields = deal
            .optional_fields
            .get("/api/triggers")
            .unwrap_or(&none_fields);
        assert!(fields.contains("repo"));
        assert!(fields.contains("draft_owner"));
        assert!(!fields.contains("owner_note"));

        let deal = negotiate(&server, &newer_client);
        let none_fields: BTreeSet<String> = BTreeSet::new();
        let floor = deal
            .optional_fields
            .get("/api/triggers")
            .unwrap_or(&none_fields);
        assert!(floor.contains("repo"));
        assert!(floor.contains("draft_owner"));
        assert!(floor.contains("label"));
        assert!(!floor.contains("owner_note"));
    }
}
