//! Structural checks for chat tool parameters, not a JSON Schema evaluator.

use serde_json::Value;

pub(super) fn prepare(schema: &mut Value) -> bool {
    schema.get("type").is_none_or(|ty| ty == "object")
        && ["oneOf", "anyOf", "allOf", "not", "enum", "const"]
            .into_iter()
            .all(|key| schema.get(key).is_none())
        && valid(schema)
}

fn valid(schema: &mut Value) -> bool {
    if schema["type"] == "array" && schema.get("items").is_none() {
        return false;
    }
    if let Some(required) = schema.get("required") {
        let Some(names) = required.as_array() else {
            return false;
        };
        let mut seen = std::collections::HashSet::new();
        for name in names {
            let Some(key) = name.as_str() else {
                return false;
            };
            if schema["properties"].get(key).is_none() || !seen.insert(key) {
                return false;
            }
        }
    }
    let Some(fields) = schema.as_object_mut() else {
        return false;
    };
    for (key, value) in fields {
        let ok = match key.as_str() {
            "type" => {
                kind(value)
                    || value
                        .as_array()
                        .is_some_and(|a| !a.is_empty() && a.iter().all(kind))
            }
            "properties" | "patternProperties" | "$defs" | "definitions" => value
                .as_object_mut()
                .is_some_and(|map| map.values_mut().all(valid)),
            // Chat providers expect an object; both forms allow any item.
            "items" if matches!(value, Value::Bool(true)) => {
                *value = serde_json::json!({});
                true
            }
            "items" | "not" => valid(value),
            "additionalProperties" => value.is_boolean() || valid(value),
            "oneOf" | "anyOf" | "allOf" | "prefixItems" => value
                .as_array_mut()
                .is_some_and(|a| !a.is_empty() && a.iter_mut().all(valid)),
            "enum" => value.as_array().is_some_and(|a| !a.is_empty()),
            "$ref" | "description" | "title" | "pattern" | "format" => value.is_string(),
            _ => true,
        };
        if !ok {
            return false;
        }
    }
    true
}

fn kind(value: &Value) -> bool {
    matches!(
        value.as_str(),
        Some("object" | "array" | "string" | "number" | "integer" | "boolean" | "null")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lists_tools_with_unconstrained_array_items() {
        let tool = crate::mcp::protocol::ToolInfo::listed(json!({
            "name": "emulate_function",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "args": {"type": "array", "items": true},
                    "stubs": {"type": "array", "items": true, "default": [{"items": true}]}
                }
            }
        }))
        .unwrap();
        let properties = &tool.input_schema["properties"];
        assert_eq!(properties["args"]["items"], json!({}));
        assert_eq!(properties["stubs"]["items"], json!({}));
        assert_eq!(properties["stubs"]["default"], json!([{"items": true}]));
    }

    #[test]
    fn rejects_bad_shapes_without_rejecting_nested_unions() {
        for mut schema in [
            Value::Null,
            json!(42),
            json!({"type": "array"}),
            json!({"anyOf": [{"type": "object"}]}),
            json!({"properties": []}),
            json!({"properties": {"a": 1}}),
            json!({"properties": {"a": {"type": "str"}}}),
            json!({"properties": {"a": {"type": "array"}}}),
            json!({"properties": {"a": {"items": false}}}),
            json!({"required": "a"}),
            json!({"required": [1]}),
            json!({"required": ["absent"]}),
            json!({"properties": {"a": {}}, "required": ["a", "a"]}),
            json!({"additionalProperties": "false"}),
        ] {
            assert!(!prepare(&mut schema), "{schema}");
        }
        assert!(prepare(&mut json!({
            "properties": {"a": {"type": "array", "items": {
                "anyOf": [{"type": "number"}, {"type": ["string", "null"]}]
            }}},
            "required": ["a"], "additionalProperties": false
        })));
    }
}
