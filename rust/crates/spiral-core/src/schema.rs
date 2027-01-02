//! spiral_core::schema - one declaration per schema, derived twice (issue
//! #3914). The factory definition and the ingest'd span shapes were each
//! checked by hand-written validators with no shared declaration; any
//! second consumer of the same shape had to restate the rules. This
//! module is the single authority:
//!
//!   * [`Schema`] declares an object's properties - a primitive
//!     [`Kind`], a required set, and shape [`Rule`]s per property;
//!   * [`Schema::derive`] walks the declaration and emits the JSON
//!     Schema document (draft 2020-12); a rule with no JSON Schema
//!     equivalent refuses the derivation and the error names the field
//!     path - a derivation never quietly drops a rule and never emits a
//!     partial document (the false-confidence trap);
//!   * [`Schema::validate`] checks a [`Value`] against the same
//!     declaration directly, and the mismatch names the field;
//!   * [`Schema::normalize_undefined`] drops JSON-null-valued
//!     non-required properties first: the JSON spell of an "explicit
//!     undefined" - a serializer's `undefined` key rides as `null` the
//!     same way - validates as if the key were absent, before both the
//!     derived document and the direct check are applied (the direct
//!     check always normalizes; a consumer of the derived document calls
//!     this first itself).
//!
//! Two production schemas ride this module (both fully representable, so
//! both derive):
//!
//!   * [`factory_file_shape`] / [`invariants_file_shape`] - the file
//!     shapes `spiral factory check` gates its raw documents against,
//!     beside the loader's semantic validation;
//!   * [`span_shape`] - the trace span's shape; the span validation
//!     (ADR-0001 D4) consumes this declaration, so the check and the
//!     derived document agree by construction.
//!
//! Pattern rules carry a matcher vocabulary instead of a regex
//! dependency (ADR-0001 D13 keeps the core's dependency list closed):
//! each [`Pattern`] owns its exact regex text (what the derived document
//! publishes) and a matcher that predicates exactly that regex - the
//! span's matchers delegate to the original hand-written validators, so
//! the original error reasons survive verbatim.

use serde_json::{json, Map, Value};

/// The primitive kind a declared property accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A JSON string.
    String,
    /// A signed or unsigned integer (no fraction).
    Integer,
    /// Any JSON number (integers included, the JSON Schema `number`).
    Float,
    /// A JSON boolean.
    Boolean,
    /// A JSON object (a map of further values).
    Object,
    /// A JSON array.
    Array,
}

impl Kind {
    /// The JSON Schema `type` keyword this kind derives to.
    pub fn schema_type(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Integer => "integer",
            Self::Float => "number",
            Self::Boolean => "boolean",
            Self::Object => "object",
            Self::Array => "array",
        }
    }

    /// The reader-facing expectation, for a mismatch's reason.
    pub fn describe(self) -> &'static str {
        match self {
            Self::String => "a string",
            Self::Integer => "an integer",
            Self::Float => "a number",
            Self::Boolean => "a boolean",
            Self::Object => "an object",
            Self::Array => "an array",
        }
    }

    /// Whether the value's shape is this kind.
    fn accepts(self, value: &Value) -> bool {
        match self {
            Self::String => value.is_string(),
            Self::Integer => value.is_i64() || value.is_u64(),
            Self::Float => value.is_number(),
            Self::Boolean => value.is_boolean(),
            Self::Object => value.is_object(),
            Self::Array => value.is_array(),
        }
    }
}

/// The known string shapes a [`Rule::Pattern`] predicates. The vocabulary,
/// not a regex engine, is the guard against a mismatch between the
/// derived document and the direct check: the derivation publishes the
/// pattern's exact regex, the direct check runs its matcher, and the
/// pattern's contract is that the two are the same predicate (both
/// production patterns are tested against the original hand-written
/// validators).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pattern {
    /// 16 lowercase hex characters - the trace span's id
    /// ([`crate::span::is_hex_id`]).
    HexId16,
    /// RFC 3339 UTC - the trace span's `ts` shape, exactly what
    /// [`crate::span::validate_ts`] accepts (separators, digit runs,
    /// month/day bounds, hour/minute/second bounds with the leap second,
    /// the fraction's 1..=9 digits, the `Z`/`±00:00` suffix).
    TimestampUtc,
}

