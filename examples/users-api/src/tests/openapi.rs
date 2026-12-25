use hworks::http::Method;
use hworks::serde_json::{Value, json};

use super::start;

async fn served(path: &str) -> Value {
    let app = start().await;
    let res = app.request(Method::GET, path).send().await;
    assert_eq!(res.status(), 200, "{}", res.text());
    res.json()
}

// Every Schema Object of the document.
fn schemas<'a>(value: &'a Value, found: &mut Vec<&'a Value>) {
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                match key.as_str() {
                    "schema" => found.push(value),
                    "schemas" => found.extend(value.as_object().unwrap().values()),
                    _ => schemas(value, found),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|v| schemas(v, found)),
        _ => {}
    }
}

fn references<'a>(value: &'a Value, found: &mut Vec<&'a str>) {
    match value {
        Value::Object(object) => {
            found.extend(object.get("$ref").and_then(Value::as_str));
            object.values().for_each(|v| references(v, found));
        }
        Value::Array(items) => items.iter().for_each(|v| references(v, found)),
        _ => {}
    }
}

// As the framework's own tests check it.
fn assert_valid(document: &Value) {
    let official = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../crates/hworks/tests/fixtures/openapi-3.1-schema.json"
    ));
    let official: Value = hworks::serde_json::from_str(official).unwrap();
    let validator = jsonschema::draft202012::new(&official).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(document)
        .map(|error| format!("{}: {error}", error.instance_path()))
        .collect();
    assert_eq!(errors, Vec::<String>::new());

    // The official schema leaves Schema Objects open, so each is checked as JSON Schema.
    let mut all = Vec::new();
    schemas(document, &mut all);
    assert!(!all.is_empty());
    for schema in all {
        if let Err(error) = jsonschema::draft202012::meta::validate(schema) {
            panic!("{error} in {schema}");
        }
    }
    let mut found = Vec::new();
    references(document, &mut found);
    for reference in found {
        let pointer = reference.strip_prefix('#').unwrap();
        assert!(document.pointer(pointer).is_some(), "{reference}");
    }
    assert_eq!(document["openapi"], "3.1.0");
}

#[track_caller]
fn operation<'a>(document: &'a Value, method: &str, path: &str) -> &'a Value {
    let operation = &document["paths"][path][method];
    assert!(operation.is_object(), "no {method} {path}");
    operation
}

fn statuses(operation: &Value) -> Vec<&str> {
    let responses = operation["responses"].as_object().unwrap();
    responses.keys().map(String::as_str).collect()
}

// Name, place and whether it has to be sent.
fn parameters(operation: &Value) -> Vec<(&str, &str, bool)> {
    let parameters = operation["parameters"].as_array().into_iter().flatten();
    parameters
        .map(|p| {
            (
                p["name"].as_str().unwrap(),
                p["in"].as_str().unwrap(),
                p["required"].as_bool().unwrap_or_default(),
            )
        })
        .collect()
}

// The schema of a body, with the reference followed.
fn schema<'a>(document: &'a Value, holder: &'a Value, content_type: &str) -> &'a Value {
    let schema = &holder["content"][content_type]["schema"];
    match schema["$ref"].as_str() {
        Some(reference) => document.pointer(&reference[1..]).unwrap(),
        None => schema,
    }
}

fn properties(schema: &Value) -> Vec<&str> {
    let properties = schema["properties"].as_object().unwrap();
    properties.keys().map(String::as_str).collect()
}

#[tokio::test]
async fn the_documents_are_valid_openapi_3_1() {
    for path in [
        "/openapi.json",
        "/openapi/release-1.json",
        "/openapi/release-2.json",
    ] {
        assert_valid(&served(path).await);
    }
}

