//! The schema of a server's tool as a chat request takes it. A vendor refuses the whole request
//! over one schema, so what a server left unsaid is said, and a tool whose schema cannot go out
//! is left out.
// CEILING: what else a vendor refuses (an `anyOf` at the top, a tuple's `items`) goes out as
// written and fails every request. Upgrade: repair it here once one is met.

use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::data;
use crate::text::template::fill;

static DATA: LazyLock<Data> = data::load!("mcp_schema.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Data {
    named: Vec<String>,
    held: Vec<String>,
    plain: Vec<String>,
    null: Vec<String>,
    text: Text,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    not_object: String,
    not_schema: String,
    elsewhere: String,
}

/// `schema` as the object schema a chat request takes, or why it cannot be one.
pub fn parameters(schema: &Value) -> Result<Value, String> {
    let mut schema = match schema {
        Value::Null => json!({}),
        _ => schema.clone(),
    };
    let object = repaired(&mut schema, "inputSchema")?;
    // A tool without arguments may say no more than that.
    if object.entry("type").or_insert_with(|| json!("object")) != "object" {
        return Err(DATA.text.not_object.clone());
    }
    object.entry("properties").or_insert_with(|| json!({}));
    Ok(schema)
}

/// Repairs `schema`, found under `at`, and those it holds, changing nothing of what they mean.
fn repaired<'a>(schema: &'a mut Value, at: &str) -> Result<&'a mut Map<String, Value>, String> {
    let not_schema = |at: &str| fill(&DATA.text.not_schema, &[("at", at)]);
    if *schema == Value::Bool(true) {
        *schema = json!({});
    }
    let object = schema.as_object_mut().ok_or_else(|| not_schema(at))?;
    object.retain(|key, value| !value.is_null() || DATA.null.contains(key));
    if let Some(to) = object.get("$ref").and_then(Value::as_str)
        && !to.starts_with('#')
    {
        return Err(fill(&DATA.text.elsewhere, &[("to", to)]));
    }
    if is_array(object) {
        object.entry("items").or_insert_with(|| json!({}));
    }
    for keyword in &DATA.named {
        let Some(named) = object.get_mut(keyword) else {
            continue;
        };
        for (name, schema) in named.as_object_mut().ok_or_else(|| not_schema(keyword))? {
            repaired(schema, name)?;
        }
    }
    for keyword in &DATA.held {
        match object.get_mut(keyword) {
            None => {}
            Some(Value::Bool(_)) if DATA.plain.contains(keyword) => {}
            Some(Value::Array(list)) => {
                for schema in list {
                    repaired(schema, keyword)?;
                }
            }
            Some(schema) => {
                repaired(schema, keyword)?;
            }
        }
    }
    Ok(object)
}

fn is_array(schema: &Map<String, Value>) -> bool {
    match schema.get("type") {
        Some(Value::Array(types)) => types.iter().any(|t| t == "array"),
        Some(one) => one == "array",
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_schema_that_says_all_goes_out_as_written() {
        let full = json!({
            "type": "object",
            "properties": {
                "a": {"type": "string", "default": null},
                "list": {"type": "array", "items": {"$ref": "#/$defs/item"}},
                // Arguments may be named as keywords are.
                "items": {"type": "integer"},
                "properties": {"enum": [true, null]},
            },
            "required": ["a"],
            "additionalProperties": false,
            "$defs": {"item": {"type": "object"}},
        });
        assert_eq!(parameters(&full).unwrap(), full);
    }

    #[test]
    fn what_a_server_left_unsaid_is_said() {
        let empty = json!({"type": "object", "properties": {}});
        assert_eq!(parameters(&Value::Null).unwrap(), empty);
        assert_eq!(
            parameters(&json!({"properties": null, "required": null})).unwrap(),
            empty
        );
        let loose = json!({"properties": {
            "any": true,
            "list": {"type": "array"},
            "deep": {"anyOf": [{"type": ["array", "null"]}, {"type": "null"}]},
        }});
        assert_eq!(
            parameters(&loose).unwrap(),
            json!({"type": "object", "properties": {
                "any": {},
                "list": {"type": "array", "items": {}},
                "deep": {"anyOf": [{"type": ["array", "null"], "items": {}}, {"type": "null"}]},
            }})
        );
    }

    #[test]
    fn what_cannot_be_said_for_it_is_refused_with_why() {
        let why = |schema: Value| parameters(&schema).unwrap_err();
        assert!(why(json!({"type": "string"})).contains("not an object"));
        assert!(why(json!({"properties": {"a": "text"}})).contains("`a`"));
        assert!(why(json!({"properties": ["a"]})).contains("`properties`"));
        let far = json!({"properties": {"a": {"$ref": "https://example.com/a.json"}}});
        assert!(why(far).contains("https://example.com/a.json"));
    }
}
