//! The published JSON Schema of `spiral.factory.yaml`, derived from the
//! block table, connectors included. It says what a file may hold. What takes more than one place
//! of the file to tell (real steps, questions, names used twice, bounded
//! loops, dead ends) is [`super::check`]'s part.

use super::blocks::{self, Block, Field, Kind, Trigger, COMMON, FACTS, TRIGGERS};
use super::VERSION;
use serde_json::{json, Map, Value};

/// Where the schema lives, so an editor can find it.
pub const ID: &str =
    "https://raw.githubusercontent.com/masoudghanbarii/spiral/master/schemas/spiral.factory.v1.json";
pub const NAME: &str = "^[a-z]([a-z0-9-]{0,62}[a-z0-9])?$";
pub const RECORDED: &str = "^[a-z]([a-z0-9-]{0,62}[a-z0-9])?\\.[a-z]([a-z0-9-]{0,62}[a-z0-9])?$";
pub const SPAN: &str = "^[1-9][0-9]*[smhd]$";
pub const SCOPE: &str = "^scope:[a-z]([a-z0-9-]{0,62}[a-z0-9])?$";
pub const TEMPLATE: &str = "^(own|shared/[a-z]([a-z0-9-]{0,62}[a-z0-9])?)$";

pub fn schema() -> Value {
    let triggers: Vec<Value> = TRIGGERS.iter().map(trigger).collect();
    let steps: Vec<Value> = blocks::blocks().iter().map(step).collect();
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": ID,
        "title": "Spiral factory line",
        "description": "How a project ships software. Secrets are scopes, never values.",
        "type": "object",
        "additionalProperties": false,
        "required": ["version", "name", "trigger", "steps"],
        "properties": {
            "version": { "const": VERSION },
            "name": { "$ref": "#/$defs/name" },
            "template": { "type": "string", "pattern": TEMPLATE },
            "trigger": {
                "anyOf": [
                    { "$ref": "#/$defs/trigger" },
                    { "type": "array", "minItems": 1, "items": { "$ref": "#/$defs/trigger" } }
                ]
            },
            "limits": { "$ref": "#/$defs/limits" },
            "steps": { "type": "array", "minItems": 1, "items": { "$ref": "#/$defs/step" } },
            "layout": {
                "type": "object",
                "additionalProperties": {
                    "type": "array", "minItems": 2, "maxItems": 2, "items": { "type": "integer" }
                }
            },
            "done": {
                "type": "object",
                "additionalProperties": false,
                "required": ["criteria"],
                "properties": {
                    "criteria": {
                        "type": "array",
                        "minItems": 1,
                        "uniqueItems": true,
                        "items": { "$ref": "#/$defs/criterion" }
                    }
                }
            }
        },
        "$defs": {
            "name": { "type": "string", "pattern": NAME },
            "names": {
                "type": "array",
                "minItems": 1,
                "uniqueItems": true,
                "items": { "$ref": "#/$defs/name" }
            },
            "limits": {
                "type": "object",
                "additionalProperties": false,
                "required": ["rounds"],
                "anyOf": [{ "required": ["tokens"] }, { "required": ["minutes"] }],
                "properties": {
                    "rounds": { "type": "integer", "minimum": 1, "maximum": super::check::MAX_ROUNDS },
                    "tokens": { "type": "integer", "minimum": 1, "maximum": super::check::MAX_TOKENS },
                    "minutes": { "type": "integer", "minimum": 1, "maximum": super::check::MAX_MINUTES }
                }
            },
            "criterion": {
                "anyOf": [
                    { "enum": FACTS },
                    {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["name", "when"],
                        "properties": {
                            "name": { "$ref": "#/$defs/name" },
                            "when": { "type": "string", "minLength": 1 }
                        }
                    }
                ]
            },
            "trigger": { "oneOf": triggers },
            "step": { "oneOf": steps }
        }
    })
}

/// The schema as the file in `schemas/` holds it.
pub fn text() -> String {
    format!("{:#}\n", schema())
}

fn trigger(trigger: &Trigger) -> Value {
    let mut object = object(trigger.title, "", trigger.fields.iter());
    object["properties"]["type"] = json!({ "const": trigger.id });
    require(&mut object, &["type"]);
    object
}

fn step(block: &Block) -> Value {
    let mut object = object(block.title, block.about, block.fields.iter().chain(COMMON));
    object["properties"]["id"] = json!({
        "$ref": "#/$defs/name",
        "not": { "const": super::check::DONE }
    });
    object["properties"]["block"] = json!({ "const": block.id });
    require(&mut object, &["id", "block"]);
    match block.id {
        "flow.wait" => {
            object["oneOf"] = json!([
                { "required": ["for"], "not": { "required": ["event"] } },
                { "required": ["event", "timeout"] }
            ]);
        }
        "flow.join" => {
            require(&mut object, &["requires"]);
            object["properties"]["requires"] = json!({ "$ref": "#/$defs/names", "minItems": 2 });
        }
        _ => {}
    }
    object
}

fn object<'a>(title: &str, about: &str, fields: impl Iterator<Item = &'a Field>) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for field in fields {
        properties.insert(field.name.into(), value(field.kind));
        if field.required {
            required.push(Value::from(field.name));
        }
    }
    let mut object = json!({
        "title": title,
        "type": "object",
        "additionalProperties": false,
        "required": required,
        "properties": properties,
    });
    if !about.is_empty() {
        object["description"] = about.into();
    }
    object
}

fn require(object: &mut Value, names: &[&str]) {
    if let Some(required) = object["required"].as_array_mut() {
        required.extend(names.iter().map(|name| Value::from(*name)));
    }
}

fn value(kind: Kind) -> Value {
    match kind {
        Kind::Text => json!({ "type": "string", "minLength": 1 }),
        Kind::When => json!({ "type": "string", "minLength": 1 }),
        Kind::OneOf(_) | Kind::From(_) => json!({ "enum": kind.words() }),
        Kind::Count(most) => json!({ "type": "integer", "minimum": 1, "maximum": most }),
        Kind::Span => json!({ "type": "string", "pattern": SPAN }),
        Kind::Step | Kind::Goes | Kind::Made => json!({ "$ref": "#/$defs/name" }),
        Kind::AllGo | Kind::Needs => json!({ "$ref": "#/$defs/names" }),
        Kind::Recorded => json!({ "type": "string", "pattern": RECORDED }),
        Kind::Cases => json!({
            "type": "object",
            "minProperties": 1,
            "additionalProperties": { "$ref": "#/$defs/name" }
        }),
        Kind::Join => json!({
            "anyOf": [
                { "enum": ["all", "any"] },
                { "type": "integer", "minimum": 1, "maximum": 64 }
            ]
        }),
        Kind::Scopes => json!({
            "type": "array",
            "minItems": 1,
            "uniqueItems": true,
            "items": { "type": "string", "pattern": SCOPE }
        }),
        Kind::Limits => json!({ "$ref": "#/$defs/limits" }),
    }
}
