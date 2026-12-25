#![allow(dead_code)]

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

const RUNTIME: &str = include_str!("../../src/typescript/runtime.ts");

pub fn runtime_identifiers() -> BTreeSet<String> {
    let mut code = String::new();
    let mut quote = None;
    let mut chars = RUNTIME.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some(end) if c == end => quote = None,
            Some(_) if c == '\\' => {
                chars.next();
            }
            Some(_) => {}
            None if c == '"' || c == '`' => quote = Some(c),
            None => code.push(c),
        }
    }
    code.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
        .filter(|word| word.starts_with(|c: char| c.is_ascii_alphabetic()))
        .chain(["Client", "ReturnType"])
        .map(str::to_owned)
        .collect()
}

pub fn responding_with(schemas: Map<String, Value>) -> Value {
    let properties: Map<String, Value> = schemas
        .keys()
        .map(|name| {
            (
                name.clone(),
                json!({ "$ref": format!("#/components/schemas/{name}") }),
            )
        })
        .collect();
    json!({
        "openapi": "3.1.0",
        "components": { "schemas": schemas },
        "paths": { "/a": { "get": { "operationId": "Get", "responses": { "200": {
            "content": { "application/json": {
                "schema": { "type": "object", "properties": properties }
            } }
        } } } } }
    })
}

pub fn chain(length: usize, link: impl Fn(Value) -> Value) -> Value {
    let mut schemas = Map::new();
    for index in 0..length {
        let next = json!({ "$ref": format!("#/components/schemas/C{}", index + 1) });
        schemas.insert(format!("C{index}"), link(next));
    }
    schemas.insert(format!("C{length}"), json!({ "type": "string" }));
    responding_with(schemas)
}

pub fn chains(length: usize) -> Vec<(&'static str, Value)> {
    vec![
        ("alias", chain(length, |next| next)),
        (
            "union",
            chain(
                length,
                |next| json!({ "anyOf": [next, { "type": "null" }] }),
            ),
        ),
        (
            "intersection",
            chain(
                length,
                |next| json!({ "allOf": [next, { "type": "object", "properties": { "a": {} } }] }),
            ),
        ),
        (
            "property",
            chain(
                length,
                |next| json!({ "type": "object", "properties": { "next": next } }),
            ),
        ),
    ]
}
