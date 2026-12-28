use std::collections::BTreeMap;

use axum::http::StatusCode;
use schemars::generate::{Contract, SchemaSettings};
use schemars::{Schema, SchemaGenerator};
use serde_json::{Map, Value, json};

use super::components::{self, BODY, Definitions, INPUT, OUTPUT, REQUEST, Schemas};
use super::{CallerHeaders, RequiredHeaders, SignInHeaders};
use crate::app::Model;
use crate::auth::SignInScheme;
use crate::binding::{FieldInfo, FieldKind, FieldSource, RequestInfo};
use crate::endpoint::EndpointMeta;
use crate::errors::ErrorFormat;
use crate::services::walk::short_name;
use crate::upload::{Accepts, accepted, is_raw};

struct Draft<'a> {
    endpoint: &'a EndpointMeta,
    operation: Map<String, Value>,
    request: Option<Value>,
    response: Option<Value>,
}

pub(super) fn build(model: &Model, title: &str, version: &str, top: u32) -> (Value, Vec<String>) {
    let mut definitions = Definitions::default();
    let mut output = generator(Contract::Serialize);
    let format = ErrorFormat::of(model);
    let mut problem = (format.schema)(&mut output).to_value();
    let found = components::take(&mut output, OUTPUT, [&mut problem]);
    definitions.add(OUTPUT, found, "the error responses");

    let drafts: Vec<Draft> = listed(model, top)
        .into_iter()
        .map(|endpoint| {
            let info = &endpoint.request;
            let name = &endpoint.name;
            let request = takes_input(info).then(|| {
                let origin = format!("the request of `{name}`");
                let of = |generator: &mut SchemaGenerator| info.schema(generator);
                let (read, _) = describe(&mut definitions, &origin, of);
                // A form's files are described as the file alone, unlike in a definition.
                let mark = if info.form { REQUEST } else { INPUT };
                definitions.add_request(mark, &info.identity, &read, &origin);
                read
            });
            let response = endpoint.response.doc.schema.map(|of| {
                let origin = format!("the response of `{name}`");
                describe(&mut definitions, &origin, of).1
            });
            Draft {
                endpoint,
                operation: Map::new(),
                request,
                response,
            }
        })
        .collect();

    let (schemes, names) = security_schemes(model);
    let of_callers = model.extensions().get::<CallerHeaders>();
    let of_callers = of_callers.map(|all| &all.0[..]).unwrap_or_default();

    let mut bodies = Schemas::new();
    let mut paths = Map::new();
    for draft in drafts {
        let Draft {
            endpoint,
            mut operation,
            request: schema,
            response,
        } = draft;
        let inputs = &definitions.inputs;
        request(
            (endpoint, of_callers),
            schema,
            inputs,
            &mut bodies,
            &mut operation,
        );
        operation.insert("operationId".into(), short_name(endpoint.type_name).into());
        let tags = tags(endpoint);
        if !tags.is_empty() {
            operation.insert("tags".into(), tags.into());
        }
        if let Some(summary) = &endpoint.summary {
            operation.insert("summary".into(), summary.as_str().into());
        }
        if let Some(description) = &endpoint.description {
            operation.insert("description".into(), description.as_str().into());
        }
        operation.insert(
            "responses".into(),
            answers(endpoint, response, format.content_type, &problem).into(),
        );
        if endpoint.access.is_anonymous() {
            operation.insert("security".into(), json!([]));
        } else {
            let taken: Vec<&String> = model
                .sign_in_at(&endpoint.access)
                .map(|at| &names[at])
                .collect();
            let taken = schemes.keys().filter(|name| taken.contains(name));
            let taken: Vec<Value> = taken.map(|name| json!({ (name): [] })).collect();
            if !taken.is_empty() {
                operation.insert("security".into(), taken.into());
            }
        }
        // OpenAPI wants `{name}` to match the parameter, so a wildcard loses its `*`.
        let path = endpoint.path.replace("{*", "{");
        let item = paths.entry(path).or_insert_with(|| json!({}));
        item[endpoint.method.as_str().to_ascii_lowercase()] = operation.into();
    }

    let mut document = json!({
        "openapi": "3.1.0",
        "info": { "title": title, "version": version },
        "paths": paths,
    });
    if format.is_custom() {
        document["x-hworks-error"] = problem;
    }
    let (components, problems) = components::assemble(&mut document, &definitions, &bodies);
    document["components"] = json!({ "schemas": components, "securitySchemes": schemes });
    (document, problems)
}

