//! What a request of MCP 2026-07-28 and later says of itself in HTTP headers, so that what stands
//! before a server can route it unread: its version, method and name, and the arguments the tool's
//! schema marks with `x-mcp-header`. A server refuses a request whose headers and body differ.

use std::collections::{BTreeMap, BTreeSet};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::Value;

use crate::mcp::protocol::{DATA, VERSION};
use crate::text::template::fill;

const MARK: &str = "x-mcp-header";

/// An argument sent as a header too: where it is in the arguments, and the header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mirrored {
    path: Vec<String>,
    header: String,
}

/// The arguments each tool mirrors, by the tool's name.
pub type Tools = BTreeMap<String, Vec<Mirrored>>;

/// The version `message` says it speaks; `None` for one of the versions with a handshake.
pub fn version(message: &Value) -> Option<&str> {
    message["params"]["_meta"][VERSION].as_str()
}

/// The headers of `message`, which speaks `version`.
pub fn of(message: &Value, version: &str, tools: &Tools) -> Vec<(String, String)> {
    let mut headers = vec![("MCP-Protocol-Version".to_owned(), version.to_owned())];
    let method = message["method"].as_str().unwrap_or_default();
    headers.push(("Mcp-Method".to_owned(), method.to_owned()));
    if let Some(name) = message["params"]["name"].as_str() {
        headers.push(("Mcp-Name".to_owned(), encoded(name)));
        let arguments = &message["params"]["arguments"];
        for Mirrored { path, header } in tools.get(name).into_iter().flatten() {
            let value = match path.iter().fold(arguments, |at, key| &at[key.as_str()]) {
                Value::String(text) => encoded(text),
                value @ (Value::Number(_) | Value::Bool(_)) => value.to_string(),
                _ => continue,
            };
            headers.push((header.clone(), value));
        }
    }
    headers
}

/// `value` as a header can hold it: as it is, or its bytes in base64 and marked so.
fn encoded(value: &str) -> String {
    const OPEN: &str = "=?base64?";
    const CLOSE: &str = "?=";
    let plain = value.bytes().all(|b| matches!(b, b'\t' | b' '..=b'~'))
        && value.trim() == value
        && !(value.starts_with(OPEN) && value.ends_with(CLOSE));
    if plain {
        return value.to_owned();
    }
    format!("{OPEN}{}{CLOSE}", BASE64.encode(value))
}

/// What `schema` marks to be mirrored; `Err` says why its marks cannot be followed.
pub fn mirrored(schema: &Value) -> Result<Vec<Mirrored>, String> {
    let bad = |header: &str| fill(&DATA.text.bad_header, &[("header", header)]);
    let mut found = Vec::new();
    collect(schema, &mut Vec::new(), &mut found);
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (path, header, kind) in found {
        let named = !header.is_empty() && header.bytes().all(is_token);
        let plain = matches!(kind, Some("string" | "integer" | "boolean"));
        if !named || !plain || !seen.insert(header.to_ascii_lowercase()) {
            return Err(bad(header));
        }
        let header = format!("Mcp-Param-{header}");
        out.push(Mirrored { path, header });
    }
    // One that no chain of `properties` leads to stands for no argument in particular.
    match marks(schema) == out.len() {
        true => Ok(out),
        false => Err(bad(MARK)),
    }
}

type Found<'a> = (Vec<String>, &'a str, Option<&'a str>);

fn collect<'a>(schema: &'a Value, path: &mut Vec<String>, found: &mut Vec<Found<'a>>) {
    for (name, schema) in schema["properties"].as_object().into_iter().flatten() {
        path.push(name.clone());
        if let Some(header) = schema[MARK].as_str() {
            found.push((path.clone(), header, schema["type"].as_str()));
        }
        collect(schema, path, found);
        path.pop();
    }
}

/// How many marks `schema` has, wherever they are.
fn marks(schema: &Value) -> usize {
    match schema {
        Value::Object(map) => {
            let here = usize::from(map.get(MARK).is_some_and(Value::is_string));
            here + map.values().map(marks).sum::<usize>()
        }
        Value::Array(items) => items.iter().map(marks).sum(),
        _ => 0,
    }
}

/// What the name of a header may hold (RFC 9110, `tchar`).
fn is_token(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_value_no_header_can_hold_goes_out_in_base64() {
        // The specification's own examples.
        for (value, header) in [
            ("us-west1", "us-west1"),
            ("Hello, 世界", "=?base64?SGVsbG8sIOS4lueVjA==?="),
            (" padded ", "=?base64?IHBhZGRlZCA=?="),
            ("line1\nline2", "=?base64?bGluZTEKbGluZTI=?="),
            ("=?base64?literal?=", "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="),
        ] {
            assert_eq!(encoded(value), header);
        }
    }

    #[test]
    fn a_call_names_its_tool_and_the_arguments_marked_for_it() {
        let schema = json!({"type": "object", "properties": {
            "region": {"type": "string", "x-mcp-header": "Region"},
            "where": {"type": "object", "properties": {
                "row": {"type": "integer", "x-mcp-header": "Row"},
                "dry": {"type": "boolean", "x-mcp-header": "Dry"}}},
            "query": {"type": "string"}}});
        let tools = Tools::from([("sql".to_owned(), mirrored(&schema).unwrap())]);
        let message = json!({"method": "tools/call", "params": {
            "_meta": {VERSION: "2026-07-28"}, "name": "sql",
            "arguments": {"region": "süd", "where": {"row": 7}, "query": "x"}}});
        let said = of(&message, version(&message).unwrap(), &tools);
        let said: Vec<String> = said.iter().map(|(k, v)| format!("{k}: {v}")).collect();
        assert_eq!(
            said,
            [
                "MCP-Protocol-Version: 2026-07-28",
                "Mcp-Method: tools/call",
                "Mcp-Name: sql",
                "Mcp-Param-Region: =?base64?c8O8ZA==?=",
                // `dry` was not given, so it is not said.
                "Mcp-Param-Row: 7",
            ]
        );
    }

    #[test]
    fn marks_that_cannot_be_followed_are_refused() {
        let property = |schema: Value| json!({"type": "object", "properties": {"a": schema}});
        for schema in [
            property(json!({"type": "string", "x-mcp-header": ""})),
            property(json!({"type": "string", "x-mcp-header": "two words"})),
            property(json!({"type": "number", "x-mcp-header": "N"})),
            property(json!({"type": "array", "items": {"type": "string", "x-mcp-header": "N"}})),
            json!({"properties": {"a": {"type": "string", "x-mcp-header": "N"},
                                  "b": {"type": "string", "x-mcp-header": "n"}}}),
        ] {
            assert!(mirrored(&schema).is_err(), "{schema}");
        }
        assert_eq!(mirrored(&Value::Null), Ok(Vec::new()));
    }
}