impl Pattern {
    /// The exact regex text the derived document publishes; the refused
    /// shape publishes nothing (the derivation refuses before it could).
    pub fn regex(self) -> &'static str {
        match self {
            Self::HexId16 => "^[0-9a-f]{16}$",
            Self::TimestampUtc => {
                "^[0-9]{4}-(0[1-9]|1[0-2])-(0[1-9]|[12][0-9]|3[01])T([01][0-9]|2[0-3]):\
                 [0-5][0-9]:([0-5][0-9]|60)(\\.[0-9]+)?(Z|[+-]00:00)$"
            }
        }
    }

    /// The matcher: the same predicate the regex states. The span's
    /// patterns delegate to the hand-written validators so the original
    /// reasons survive verbatim.
    pub fn matches(self, value: &Value) -> Option<String> {
        let Some(text) = value.as_str() else {
            return Some("the value is not a string".to_string());
        };
        match self {
            Self::HexId16 => {
                if crate::span::is_hex_id(text) {
                    None
                } else {
                    Some("16 lowercase hex characters required".to_string())
                }
            }
            Self::TimestampUtc => match crate::span::validate_ts(text) {
                Ok(()) => None,
                Err(crate::span::SpanError::BadTs { reason, .. }) => Some(reason),
                Err(_) => Some("the value is not an RFC 3339 UTC timestamp".to_string()),
            },
        }
    }
}

/// One shape rule a property carries beyond its [`Kind`].
#[derive(Clone)]
pub enum Rule {
    /// A string shape ([`Pattern`]): representable - the derivation emits
    /// its regex as the property's `pattern`.
    Pattern(Pattern),
    /// An inclusive integer minimum (representable - `minimum`).
    Min(i64),
    /// An inclusive integer maximum (representable - `maximum`).
    Max(i64),
    /// A named predicate with no JSON Schema equivalent (an arbitrary
    /// function over the value). The derivation must refuse and name the
    /// field - it never appears in a derived document, never silently.
    Named {
        /// The rule's name, in the refusal's message.
        rule: &'static str,
        /// The predicate; `Err` is the mismatch's reason.
        check: fn(&Value) -> Result<(), String>,
    },
}

/// One declared property.
#[derive(Clone)]
pub struct Prop {
    /// The property's name (the field path, in errors and documents).
    pub name: String,
    /// The primitive kind.
    pub kind: Kind,
    /// Whether a valid object must carry it.
    pub required: bool,
    /// The shape rules.
    pub rules: Vec<Rule>,
}

impl Prop {
    /// One required property with rules.
    pub fn required(name: &str, kind: Kind, rules: Vec<Rule>) -> Self {
        Self {
            name: name.to_string(),
            kind,
            required: true,
            rules,
        }
    }

    /// One optional property with rules.
    pub fn optional(name: &str, kind: Kind, rules: Vec<Rule>) -> Self {
        Self {
            name: name.to_string(),
            kind,
            required: false,
            rules,
        }
    }

    /// The derived JSON Schema node for this property, or the refusal.
    fn derive(&self, schema: &str) -> Result<Value, SchemaError> {
        let mut node = Map::new();
        node.insert(
            "type".to_string(),
            Value::String(self.kind.schema_type().to_string()),
        );
        for rule in &self.rules {
            match rule {
                Rule::Pattern(pattern) => {
                    node.insert(
                        "pattern".to_string(),
                        Value::String(pattern.regex().to_string()),
                    );
                }
                Rule::Min(value) => {
                    node.insert("minimum".to_string(), Value::from(*value));
                }
                Rule::Max(value) => {
                    node.insert("maximum".to_string(), Value::from(*value));
                }
                Rule::Named { rule, .. } => {
                    // An unrepresentable rule never becomes a partial
                    // document (issue #3914): the derivation refuses and
                    // names the field.
                    return Err(SchemaError::Unrepresentable {
                        schema: schema.to_string(),
                        field: self.name.clone(),
                        rule: (*rule).to_string(),
                    });
                }
            }
        }
        Ok(Value::Object(node))
    }

