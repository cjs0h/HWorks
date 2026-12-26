#![forbid(unsafe_code)]

// Not every test binary uses all of the sample.
#[allow(dead_code)]
mod sample;

use std::collections::BTreeSet;
use std::process::Command;

use aws_lc_rs::digest::{SHA256, SHA384, digest};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hworks::http::Method;
use hworks::prelude::*;
use hworks::serde_json::{Map, Value, json};
use hworks::{Authenticator, RequestHead, SignInScheme};
use sample::{CreateUser, GetUserRequest, ListUsers, app, app_with_forms};

fn document(release: Option<&str>) -> Value {
    let assembled = app_with_forms().assemble();
    assembled.model().openapi_document(release).unwrap()
}

#[track_caller]
fn operation<'a>(document: &'a Value, method: &str, path: &str) -> &'a Value {
    let operation = &document["paths"][path][method];
    assert!(
        operation.is_object(),
        "no {method} {path} in {}",
        document["paths"]
    );
    operation
}

#[track_caller]
fn component<'a>(document: &'a Value, name: &str) -> &'a Value {
    let schema = &document["components"]["schemas"][name];
    assert!(
        !schema.is_null(),
        "no schema {name} in {}",
        document["components"]["schemas"]
    );
    schema
}

fn reference(name: &str) -> Value {
    json!({ "$ref": format!("#/components/schemas/{name}") })
}