#[tokio::test]
async fn parameters_and_bodies() {
    let document = served("/openapi.json").await;

    let list = operation(&document, "get", "/users");
    assert_eq!(
        parameters(list),
        [("page", "query", false), ("per_page", "query", false)]
    );
    let resend = operation(&document, "post", "/users/{id}/welcome-mail");
    assert_eq!(
        parameters(resend),
        [("id", "path", true), ("Idempotency-Key", "header", true)]
    );

    let register = operation(&document, "post", "/users");
    assert_eq!(parameters(register), [("Idempotency-Key", "header", true)]);
    let body = schema(&document, &register["requestBody"], "application/json");
    assert_eq!(properties(body), ["email", "name", "password"]);
    assert_eq!(body["properties"]["password"]["minLength"], 10);
    assert_eq!(body["properties"]["email"]["format"], "email");

    let upload = operation(&document, "put", "/users/{id}/avatar");
    let body = schema(&document, &upload["requestBody"], "multipart/form-data");
    assert_eq!(properties(body), ["image"]);
    assert_eq!(body["properties"]["image"]["format"], "binary");

    let refresh = operation(&document, "post", "/auth/refresh");
    let body = schema(&document, &refresh["requestBody"], "application/json");
    assert_eq!(properties(body), ["refresh_token", "user_id"]);
}

#[tokio::test]
async fn responses() {
    let document = served("/openapi.json").await;
    let json = "application/json";

    let register = operation(&document, "post", "/users");
    assert_eq!(
        statuses(register),
        ["201", "400", "409", "422", "429", "503"]
    );
    // Both reasons for a 409 are told.
    let conflict = register["responses"]["409"]["description"].as_str();
    let conflict = conflict.unwrap();
    assert!(conflict.contains("already registered"), "{conflict}");
    assert!(register["responses"]["201"]["headers"]["Location"].is_object());
    let body = schema(&document, &register["responses"]["201"], json);
    assert_eq!(properties(body), ["email", "id", "name"]);

    let profile = operation(&document, "get", "/v2/users/{id}");
    let profile = schema(&document, &profile["responses"]["200"], json);
    assert_eq!(profile["properties"]["created_at"]["format"], "date-time");

    let delete = operation(&document, "delete", "/users/{id}");
    assert_eq!(statuses(delete), ["204", "400", "401", "403", "404", "409"]);
    let resend = operation(&document, "post", "/users/{id}/welcome-mail");
    assert_eq!(
        statuses(resend),
        ["202", "400", "401", "403", "409", "422", "429"]
    );
    let events = operation(&document, "get", "/users/events");
    let item = schema(&document, &events["responses"]["200"], "text/event-stream");
    assert_eq!(properties(item), ["change", "user_id"]);
    let avatar = operation(&document, "get", "/users/{id}/avatar");
    let file = schema(
        &document,
        &avatar["responses"]["200"],
        "application/octet-stream",
    );
    assert_eq!(file["format"], "binary");
    let login = operation(&document, "post", "/auth/login");
    let pair = schema(&document, &login["responses"]["200"], json);
    assert!(properties(pair).contains(&"access_token"));
}

#[tokio::test]
async fn security_schemes_and_who_needs_them() {
    let document = served("/openapi.json").await;

    let schemes = &document["components"]["securitySchemes"];
    let kinds: Vec<(&str, &str)> = schemes
        .as_object()
        .unwrap()
        .values()
        .map(|s| {
            let detail = s["scheme"].as_str().or(s["in"].as_str());
            (s["type"].as_str().unwrap(), detail.unwrap())
        })
        .collect();
    assert_eq!(kinds, [("http", "bearer"), ("apiKey", "cookie")]);

    let open = operation(&document, "post", "/auth/login");
    assert!(open["security"].as_array().is_none_or(Vec::is_empty));
    let closed = operation(&document, "get", "/users");
    assert_eq!(closed["security"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn release_documents_hold_their_version_of_a_route() {
    let first = served("/openapi/release-1.json").await;
    let second = served("/openapi/release-2.json").await;
    let main = served("/openapi.json").await;

    assert_eq!(
        operation(&first, "get", "/v1/users/{id}")["operationId"],
        json!("GetUser")
    );
    assert!(first["paths"]["/v2/users/{id}"].is_null());
    for document in [&second, &main] {
        assert_eq!(
            operation(document, "get", "/v2/users/{id}")["operationId"],
            json!("GetUserProfile")
        );
        assert!(document["paths"]["/v1/users/{id}"].is_null());
    }
    // What has no version is in every release.
    for document in [&first, &second, &main] {
        operation(document, "post", "/users");
        operation(document, "delete", "/users/{id}");
    }
}