    /// The direct check of one value against this property.
    fn check(&self, value: &Value) -> Result<(), String> {
        if !self.kind.accepts(value) {
            return Err(format!("expects {}", self.kind.describe()));
        }
        for rule in &self.rules {
            if let Some(reason) = rule.check(value) {
                return Err(reason);
            }
        }
        Ok(())
    }
}

/// One declared object schema.
#[derive(Clone)]
pub struct Schema {
    /// The declaration's stable name, in every error and the document's
    /// `title`.
    pub name: String,
    /// The properties, in declaration order.
    pub props: Vec<Prop>,
}

/// A schema's verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaError {
    /// A declaration rule with no JSON Schema equivalent: the derivation
    /// refused; `field` names the offending property's path.
    Unrepresentable {
        /// The schema's name.
        schema: String,
        /// The offending property.
        field: String,
        /// The unrepresentable rule's name.
        rule: String,
    },
    /// The direct check rejected the value; `field` names the property.
    Mismatch {
        /// The schema's name.
        schema: String,
        /// The offending property (or `(root)` when the value is not an
        /// object at all).
        field: String,
        /// What the property expected, or the refinement's reason.
        reason: String,
    },
}

impl std::fmt::Display for SchemaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unrepresentable {
                schema,
                field,
                rule,
            } => {
                write!(
                    f,
                    "schema {schema:?}: the rule {rule:?} on {field:?} has no JSON \
                     Schema equivalent - the derivation refuses"
                )
            }
            Self::Mismatch {
                schema,
                field,
                reason,
            } => {
                write!(f, "schema {schema:?}: {field}: {reason}")
            }
        }
    }
}

impl Schema {
    /// Derive the JSON Schema document (draft 2020-12) from the
    /// declaration. The document is complete or not emitted at all: a
    /// rule with no JSON Schema equivalent ([`Rule::Named`]) returns
    /// [`SchemaError::Unrepresentable`], naming the first offending
    /// field - a derivation never silently drops a rule.
    pub fn derive(&self) -> Result<Value, SchemaError> {
        let mut properties = Map::new();
        let mut required: Vec<Value> = Vec::new();
        for prop in &self.props {
            let node = prop.derive(&self.name)?;
            properties.insert(prop.name.clone(), node);
            if prop.required {
                required.push(Value::String(prop.name.clone()));
            }
        }
        Ok(json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "title": self.name,
            "type": "object",
            "properties": Value::Object(properties),
            "required": required,
        }))
    }

    /// Drop the JSON spell of undefined: every top-level property whose
    /// value is `null` and which the schema does not require is removed,
    /// so an explicitly null (undefined-serialized) key validates as if
    /// it were absent.
    pub fn normalize_undefined(&self, value: &Value) -> Value {
        let Some(object) = value.as_object() else {
            return value.clone();
        };
        let mut normalized = Map::new();
        for (key, entry) in object {
            let undefined_spelled = entry.is_null()
                && !self
                    .props
                    .iter()
                    .any(|prop| prop.required && prop.name == *key);
            if !undefined_spelled {
                normalized.insert(key.clone(), entry.clone());
            }
        }
        Value::Object(normalized)
    }

    /// The direct check of `value` against the declaration. The
    /// undefined normalization runs first; errors name the field and
    /// (for refinements) carry the original reason text. Unknown
    /// properties are allowed (the JSON Schema default; the span's
    /// `attrs` and the factory's forward-compatible tables ride them).
    pub fn validate(&self, value: &Value) -> Result<(), SchemaError> {
        let normalized = self.normalize_undefined(value);
        let Some(object) = normalized.as_object() else {
            return Err(SchemaError::Mismatch {
                schema: self.name.clone(),
                field: "(root)".to_string(),
                reason: "an object is required".to_string(),
            });
        };
        for prop in &self.props {
            match object.get(&prop.name) {
                None => {
                    if prop.required {
                        return Err(SchemaError::Mismatch {
                            schema: self.name.clone(),
                            field: prop.name.clone(),
                            reason: "the required property is missing".to_string(),
                        });
                    }
                }
                Some(entry) => {
                    if let Err(reason) = prop.check(entry) {
                        return Err(SchemaError::Mismatch {
                            schema: self.name.clone(),
                            field: prop.name.clone(),
                            reason,
                        });
                    }
                }
            }
        }
        Ok(())
    }
}