// Reads one request or response both ways, to tell whether the two shapes differ, and
// returns the two. Each has generators of its own: one that has read another would hand out
// that one's definition to a type with the same identity.
fn describe(
    definitions: &mut Definitions,
    origin: &str,
    of: impl Fn(&mut SchemaGenerator) -> Schema,
) -> (Value, Value) {
    let mut one = |contract, mark| {
        let mut generator = generator(contract);
        let mut root = of(&mut generator).to_value();
        let found = components::take(&mut generator, mark, [&mut root]);
        definitions.add(mark, found, origin);
        root
    };
    (
        one(Contract::Deserialize, INPUT),
        one(Contract::Serialize, OUTPUT),
    )
}

fn generator(contract: Contract) -> SchemaGenerator {
    SchemaSettings::draft2020_12()
        .with(|settings| {
            settings.definitions_path = "/components/schemas".into();
            settings.meta_schema = None;
            settings.contract = contract;
        })
        .into_generator()
}

// The newest version of each method and route at or below `top`, unless deprecated by then.
fn listed(model: &Model, top: u32) -> Vec<&EndpointMeta> {
    let mut newest: BTreeMap<(&str, String), &EndpointMeta> = BTreeMap::new();
    for endpoint in model.endpoints() {
        if endpoint.version.is_some_and(|version| version > top) {
            continue;
        }
        let key = (endpoint.method.as_str(), shape(&endpoint.route));
        let kept = newest.entry(key).or_insert(endpoint);
        // `None` orders first, so any version is newer than none.
        if endpoint.version > kept.version {
            *kept = endpoint;
        }
    }
    newest
        .into_values()
        .filter(|endpoint| endpoint.deprecate_at.is_none_or(|at| at > top))
        .collect()
}

// `/a/{x}` and `/a/{y}` are the same route.
fn shape(route: &str) -> String {
    let segments = route.split('/').map(|segment| {
        match segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            Some(name) if name.starts_with('*') => "{*}",
            Some(_) => "{}",
            None => segment,
        }
    });
    segments.collect::<Vec<_>>().join("/")
}

// Claims come from the sign-in, not from what the client sends.
fn takes_input(info: &RequestInfo) -> bool {
    info.open || info.fields.iter().any(|f| f.source != FieldSource::Claim)
}

fn tags(endpoint: &EndpointMeta) -> Vec<&str> {
    if !endpoint.tags.is_empty() {
        return endpoint.tags.iter().map(String::as_str).collect();
    }
    let first = endpoint.route.split('/').find(|s| !s.is_empty());
    first.filter(|s| !s.starts_with('{')).into_iter().collect()
}

fn request(
    (endpoint, of_callers): (&EndpointMeta, &[&str]),
    schema: Option<Value>,
    inputs: &Schemas,
    bodies: &mut Schemas,
    operation: &mut Map<String, Value>,
) {
    let info = &endpoint.request;
    let mut all = Vec::new();
    if let Some(schema) = schema {
        all = parameters(info, &schema);
        if let Some(raw) = info.fields.iter().find(|f| f.kind == FieldKind::Raw) {
            let file = json!({ "schema": { "type": "string", "format": "binary" } });
            let types = accepted(endpoint).map(Accepts::types).unwrap_or_default();
            let content: Map<String, Value> =
                types.iter().map(|t| (t.clone(), file.clone())).collect();
            // The body has no schema to name the field in.
            let name = &raw.serde_name;
            let mut body = json!({ "required": true, "content": content, "x-hworks-name": name });
            let property = schema["properties"].get(name);
            if let Some(description) = property.and_then(|p| p.get("description")) {
                body["description"] = description.clone();
            }
            operation.insert("requestBody".into(), body);
        } else if info.reads_body() {
            let mut body = body_schema(info, schema);
            let required = requires_input(&body, inputs, 0);
            // A type that is all body is listed under its name.
            if info.fields.iter().all(|f| f.source == FieldSource::Body) {
                bodies.insert(info.identity.clone(), body);
                body = json!({ "$ref": format!("{BODY}{}", info.identity) });
            }
            let content = json!({ (media_type(info)): { "schema": body } });
            let body = json!({ "required": required, "content": content });
            operation.insert("requestBody".into(), body);
        }
        let name = format!("{REQUEST}{}", info.identity);
        operation.insert("x-hworks-request".into(), name.into());
    }
    require_headers(endpoint, &mut all);
    if !endpoint.access.is_anonymous() {
        caller_headers(of_callers, &mut all);
    }
    if !all.is_empty() {
        operation.insert("parameters".into(), all.into());
    }
}

// Whether `{}` does not satisfy the schema, so that the body cannot be left out.
fn requires_input(schema: &Value, inputs: &Schemas, depth: u8) -> bool {
    if depth > 8 {
        return false;
    }
    let list = |key: &str| schema.get(key).and_then(Value::as_array);
    let requires = |member: &Value| requires_input(member, inputs, depth + 1);
    let target = schema.get("$ref").and_then(Value::as_str);
    let target = target.and_then(|mark| inputs.get(mark.strip_prefix(INPUT)?));
    list("required").is_some_and(|names| !names.is_empty())
        || ["oneOf", "anyOf"]
            .iter()
            .any(|key| list(key).is_some_and(|members| members.iter().all(requires)))
        || list("allOf").is_some_and(|members| members.iter().any(requires))
        || target.is_some_and(requires)
}