fn operation_ids(document: &Value) -> BTreeSet<String> {
    document["paths"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(|item| item.as_object().unwrap().values())
        .map(|operation| operation["operationId"].as_str().unwrap().to_owned())
        .collect()
}

fn keys(value: &Value) -> Vec<&str> {
    let keys = value.as_object().into_iter().flat_map(Map::keys);
    keys.map(String::as_str).collect()
}

fn problem_content() -> Value {
    json!({ "application/problem+json": { "schema": reference("Problem") } })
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

#[track_caller]
fn assert_valid(document: &Value) {
    let official = include_str!("fixtures/openapi-3.1-schema.json");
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
        assert!(pointer.starts_with("/components/schemas/"), "{reference}");
        assert!(
            document.pointer(pointer).is_some(),
            "{reference} is missing"
        );
    }
}

#[track_caller]
fn assert_matches(document: &Value, schema: &Value, instance: &Value) {
    let mut schema = schema.clone();
    schema["components"] = document["components"].clone();
    let validator = jsonschema::draft202012::new(&schema).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(instance)
        .map(|error| format!("{}: {error}", error.instance_path()))
        .collect();
    assert_eq!(errors, Vec::<String>::new(), "{instance}");
}

#[test]
fn the_documents_are_valid_openapi_3_1() {
    for release in [None, Some("release-1"), Some("release-2")] {
        let document = document(release);
        assert_valid(&document);
        assert_eq!(document["openapi"], "3.1.0");
        assert_eq!(
            document["info"],
            json!({ "title": "Sample API", "version": "1.0.0" })
        );
    }
    let mut broken = document(None);
    broken.as_object_mut().unwrap().remove("info");
    let official = include_str!("fixtures/openapi-3.1-schema.json");
    let official: Value = hworks::serde_json::from_str(official).unwrap();
    assert!(!jsonschema::draft202012::is_valid(&official, &broken));
}

#[tokio::test]
async fn the_documents_are_served_to_anonymous_users() {
    let app = TestApp::new(app()).await;
    for (path, release) in [
        ("/openapi.json", None),
        ("/openapi/release-1.json", Some("release-1")),
        ("/openapi/release-2.json", Some("release-2")),
    ] {
        let res = app.request(Method::GET, path).send().await;
        assert_eq!(res.status(), 200, "{path}");
        assert_eq!(res.header("content-type"), Some("application/json"));
        assert_eq!(res.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(res.json(), app.model().openapi_document(release).unwrap());
    }
    let res = app.request(Method::GET, "/openapi/other.json").send().await;
    assert_eq!(res.status(), 404);
    assert_eq!(app.model().openapi_document(Some("other")), None);
}

#[tokio::test]
async fn without_openapi_nothing_is_served() {
    let app = App::new().without_discovery().endpoint::<sample::Health>();
    let app = TestApp::new(app).await;
    for path in ["/openapi.json", "/docs"] {
        let res = app.request(Method::GET, path).send().await;
        assert_eq!(res.status(), 404, "{path}");
    }
    assert_eq!(app.model().openapi_document(None), None);
}

#[test]
fn the_document_needs_no_setting_and_no_start() {
    let app = App::new()
        .without_discovery()
        .openapi("t", "1")
        .jwt(Jwt::hs256(Env("HWORKS_OPENAPI_TEST_UNSET")))
        .service_with::<String, _, _>(|_| async { panic!("nothing is started") })
        .endpoint::<CreateUser>();
    let document = app.assemble().model().openapi_document(None).unwrap();
    assert_eq!(
        document["components"]["securitySchemes"],
        json!({ "bearer": { "type": "http", "scheme": "bearer" } })
    );
}

#[test]
fn operations_take_their_settings_from_the_endpoint() {
    let document = document(None);
    let create = operation(&document, "post", "/users");
    assert_eq!(create["operationId"], "CreateUser");
    assert_eq!(create["summary"], "Create a user");
    assert_eq!(create["description"], "Adds a user to the directory.");
    assert_eq!(create["tags"], json!(["users"]), "the first route segment");
    assert_eq!(create["x-hworks-request"], "CreateUserRequest");
    let login = operation(&document, "post", "/login");
    assert_eq!(login["tags"], json!(["auth"]), "the tag that was set");
    assert_eq!(
        operation(&document, "get", "/v3/stats")["tags"],
        json!(["stats"]),
        "the route, not the versioned path"
    );
    let health = operation(&document, "get", "/health");
    assert_eq!(
        keys(health),
        ["operationId", "responses", "security", "tags"],
        "no input, so no request, parameters or body"
    );
}

// OpenAPI requires a path parameter for every name in braces; the official schema cannot say so.
#[test]
fn every_name_in_a_path_is_a_parameter() {
    let document = document(None);
    for (path, item) in document["paths"].as_object().unwrap() {
        let names: BTreeSet<&str> = path
            .split('{')
            .skip(1)
            .map(|piece| piece.split('}').next().unwrap())
            .collect();
        for operation in item.as_object().unwrap().values() {
            let parameters = operation["parameters"].as_array().into_iter().flatten();
            let declared: BTreeSet<&str> = parameters
                .filter(|p| p["in"] == "path")
                .map(|p| p["name"].as_str().unwrap())
                .collect();
            assert_eq!(names, declared, "{path}");
        }
    }
    assert!(
        document["paths"]["/files/{path}"].is_object(),
        "a wildcard is written like any parameter"
    );
}

#[test]
fn request_fields_become_parameters_and_claims_are_left_out() {
    let document = document(None);
    let number = json!({ "type": "integer", "format": "uint64", "minimum": 0 });
    let text = json!({ "type": "string" });
    let flag = json!({ "type": "boolean" });
    assert_eq!(
        operation(&document, "get", "/users/{id}")["parameters"],
        json!([
            { "name": "id", "in": "path", "required": true, "schema": number },
            { "name": "x-tenant-id", "in": "header", "required": true, "schema": text,
              "x-hworks-name": "tenantId" },
            { "name": "includeDeleted", "in": "query", "required": false, "schema": flag },
        ])
    );
    assert_eq!(
        operation(&document, "get", "/orgs/{org_id}/members")["parameters"],
        json!([
            { "name": "org_id", "in": "path", "required": true, "schema": number,
              "x-hworks-name": "orgId" },
        ])
    );

    let list = operation(&document, "get", "/users");
    assert_eq!(
        list["parameters"],
        json!([
            { "name": "page", "in": "query", "required": false,
              "schema": { "type": "integer", "format": "uint32", "minimum": 0 } },
            { "name": "tag", "in": "query", "required": false,
              "schema": { "type": "array", "items": text, "default": [] } },
            { "name": "role", "in": "query", "required": false, "schema": reference("Role") },
            { "name": "active", "in": "query", "required": true, "schema": flag },
        ])
    );
    assert_eq!(list.get("requestBody"), None);

    let update = operation(&document, "put", "/users/{id}");
    assert_eq!(
        update["parameters"],
        json!([
            { "name": "id", "in": "path", "required": true, "schema": number },
            { "name": "dryRun", "in": "query", "required": false, "schema": flag },
            { "name": "x-request-id", "in": "header", "required": false, "schema": text,
              "x-hworks-name": "requestId" },
        ])
    );
    let address = json!({ "anyOf": [reference("AddressInput"), { "type": "null" }] });
    assert_eq!(
        update["requestBody"],
        json!({
            "required": false,
            "content": { "application/json": { "schema": {
                "type": "object",
                "properties": {
                    "address": address,
                    "displayName": { "type": ["string", "null"] },
                },
            } } },
        })
    );

    let text = document.to_string();
    assert!(!text.contains("callerId") && !text.contains("caller_id"));
}

#[test]
fn a_request_that_is_all_body_is_a_component() {
    let document = document(None);
    assert_eq!(
        operation(&document, "post", "/users")["requestBody"],
        json!({
            "required": true,
            "content": { "application/json": { "schema": reference("CreateUserRequest") } },
        })
    );
    let request = component(&document, "CreateUserRequest");
    assert_eq!(request["required"], json!(["name", "email"]));
    assert_eq!(
        request["properties"]["name"],
        json!({ "type": "string", "minLength": 2, "maxLength": 50 }),
        "validation rules reach the document"
    );
    assert_eq!(request["properties"]["email"]["format"], "email");
}

#[test]
fn form_requests_use_the_form_content_types() {
    let document = document(None);
    let body = |path: &str| {
        let content = &operation(&document, "post", path)["requestBody"]["content"];
        content.clone()
    };
    assert_eq!(
        body("/signup"),
        json!({ "application/x-www-form-urlencoded": { "schema": reference("SignUpRequest") } })
    );
    assert_eq!(
        component(&document, "SignUpRequest")["properties"],
        json!({
            "name": { "type": "string" },
            "age": { "type": "integer", "format": "uint32", "minimum": 0 },
            "news": { "type": "boolean" },
        }),
        "a form cannot send null"
    );

    let file = json!({ "type": "string", "format": "binary" });
    assert_eq!(
        body("/users/{id}/avatar"),
        json!({ "multipart/form-data": { "schema": {
            "type": "object",
            "properties": {
                "caption": { "type": "string" },
                "image": file,
                "thumbnail": file,
                "extras": { "type": "array", "items": file },
                "meta": reference("ImageMeta"),
            },
            "required": ["image", "extras"],
        } } })
    );
    assert_eq!(
        body("/imports"),
        json!({ "multipart/form-data": { "schema": reference("ImportRowsRequest") } })
    );
    assert_eq!(
        component(&document, "ImportRowsRequest")["properties"]["upload"],
        json!({ "type": "array", "items": file })
    );
}

#[test]
fn each_response_shape_is_described() {
    let document = document(None);
    let success = |method: &str, path: &str, status: &str| {
        operation(&document, method, path)["responses"][status].clone()
    };
    let json_of = |schema: Value| json!({ "application/json": { "schema": schema } });

    let created = success("post", "/users", "201");
    assert_eq!(created["content"], json_of(reference("User")));
    assert_eq!(
        created["headers"],
        json!({ "Location": {
            "description": "Where the new resource is",
            "schema": { "type": "string" },
        } })
    );
    assert_eq!(
        success("get", "/users", "200")["content"],
        json_of(json!({ "type": "array", "items": reference("User") }))
    );
    assert_eq!(
        success("post", "/orders", "202")["content"],
        json_of(reference("Order"))
    );
    assert_eq!(
        success("get", "/health", "200")["content"],
        json_of(json!({ "type": "string" }))
    );
    assert_eq!(
        success("delete", "/users/{id}", "204"),
        json!({ "description": "No Content" })
    );
    assert_eq!(success("get", "/go", "200"), json!({ "description": "OK" }));
    assert_eq!(
        success("get", "/prices/{symbol}/stream", "200")["content"],
        json!({ "text/event-stream": { "schema": reference("PriceTick") } })
    );
    assert_eq!(
        success("get", "/files/{path}", "200")["content"],
        json!({ "application/octet-stream": {
            "schema": { "type": "string", "format": "binary" },
        } })
    );
}

#[test]
fn standard_and_declared_errors_are_problems() {
    let document = document(None);
    let answers =
        |method: &str, path: &str| operation(&document, method, path)["responses"].clone();

    let create = answers("post", "/users");
    assert_eq!(keys(&create), ["201", "400", "401", "403", "409"]);
    for status in ["400", "401", "403", "409"] {
        assert_eq!(create[status]["content"], problem_content(), "{status}");
    }
    assert_eq!(create["400"]["description"], "Bad Request");
    assert_eq!(create["409"]["description"], "The email is taken");
    assert_eq!(keys(&answers("get", "/health")), ["200"]);
    assert_eq!(keys(&answers("post", "/login")), ["200", "400"]);
    assert_eq!(
        answers("get", "/users/{id}")["404"],
        json!({ "description": "No such user", "content": problem_content() })
    );
    assert_eq!(
        answers("get", "/go")["302"],
        json!({ "description": "Goes elsewhere" }),
        "a redirect has no problem body"
    );
    let problem = component(&document, "Problem");
    assert_eq!(
        problem["required"],
        json!(["type", "title", "status", "code"])
    );
}

#[test]
fn security_follows_the_sign_in_methods() {
    let document = document(None);
    assert_eq!(
        document["components"]["securitySchemes"],
        json!({
            "bearer": { "type": "http", "scheme": "bearer" },
            "cookie": { "type": "apiKey", "in": "cookie", "name": "__Host-hworks-auth" },
        })
    );
    assert_eq!(
        operation(&document, "post", "/users")["security"],
        json!([{ "bearer": [] }, { "cookie": [] }])
    );
    assert_eq!(
        operation(&document, "get", "/health")["security"],
        json!([])
    );

    let open = App::new()
        .without_discovery()
        .openapi("t", "1")
        .endpoint::<sample::Health>();
    let open = open.assemble().model().openapi_document(None).unwrap();
    assert_eq!(open["components"]["securitySchemes"], json!({}));
    assert_valid(&open);
}

#[test]
fn a_feature_can_require_a_header() {
    let document = document(None);
    assert_eq!(
        operation(&document, "post", "/orders")["parameters"],
        json!([{
            "name": "Idempotency-Key", "in": "header", "required": true,
            "schema": { "type": "string", "maxLength": 256 },
        }])
    );
}

#[test]
fn an_idempotent_endpoint_documents_its_refusals() {
    let document = document(None);
    let responses = &operation(&document, "post", "/orders")["responses"];
    assert_eq!(keys(responses), ["202", "400", "401", "403", "409", "422"]);
    for (status, description) in [
        (
            "409",
            "A request with this Idempotency-Key is still running",
        ),
        (
            "422",
            "The Idempotency-Key was used for a different request",
        ),
    ] {
        assert_eq!(
            responses[status],
            json!({ "description": description, "content": problem_content() })
        );
    }
}

#[test]
fn a_rate_limited_endpoint_documents_429() {
    let document = document(None);
    let responses = &operation(&document, "get", "/orgs/{org_id}/members")["responses"];
    assert_eq!(keys(responses), ["200", "400", "401", "403", "429"]);
    assert_eq!(
        responses["429"],
        json!({ "description": "Too many requests", "content": problem_content() })
    );
}

// The upload, stream and file types of HWorks pass every startup check together.
#[tokio::test]
async fn the_sample_with_uploads_starts_and_serves_the_same_document() {
    let app = TestApp::new(app_with_forms()).await;
    let res = app.request(Method::GET, "/openapi.json").send().await;
    assert_eq!(res.status(), 200);
    assert_eq!(res.json(), document(None));
}

mod keyed {
    use hworks::RequiredHeaders;
    use hworks::prelude::*;

    #[request]
    pub struct KeyedRequest {
        #[header("idempotency-key")]
        pub key: Option<String>,
    }

    #[endpoint]
    pub struct Keyed;

    impl Endpoint for Keyed {
        type Request = KeyedRequest;
        type Response = NoContent;

        fn configure(c: &mut Config<Self>) {
            c.post("/keyed").allow_anonymous();
            c.extensions_mut()
                .get_or_default::<RequiredHeaders>()
                .add("Idempotency-Key", 256);
        }

        async fn handle(&self, _: KeyedRequest) -> Result<NoContent> {
            Ok(NoContent)
        }
    }

    #[endpoint]
    pub struct Bare;

    impl Endpoint for Bare {
        type Request = ();
        type Response = NoContent;

        fn configure(c: &mut Config<Self>) {
            c.post("/bare").allow_anonymous();
            c.extensions_mut()
                .get_or_default::<RequiredHeaders>()
                .add("Idempotency-Key", 256);
        }

        async fn handle(&self, _: ()) -> Result<NoContent> {
            Ok(NoContent)
        }
    }
}

#[test]
fn a_required_header_is_listed_once() {
    let app = App::new()
        .without_discovery()
        .openapi("t", "1")
        .endpoint::<keyed::Keyed>()
        .endpoint::<keyed::Bare>();
    let document = app.assemble().model().openapi_document(None).unwrap();
    assert_valid(&document);
    assert_eq!(
        operation(&document, "post", "/keyed")["parameters"],
        json!([{
            "name": "idempotency-key", "in": "header", "required": true,
            "schema": { "type": "string" }, "x-hworks-name": "key",
        }]),
        "the request's own field stands for the header"
    );
    let bare = operation(&document, "post", "/bare");
    assert_eq!(bare["parameters"][0]["name"], "Idempotency-Key");
    assert_eq!(bare.get("x-hworks-request"), None);
    assert_eq!(keys(&bare["responses"]), ["204", "400"]);
}

#[test]
fn the_main_document_lists_the_newest_version_of_each_route() {
    let listed = |release: Option<&str>| {
        let document = document(release);
        let paths = keys(&document["paths"]);
        let paths = paths.into_iter().filter(|p| p.starts_with("/v"));
        paths.map(str::to_owned).collect::<Vec<_>>()
    };
    // `/reports` is deprecated at 3, the highest version of the application.
    assert_eq!(listed(None), ["/v3/stats"]);
    assert_eq!(listed(Some("release-1")), ["/v1/reports", "/v1/stats"]);
    assert_eq!(listed(Some("release-2")), ["/v1/stats", "/v2/reports"]);

    let first = document(Some("release-1"));
    let ids = operation_ids(&first);
    assert!(ids.contains("ReportsV1") && ids.contains("StatsV1"));
    assert!(
        ids.contains("Health"),
        "unversioned routes are in every release"
    );
    assert!(!ids.contains("ReportsV2") && !ids.contains("StatsV3"));
}

macro_rules! versioned {
    ($name:ident, $route:literal, $request:ty, |$c:ident| $configure:expr) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = $request;
            type Response = NoContent;

            fn configure($c: &mut Config<Self>) {
                $c.delete($route).allow_anonymous();
                let _ = $configure;
            }

            async fn handle(&self, _: $request) -> Result<NoContent> {
                Ok(NoContent)
            }
        }
    };
}