impl Rule {
    /// The rule verdict on one property's value: `None` accepts, the
    /// string is the mismatch's reason (the original validator's own
    /// words, for the delegating patterns).
    fn check(&self, value: &Value) -> Option<String> {
        match self {
            Self::Pattern(pattern) => pattern.matches(value),
            Self::Min(bound) => match value.as_i64() {
                Some(number) if number >= *bound => None,
                Some(number) => Some(format!("expects at least {bound} (was {number})")),
                None => Some(format!("expects an integer of at least {bound}")),
            },
            Self::Max(bound) => match value.as_i64() {
                Some(number) if number <= *bound => None,
                Some(number) => Some(format!("expects at most {bound} (was {number})")),
                None => Some(format!("expects an integer of at most {bound}")),
            },
            Self::Named { rule, check } => match check(value) {
                Ok(()) => None,
                Err(reason) => Some(format!("{rule}: {reason}")),
            },
        }
    }
}

// ------------------------------------------------- the production schemas

/// The trace span's shape (ADR-0001 D4, issue #3914): every field the
/// span carries, the span validation consumes this declaration - the
/// direct check and the derived document are the same rules. The `ts`
/// pattern's matcher IS [`crate::span::validate_ts`], the `id` pattern's
/// matcher [`crate::span::is_hex_id`], and `v` is pinned to the reader's
/// known version by the two representable bounds.
pub fn span_shape() -> Schema {
    Schema {
        name: "spiral.span".to_string(),
        props: vec![
            Prop::required("v", Kind::Integer, vec![Rule::Min(1), Rule::Max(1)]),
            Prop::required("id", Kind::String, vec![Rule::Pattern(Pattern::HexId16)]),
            Prop::required(
                "ts",
                Kind::String,
                vec![Rule::Pattern(Pattern::TimestampUtc)],
            ),
            // The work item, string form or `null` for fleet-level spans
            // - the null spell normalizes to absent (issue #3914).
            Prop::optional("item", Kind::String, Vec::new()),
            Prop::optional("run", Kind::Integer, Vec::new()),
            Prop::required("stage", Kind::String, Vec::new()),
            Prop::required("kind", Kind::String, Vec::new()),
            Prop::required("source", Kind::String, Vec::new()),
            Prop::required("factory", Kind::String, Vec::new()),
            Prop::required("attrs", Kind::Object, Vec::new()),
        ],
    }
}

/// The factory definition file's shape (issue #3914): the tables and
/// scalar keys `spiral factory check` gates its raw document against,
/// beside the loader's semantic validation. Kinds and the required core
/// only - the semantic range and cross-field rules stay
/// [`crate::factory::validate`]'s.
pub fn factory_file_shape() -> Schema {
    Schema {
        name: "spiral.factory-file".to_string(),
        props: vec![
            Prop::required("schema", Kind::Integer, Vec::new()),
            Prop::optional("trusted_authors", Kind::Array, Vec::new()),
            Prop::optional("models", Kind::Object, Vec::new()),
            Prop::optional("budgets", Kind::Object, Vec::new()),
            Prop::optional("modes", Kind::Object, Vec::new()),
            Prop::optional("promotion", Kind::Object, Vec::new()),
            Prop::optional("watch", Kind::Object, Vec::new()),
            Prop::optional("improve", Kind::Object, Vec::new()),
            Prop::optional("switch", Kind::Object, Vec::new()),
            Prop::optional("target", Kind::Array, Vec::new()),
        ],
    }
}

/// The invariants file's shape (issue #3914), beside the semantic
/// validation.
pub fn invariants_file_shape() -> Schema {
    Schema {
        name: "spiral.invariants-file".to_string(),
        props: vec![
            Prop::required("schema", Kind::Integer, Vec::new()),
            Prop::optional("ceilings", Kind::Object, Vec::new()),
            Prop::optional("frozen", Kind::Object, Vec::new()),
        ],
    }
}