fn parameters(info: &RequestInfo, schema: &Value) -> Vec<Value> {
    let parameter = |field: &FieldInfo| {
        let place = match field.source {
            FieldSource::Route => "path",
            FieldSource::Query => "query",
            FieldSource::Header => "header",
            FieldSource::Claim | FieldSource::Body => return None,
        };
        let property = schema.get("properties");
        let property = property.and_then(|all| all.get(&field.serde_name));
        let mut property = property.cloned().unwrap_or_else(|| json!({}));
        drop_null(&mut property);
        let mut parameter = json!({
            "name": field.wire_name,
            "in": place,
            "required": field.source == FieldSource::Route || !field.optional,
        });
        if let Some(description) = property.get("description") {
            parameter["description"] = description.clone();
        }
        parameter["schema"] = property;
        if field.source == FieldSource::Header || field.wire_name != field.serde_name {
            parameter["x-hworks-name"] = field.serde_name.as_str().into();
        }
        Some(parameter)
    };
    info.fields.iter().filter_map(parameter).collect()
}

fn require_headers(endpoint: &EndpointMeta, parameters: &mut Vec<Value>) {
    let Some(headers) = endpoint.extensions.get::<RequiredHeaders>() else {
        return;
    };
    for &(name, max_length) in &headers.0 {
        match parameters.iter_mut().find(|p| is_header(p, name)) {
            Some(parameter) => parameter["required"] = true.into(),
            None => parameters.push(json!({
                "name": name,
                "in": "header",
                "required": true,
                "schema": { "type": "string", "maxLength": max_length },
            })),
        }
    }
}

fn is_header(parameter: &Value, name: &str) -> bool {
    let of = parameter["name"].as_str();
    parameter["in"] == "header" && of.is_some_and(|other| other.eq_ignore_ascii_case(name))
}

// What a caller processor reads. The mark is for generated clients: it is not part of the
// request, but goes with every call like the credentials.
fn caller_headers(names: &[&str], parameters: &mut Vec<Value>) {
    for name in names.iter().filter(|name| !name.is_empty()) {
        // The security schemes speak for these.
        let credentials = ["authorization", "cookie"];
        let credentials = credentials.iter().any(|c| name.eq_ignore_ascii_case(c));
        if !credentials && !parameters.iter().any(|p| is_header(p, name)) {
            parameters.push(json!({
                "name": name,
                "in": "header",
                "required": false,
                "schema": { "type": "string" },
                "x-hworks-caller": true,
            }));
        }
    }
}

// The request's schema without what is bound elsewhere.
fn body_schema(info: &RequestInfo, mut schema: Value) -> Value {
    let Value::Object(object) = &mut schema else {
        return schema;
    };
    let mut properties = match object.remove("properties") {
        Some(Value::Object(properties)) => properties,
        _ => Map::new(),
    };
    let mut required = match object.remove("required") {
        Some(Value::Array(required)) => required,
        _ => Vec::new(),
    };
    for field in &info.fields {
        if field.source != FieldSource::Body {
            properties.remove(&field.serde_name);
            required.retain(|name| *name != field.serde_name);
        } else if info.form && field.kind != FieldKind::Value {
            properties.insert(field.serde_name.clone(), file_schema(field));
        } else if info.form
            && let Some(property) = properties.get_mut(&field.serde_name)
        {
            drop_null(property);
        }
    }
    // An empty list beside a choice of shapes would only allow anything.
    let composed = ["oneOf", "anyOf", "allOf"]
        .iter()
        .any(|key| object.contains_key(*key));
    if !properties.is_empty() || !composed {
        object.insert("properties".into(), properties.into());
    }
    if !required.is_empty() {
        object.insert("required".into(), required.into());
    }
    schema
}

fn file_schema(field: &FieldInfo) -> Value {
    let file = json!({ "type": "string", "format": "binary" });
    // An upload stream takes any number of parts.
    if field.repeated || field.kind == FieldKind::Upload {
        json!({ "type": "array", "items": file })
    } else {
        file
    }
}

fn media_type(info: &RequestInfo) -> &'static str {
    if !info.form {
        "application/json"
    } else if info.fields.iter().any(|f| f.kind != FieldKind::Value) {
        "multipart/form-data"
    } else {
        "application/x-www-form-urlencoded"
    }
}