#[request]
pub struct ById {
    pub id: u32,
}

#[request]
pub struct ByKey {
    pub key: u32,
}

versioned!(Unversioned, "/things/{id}", ById, |c| c.unversioned());
versioned!(Renamed, "/things/{key}", ByKey, |c| c.version(2));
versioned!(Gone, "/others", (), |c| c.version(1).deprecate_at(1));
versioned!(Later, "/later", (), |c| c.version(2));

#[test]
fn a_route_is_one_route_whatever_its_parameters_are_called() {
    let app = App::new()
        .without_discovery()
        .openapi("t", "1")
        .openapi_release("zero", 0)
        .openapi_release("one", 1)
        .endpoint::<Unversioned>()
        .endpoint::<Renamed>()
        .endpoint::<Gone>()
        .endpoint::<Later>();
    let assembled = app.assemble();
    let ids = |release| {
        operation_ids(&assembled.model().openapi_document(release).unwrap())
            .into_iter()
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(None), ["Later", "Renamed"]);
    assert_eq!(ids(Some("zero")), ["Unversioned"]);
    assert_eq!(ids(Some("one")), ["Unversioned"]);
}

#[test]
fn routes_added_by_hand_are_not_listed() {
    let document = document(None);
    for path in ["/internal/ping", "/openapi.json", "/docs"] {
        assert_eq!(document["paths"].get(path), None, "{path}");
    }
}

mod billing {
    use hworks::prelude::*;

    #[endpoint]
    pub struct Create;

    impl Endpoint for Create {
        type Request = ();
        type Response = NoContent;

        fn configure(c: &mut Config<Self>) {
            c.post("/invoices").allow_anonymous();
        }

        async fn handle(&self, _: ()) -> Result<NoContent> {
            Ok(NoContent)
        }
    }
}

mod shipping {
    use hworks::prelude::*;

    #[endpoint]
    pub struct Create;

    impl Endpoint for Create {
        type Request = ();
        type Response = NoContent;

        fn configure(c: &mut Config<Self>) {
            c.post("/parcels").allow_anonymous();
        }

        async fn handle(&self, _: ()) -> Result<NoContent> {
            Ok(NoContent)
        }
    }
}

#[test]
fn check_22_two_endpoints_with_one_type_name() {
    let app = || {
        App::new()
            .without_discovery()
            .endpoint::<billing::Create>()
            .endpoint::<shipping::Create>()
    };
    assert_eq!(app().assemble().problems(), Vec::<String>::new());
    assert_eq!(
        app().openapi("t", "1").assemble().problems(),
        [
            "`openapi::billing::Create` and `openapi::shipping::Create` are both named `Create`, \
          which OpenAPI uses as the operation id: rename one of them"
        ]
    );
}