// A parameter or a form field is left out rather than sent as `null`.
fn drop_null(schema: &mut Value) {
    let Value::Object(object) = schema else {
        return;
    };
    if object.get("default") == Some(&Value::Null) {
        object.remove("default");
    }
    if let Some(Value::Array(values)) = object.get_mut("enum") {
        values.retain(|value| !value.is_null());
    }
    if let Some(Value::Array(types)) = object.get_mut("type") {
        types.retain(|name| name != "null");
        if let [only] = types.as_slice() {
            let only = only.clone();
            object.insert("type".into(), only);
        }
    }
    let null = json!({ "type": "null" });
    let Some(Value::Array(members)) = object.get("anyOf") else {
        return;
    };
    if !members.contains(&null) {
        return;
    }
    let others: Vec<Value> = members.iter().filter(|m| **m != null).cloned().collect();
    if let [Value::Object(only)] = others.as_slice() {
        object.remove("anyOf");
        object.extend(only.clone());
    }
}

fn answers(
    endpoint: &EndpointMeta,
    schema: Option<Value>,
    error_type: &str,
    problem: &Value,
) -> Map<String, Value> {
    let doc = &endpoint.response.doc;
    let reason = |status: StatusCode| status.canonical_reason().unwrap_or("Response");
    let mut success = json!({ "description": reason(doc.status) });
    if let Some(content_type) = doc.content_type {
        let media = match schema {
            Some(schema) => json!({ "schema": schema }),
            None if content_type == "application/json" => json!({}),
            None => json!({ "schema": { "type": "string", "format": "binary" } }),
        };
        success["content"] = json!({ (content_type): media });
    }
    for (name, description) in &doc.headers {
        success["headers"][name] = json!({
            "description": description,
            "schema": { "type": "string" },
        });
    }

    let error = |description: &str| {
        json!({
            "description": description,
            "content": { (error_type): { "schema": problem } },
        })
    };
    let mut answers = BTreeMap::from([(doc.status, success)]);
    let mut add = |status: StatusCode| {
        answers.insert(status, error(reason(status)));
    };
    if takes_input(&endpoint.request) || endpoint.extensions.get::<RequiredHeaders>().is_some() {
        add(StatusCode::BAD_REQUEST);
    }
    if is_raw(endpoint) {
        add(StatusCode::PAYLOAD_TOO_LARGE);
        add(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    if !endpoint.access.is_anonymous() {
        add(StatusCode::UNAUTHORIZED);
        add(StatusCode::FORBIDDEN);
    }

    let mut declared: BTreeMap<StatusCode, Vec<&str>> = BTreeMap::new();
    for (status, text) in &endpoint.responds {
        let texts = declared.entry(*status).or_default();
        if !texts.contains(&text.as_str()) {
            texts.push(text);
        }
    }
    for (status, texts) in declared {
        let description = texts.join("; ");
        if let Some(answer) = answers.get_mut(&status) {
            answer["description"] = description.into();
        } else if status.is_client_error() || status.is_server_error() {
            answers.insert(status, error(&description));
        } else if !status.is_success() {
            answers.insert(status, json!({ "description": description }));
        } else if let Some(success) = answers.get_mut(&doc.status) {
            // An endpoint has one success shape, so another 2xx status is told in words.
            let first = success["description"].as_str().unwrap_or_default();
            success["description"] = format!("{first}; {}: {description}", status.as_u16()).into();
        }
    }
    answers
        .into_iter()
        .map(|(status, answer)| (status.as_u16().to_string(), answer))
        .collect()
}

// Also the name of the one that each entry of `Model::sign_in` is.
fn security_schemes(model: &Model) -> (Map<String, Value>, Vec<String>) {
    let headers = model.extensions().get::<SignInHeaders>();
    let mut schemes = Map::new();
    let mut names = Vec::new();
    for scheme in model.sign_in() {
        let (name, scheme) = match scheme {
            SignInScheme::Bearer => ("bearer", json!({ "type": "http", "scheme": "bearer" })),
            SignInScheme::Cookie(cookie) => (
                "cookie",
                json!({ "type": "apiKey", "in": "cookie", "name": cookie }),
            ),
            SignInScheme::ClientCertificate => {
                ("clientCertificate", json!({ "type": "mutualTLS" }))
            }
            SignInScheme::Custom(name) => {
                let header = headers.and_then(|all| all.0.iter().find(|h| h.0 == *name));
                let header = header.map(|found| found.1).filter(|name| !name.is_empty());
                let header = header.unwrap_or("authorization");
                (
                    name.as_str(),
                    json!({ "type": "apiKey", "in": "header", "name": header }),
                )
            }
        };
        let base = components::sanitize(name);
        let mut name = base.clone();
        let mut number = 1;
        while schemes.get(&name).is_some_and(|other| *other != scheme) {
            number += 1;
            name = format!("{base}{number}");
        }
        names.push(name.clone());
        schemes.insert(name, scheme);
    }
    (schemes, names)
}