#[test]
fn a_release_needs_the_main_document_and_a_plain_name() {
    let app = App::new().without_discovery().openapi_release("one", 1);
    assert_eq!(
        app.assemble().problems(),
        ["App::openapi_release needs the main document: call App::openapi(title, version)"]
    );
    for name in ["", "a/b", "{x}"] {
        let app = App::new()
            .without_discovery()
            .openapi("t", "1")
            .openapi_release(name, 1);
        assert_eq!(
            app.assemble().problems(),
            [format!(
                "App::openapi_release(\"{name}\", ..): name the release with letters, digits, \
                 `.`, `_` or `-`"
            )]
        );
    }
}

#[tokio::test]
async fn calling_again_replaces_the_values() {
    let app = App::new()
        .without_discovery()
        .openapi_release("one", 0)
        .openapi("Old", "1")
        .openapi("New", "2")
        .openapi_release("one", 1)
        .endpoint::<sample::ReportsV1>();
    let app = TestApp::new(app).await;
    let res = app.request(Method::GET, "/openapi/one.json").send().await;
    let document = res.json();
    assert_eq!(document["info"], json!({ "title": "New", "version": "2" }));
    assert!(document["paths"]["/v1/reports"].is_object());
}

mod flattened {
    use std::collections::HashMap;

    use hworks::prelude::*;

    macro_rules! endpoint {
        ($name:ident, $request:ty, $method:ident $route:literal) => {
            #[endpoint]
            pub struct $name;

            impl Endpoint for $name {
                type Request = $request;
                type Response = NoContent;

                fn configure(c: &mut Config<Self>) {
                    c.$method($route).allow_anonymous();
                }

                async fn handle(&self, _: $request) -> Result<NoContent> {
                    Ok(NoContent)
                }
            }
        };
    }

    #[dto]
    #[serde(tag = "kind")]
    pub enum Filter {
        ByAge { age: u32 },
        ByName { name: String },
    }

    #[dto]
    pub struct Nested {
        #[serde(flatten)]
        pub filter: Filter,
    }

    #[dto]
    pub struct Paging {
        pub page: Option<u32>,
    }

    #[request]
    pub struct SearchRequest {
        pub q: Option<String>,
        #[serde(flatten)]
        pub filter: Filter,
    }

    #[request]
    pub struct ExtrasRequest {
        #[serde(flatten)]
        pub extras: HashMap<String, String>,
    }

    #[request]
    pub struct DeepRequest {
        #[serde(flatten)]
        pub nested: Nested,
    }

    #[request]
    pub struct PagedRequest {
        #[serde(flatten)]
        pub paging: Paging,
    }

    #[request]
    pub struct RunRequest {
        pub id: u32,
        #[serde(flatten)]
        pub filter: Filter,
    }

    #[request]
    pub struct OnlyRequest {
        #[serde(flatten)]
        pub filter: Filter,
    }

    #[request]
    pub struct TagsRequest {
        #[serde(flatten)]
        pub tags: HashMap<String, String>,
    }

    endpoint!(Search, SearchRequest, get "/search");
    endpoint!(Extras, ExtrasRequest, delete "/extras");
    endpoint!(Deep, DeepRequest, get "/deep");
    endpoint!(Paged, PagedRequest, get "/paged");
    endpoint!(Run, RunRequest, post "/run/{id}");
    endpoint!(Only, OnlyRequest, post "/only");
    endpoint!(Tags, TagsRequest, post "/tags");

    #[request]
    pub struct AnyRequest {
        #[serde(flatten)]
        pub anything: hworks::serde_json::Value,
    }

    endpoint!(Any, AnyRequest, get "/any");
    endpoint!(DeletedAny, AnyRequest, delete "/any");
}

#[test]
fn an_arbitrary_value_read_from_a_query_is_a_startup_problem() {
    let assembled = App::new()
        .without_discovery()
        .openapi("t", "1")
        .endpoint::<flattened::Any>()
        .endpoint::<flattened::DeletedAny>()
        .assemble();
    let problem = |endpoint: &str| {
        format!(
            "`{endpoint}`: the field `anything` of `AnyRequest` is a flattened map, which cannot \
             be read from the query string: use ordinary fields, or send the request as JSON"
        )
    };
    assert_eq!(
        assembled.problems(),
        [problem("Any"), problem("DeletedAny")]
    );
}

// `Option<Value>` cannot be flattened at all, so no startup check ever meets one: this stops
// compiling if it ever can.
#[test]
fn an_optional_arbitrary_value_cannot_be_flattened() {
    trait Refused<Marker> {
        fn refused() {}
    }
    impl<T> Refused<()> for T {}
    impl<T: hworks::__private::Flatten> Refused<u8> for T {}
    <Option<hworks::serde_json::Value> as Refused<_>>::refused();
}

#[test]
fn a_query_that_cannot_be_described_is_a_startup_problem() {
    let app = || {
        App::new()
            .without_discovery()
            .endpoint::<flattened::Search>()
            .endpoint::<flattened::Extras>()
            .endpoint::<flattened::Deep>()
            .endpoint::<flattened::Paged>()
    };
    let problem = |endpoint: &str, field: &str, request: &str, what: &str| {
        format!(
            "`{endpoint}`: the field `{field}` of `{request}` is a flattened {what}, which cannot \
             be read from the query string: use ordinary fields, or send the request as JSON"
        )
    };
    let expected = [
        problem("Deep", "filter", "DeepRequest", "enum"),
        problem("Extras", "extras", "ExtrasRequest", "map"),
        problem("Search", "filter", "SearchRequest", "enum"),
    ];
    // Binding refuses them itself, whether or not there is a document.
    assert_eq!(app().assemble().problems(), expected);

    let assembled = app().openapi("t", "1").assemble();
    assert_eq!(assembled.problems(), expected);
    let document = assembled.model().openapi_document(None).unwrap();
    assert_eq!(
        operation(&document, "get", "/paged")["parameters"][0]["name"],
        "page",
        "a flattened struct is described field by field"
    );
}

#[tokio::test]
async fn a_body_is_required_when_leaving_it_out_is_refused() {
    let app = App::new()
        .without_discovery()
        .openapi("t", "1")
        .endpoint::<flattened::Run>()
        .endpoint::<flattened::Only>()
        .endpoint::<flattened::Tags>();
    let app = TestApp::new(app).await;
    let document = app.model().openapi_document(None).unwrap();
    assert_valid(&document);

    for (path, sent, required) in [
        ("/run/{id}", "/run/1", true),
        ("/only", "/only", true),
        ("/tags", "/tags", false),
    ] {
        let body = &operation(&document, "post", path)["requestBody"];
        assert_eq!(body["required"], required, "{path}");
        let res = app.request(Method::POST, sent).send().await;
        let status = if required { 400 } else { 204 };
        assert_eq!(res.status(), status, "{path}: {}", res.text());
    }

    let run = &operation(&document, "post", "/run/{id}")["requestBody"];
    let schema = &run["content"]["application/json"]["schema"];
    assert_eq!(schema["oneOf"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        schema.get("properties"),
        None,
        "nothing but the choice is in the body"
    );
    assert_matches(&document, schema, &json!({ "kind": "ByAge", "age": 4 }));
    let only = component(&document, "OnlyRequest");
    assert_eq!(only["oneOf"].as_array().map(Vec::len), Some(2));
}

struct ApiKey;

impl Authenticator for ApiKey {
    const HEADER: &'static str = "x-api-key";

    fn scheme(&self) -> SignInScheme {
        SignInScheme::Custom("api-key".into())
    }

    fn applies(&self, _: &RequestHead) -> bool {
        true
    }

    async fn authenticate(&self, _: &RequestHead) -> Result<Option<Principal>> {
        Ok(None)
    }
}

struct Signed(&'static str);

impl Authenticator for Signed {
    fn scheme(&self) -> SignInScheme {
        SignInScheme::Custom(self.0.into())
    }

    fn applies(&self, _: &RequestHead) -> bool {
        true
    }

    async fn authenticate(&self, _: &RequestHead) -> Result<Option<Principal>> {
        Ok(None)
    }
}

#[test]
fn a_custom_sign_in_is_a_key_in_the_header_it_declares() {
    let base = || {
        App::new()
            .without_discovery()
            .openapi("t", "1")
            .endpoint::<sample::DeleteUser>()
    };
    let key = |header: &str| json!({ "type": "apiKey", "in": "header", "name": header });
    let described = |app: App| {
        let document = app.assemble().model().openapi_document(None).unwrap();
        assert_valid(&document);
        let security = operation(&document, "delete", "/users/{id}")["security"].clone();
        (security, document["components"]["securitySchemes"].clone())
    };

    let (security, schemes) = described(base().authenticator(ApiKey));
    assert_eq!(security, json!([{ "api-key": [] }]));
    assert_eq!(schemes, json!({ "api-key": key("x-api-key") }));

    let later = SignInScheme::Custom("later".into());
    let (_, schemes) = described(base().authenticator_with(later, |_| Ok(ApiKey)));
    assert_eq!(schemes, json!({ "later": key("x-api-key") }));

    let (security, schemes) = described(
        base()
            .jwt(Jwt::hs256("a-secret-for-tests-that-is-long-enough"))
            .authenticator(Signed("bearer"))
            .authenticator(Signed("signed request")),
    );
    assert_eq!(
        security,
        json!([{ "bearer": [] }, { "bearer2": [] }, { "signed_request": [] }])
    );
    assert_eq!(
        schemes,
        json!({
            "bearer": { "type": "http", "scheme": "bearer" },
            "bearer2": key("authorization"),
            "signed_request": key("authorization"),
        })
    );
}

#[tokio::test]
async fn the_document_is_built_once_and_revalidated_by_its_tag() {
    let app = TestApp::new(app()).await;
    let get = |tag: Option<String>| {
        let request = app.request(Method::GET, "/openapi.json");
        match tag {
            Some(tag) => request.header("if-none-match", &tag),
            None => request,
        }
        .send()
    };
    let first = get(None).await;
    let second = get(None).await;
    assert_eq!(
        first.bytes().as_ptr(),
        second.bytes().as_ptr(),
        "every answer shares the bytes"
    );
    assert_eq!(first.header("cache-control"), Some("no-cache"));
    let tag = first.header("etag").unwrap().to_owned();
    assert!(tag.starts_with('"') && tag.ends_with('"'), "{tag}");

    for sent in [
        tag.clone(),
        format!("W/{tag}"),
        format!("\"old\", {tag}"),
        "*".to_owned(),
    ] {
        let res = get(Some(sent.clone())).await;
        assert_eq!(res.status(), 304, "{sent}");
        assert_eq!(res.bytes(), b"", "{sent}");
        assert_eq!(res.header("etag"), Some(tag.as_str()));
        assert_eq!(res.header("cache-control"), Some("no-cache"));
    }
    let res = get(Some("\"old\"".to_owned())).await;
    assert_eq!(res.status(), 200);
    assert_eq!(res.bytes(), first.bytes());

    let head = app.request(Method::HEAD, "/openapi.json").send().await;
    assert_eq!(head.status(), 200);
    assert_eq!(head.header("etag"), Some(tag.as_str()));
    assert_eq!(head.bytes(), b"");

    let release = app
        .request(Method::GET, "/openapi/release-1.json")
        .send()
        .await;
    assert_ne!(release.header("etag"), Some(tag.as_str()));
}

versioned!(Zeroth, "/v", (), |c| c.version(0));
versioned!(Plain, "/v", (), |c| c.unversioned());
versioned!(Braces, "/lit/{{x}}", (), |c| c);

#[test]
fn a_versioned_endpoint_is_newer_than_an_unversioned_one() {
    let app = App::new()
        .without_discovery()
        .openapi("t", "1")
        .endpoint::<Plain>()
        .endpoint::<Zeroth>();
    let document = app.assemble().model().openapi_document(None).unwrap();
    assert_eq!(operation_ids(&document), ["Zeroth".to_owned()].into());
}

#[test]
fn a_literal_brace_in_a_route_is_a_startup_problem() {
    let app = || App::new().without_discovery().endpoint::<Braces>();
    assert_eq!(app().assemble().problems(), Vec::<String>::new());
    assert_eq!(
        app().openapi("t", "1").assemble().problems(),
        [
            "`Braces`: the route `/lit/{{x}}` has a literal brace, which OpenAPI reads as a \
             parameter: choose a path without braces"
        ]
    );
}

#[endpoint]
struct Waiting;

impl Endpoint for Waiting {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/waiting")
            .allow_anonymous()
            .responds(204, "nothing yet");
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok(String::new())
    }
}

#[test]
fn a_second_success_status_is_told_with_the_first() {
    let app = App::new()
        .without_discovery()
        .openapi("t", "1")
        .endpoint::<Waiting>();
    let document = app.assemble().model().openapi_document(None).unwrap();
    let answers = &operation(&document, "get", "/waiting")["responses"];
    assert_eq!(keys(answers), ["200"]);
    assert_eq!(answers["200"]["description"], "OK; 204: nothing yet");
}

#[tokio::test]
async fn real_responses_match_the_document() {
    let app = TestApp::new(app()).await;
    let document = app.model().openapi_document(None).unwrap();
    let user = app.as_user(Principal::new("u").role("admin"));
    let schema = |method: &str, path: &str, status: &str, content: &str| {
        operation(&document, method, path)["responses"][status]["content"][content]["schema"]
            .clone()
    };

    let res = user
        .call::<sample::GetUser>(GetUserRequest {
            id: 7,
            tenant_id: "acme".into(),
            caller_id: String::new(),
            include_deleted: None,
        })
        .await;
    let found = schema("get", "/users/{id}", "200", "application/json");
    assert_eq!(res.status(), 200);
    assert_matches(&document, &found, &user_json(&app, 7).await);

    let res = user
        .call::<ListUsers>(sample::ListUsersRequest {
            page: None,
            tag: vec![],
            role: None,
            active: true,
        })
        .await;
    assert_eq!(res.status(), 200);
    assert_eq!(res.body().len(), 1);

    let res = user
        .request(Method::POST, "/users")
        .json(&json!({}))
        .send()
        .await;
    assert_eq!(res.status(), 400);
    let problem = schema("post", "/users", "400", "application/problem+json");
    assert_matches(&document, &problem, &res.json());
    let res = app.request(Method::GET, "/users").send().await;
    assert_eq!(res.status(), 401);
    let problem = schema("get", "/users", "401", "application/problem+json");
    assert_matches(&document, &problem, &res.json());
}

async fn user_json(app: &TestApp, id: u64) -> Value {
    let res = app
        .as_user(Principal::new("u"))
        .request(Method::GET, format!("/users/{id}"))
        .header("x-tenant-id", "acme")
        .send()
        .await;
    res.json()
}

#[tokio::test]
async fn the_documentation_page_loads_one_pinned_viewer() {
    let app = TestApp::new(app()).await;
    let res = app.request(Method::GET, "/docs").send().await;
    assert_eq!(res.status(), 200);
    assert_eq!(res.header("content-type"), Some("text/html; charset=utf-8"));
    assert_eq!(res.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(res.header("referrer-policy"), Some("no-referrer"));
    let page = res.text();

    let sources: Vec<&str> = page.split("https://").skip(1).collect();
    assert_eq!(sources.len(), 2, "{page}");
    for source in sources {
        let address = source.split('"').next().unwrap();
        assert!(
            address.starts_with("cdn.jsdelivr.net/npm/swagger-ui-dist@5.36.0/"),
            "{address}"
        );
        let tag = source.split('>').next().unwrap();
        assert!(tag.contains("integrity=\"sha384-"), "{tag}");
        assert!(tag.contains("crossorigin=\"anonymous\""), "{tag}");
    }
    assert!(page.contains("url: \"openapi.json\""));

    let inline = page.split("<script>").nth(1).unwrap();
    let inline = inline.split("</script>").next().unwrap();
    let hash = STANDARD.encode(digest(&SHA256, inline.as_bytes()));
    let cdn = "https://cdn.jsdelivr.net/npm/swagger-ui-dist@5.36.0";
    assert_eq!(
        res.header("content-security-policy"),
        Some(
            format!(
                "default-src 'none'; script-src {cdn}/swagger-ui-bundle.js 'sha256-{hash}'; \
                 style-src {cdn}/swagger-ui.css; style-src-attr 'unsafe-inline'; img-src data:; \
                 connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
            )
            .as_str()
        )
    );

    let probe = "/docs?url=https://evil.example/x.json&q=%3Cscript%3E";
    let probed = app
        .request(Method::GET, probe)
        .header("x-forwarded-host", "evil.example")
        .send()
        .await;
    assert_eq!(probed.text(), page);
}

#[test]
#[ignore = "fetches the viewer from the CDN with curl"]
fn the_viewer_hashes_match_the_published_files() {
    let page = include_str!("../src/openapi/docs.rs");
    let mut checked = 0;
    for source in page.split("=\"https://cdn.jsdelivr.net/").skip(1) {
        let (address, rest) = source.split_once('"').unwrap();
        let pinned = rest.split("integrity=\"sha384-").nth(1).unwrap();
        let pinned = pinned.split('"').next().unwrap();
        let address = format!("https://cdn.jsdelivr.net/{address}");
        let file = Command::new("curl")
            .args(["--fail", "--silent", "--show-error", &address])
            .output()
            .unwrap();
        assert!(file.status.success(), "{address}");
        assert_eq!(
            STANDARD.encode(digest(&SHA384, &file.stdout)),
            pinned,
            "{address}"
        );
        checked += 1;
    }
    assert_eq!(checked, 2);
}
