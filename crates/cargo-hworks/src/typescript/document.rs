use std::collections::{BTreeSet, HashSet};

use serde_json::{Map, Value};

use super::Error;
use super::names::{Names, RESERVED_METHODS, camel, pascal};

const METHODS: &[&str] = &[
    "get", "put", "post", "delete", "options", "head", "patch", "trace",
];

pub struct Api<'a> {
    pub operations: Vec<Operation<'a>>,
    pub cookies: bool,
    pub keys: Vec<Key<'a>>,
    pub error: Option<&'a Value>,
}

// A sign-in scheme that reads its credential from a header of its own naming, or a header that a
// caller processor reads beside the credentials, which goes by the name of the header.
#[derive(Clone, Copy)]
pub struct Key<'a> {
    pub scheme: &'a str,
    pub header: &'a str,
}

pub struct Operation<'a> {
    pub id: &'a str,
    pub name: String,
    pub method: String,
    pub path: Vec<Segment>,
    pub parameters: Vec<Parameter<'a>>,
    pub body: Option<Body<'a>>,
    pub success: Success<'a>,
    pub request_name: String,
    pub bearer: bool,
    pub keys: Vec<Key<'a>>,
    pub idempotent: bool,
}

pub enum Segment {
    Text(String),
    Field(String),
}

#[derive(Clone, Copy, PartialEq)]
pub enum Location {
    Path,
    Query,
    Header,
}

pub struct Parameter<'a> {
    pub wire: &'a str,
    pub field: &'a str,
    pub location: Location,
    pub required: bool,
    pub schema: &'a Value,
}

#[derive(Clone, Copy)]
pub enum Body<'a> {
    Fields(Encoding, &'a Value),
    // One field that is the whole body, and what it is sent as if it does not say.
    Raw { field: &'a str, media: &'a str },
}

#[derive(Clone, Copy, PartialEq)]
pub enum Encoding {
    Json,
    Form,
    Multipart,
}

pub enum Success<'a> {
    Empty,
    Json(&'a Value),
    Events(&'a Value),
    Blob,
}

const ANY: &Value = &Value::Bool(true);

// Leaves only the operations that have one of `tags`, and the sign-in schemes that these take.
pub fn keep_tagged(document: &mut Value, tags: &[String]) -> Result<(), Error> {
    let paths = document.get("paths").and_then(Value::as_object);
    let operations = paths
        .into_iter()
        .flat_map(Map::values)
        .flat_map(|item| METHODS.iter().filter_map(|method| item.get(*method)));
    let there: BTreeSet<&str> = operations.flat_map(tags_of).collect();
    if let Some(unknown) = tags.iter().find(|tag| !there.contains(tag.as_str())) {
        let there: Vec<String> = there.iter().map(|tag| format!("{tag:?}")).collect();
        return Err(Error(if there.is_empty() {
            format!("no operation has the tag {unknown:?}: none has any")
        } else {
            let there = there.join(", ");
            format!("no operation has the tag {unknown:?}: the tags are {there}")
        }));
    }

    let everywhere = document.get("security").cloned();
    let mut taken = HashSet::new();
    let paths = document.get_mut("paths").and_then(Value::as_object_mut);
    for item in paths
        .into_iter()
        .flat_map(Map::values_mut)
        .filter_map(Value::as_object_mut)
    {
        for method in METHODS {
            let Some(operation) = item.get(*method) else {
                continue;
            };
            if tags_of(operation).any(|tag| tags.iter().any(|wanted| wanted == tag)) {
                let security = operation.get("security").or(everywhere.as_ref());
                taken.extend(schemes_of(security).map(str::to_owned));
            } else {
                item.remove(*method);
            }
        }
    }
    let schemes = document
        .pointer_mut("/components/securitySchemes")
        .and_then(Value::as_object_mut);
    if let Some(schemes) = schemes {
        schemes.retain(|name, _| taken.contains(name));
    }
    Ok(())
}

fn tags_of(operation: &Value) -> impl Iterator<Item = &str> {
    let tags = operation.get("tags").and_then(Value::as_array);
    tags.into_iter().flatten().filter_map(Value::as_str)
}

// The names of the schemes that `security` accepts, any of them.
fn schemes_of(security: Option<&Value>) -> impl Iterator<Item = &str> {
    security
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .flat_map(Map::keys)
        .map(String::as_str)
}

pub fn read<'a>(document: &'a Value, warnings: &mut Vec<String>) -> Result<Api<'a>, Error> {
    let version = document.get("openapi").and_then(Value::as_str);
    if !version.is_some_and(|version| version.starts_with("3.1")) {
        return Err(Error("the document is not OpenAPI 3.1".into()));
    }
    let schemes = document
        .pointer("/components/securitySchemes")
        .and_then(Value::as_object);
    let mut bearer_schemes = HashSet::new();
    let mut cookies = false;
    let mut keys: Vec<Key<'a>> = Vec::new();
    for (name, scheme) in schemes.into_iter().flatten() {
        let text = |key| scheme.get(key).and_then(Value::as_str).unwrap_or_default();
        if text("type") == "http" && text("scheme").eq_ignore_ascii_case("bearer") {
            bearer_schemes.insert(name.as_str());
        }
        cookies |= text("type") == "apiKey" && text("in") == "cookie";
        if text("type") == "apiKey" && text("in") == "header" {
            let header = text("name");
            if is_header_name(header) {
                keys.push(Key {
                    scheme: name,
                    header,
                });
            } else {
                warnings.push(format!(
                    "security scheme {name:?} has no usable header name; its credential is not sent"
                ));
            }
        }
    }

    let mut operations = Vec::new();
    let mut ids = HashSet::new();
    let paths = document.get("paths").and_then(Value::as_object);
    for (path, item) in paths.into_iter().flatten() {
        for &method in METHODS {
            let Some(operation) = item.get(method) else {
                continue;
            };
            let Some(id) = operation.get("operationId").and_then(Value::as_str) else {
                return Err(Error(format!("{method} {path:?} has no operationId")));
            };
            if !ids.insert(id) {
                return Err(Error(format!("operationId {id:?} is used twice")));
            }
            let mut of_callers = Vec::new();
            let parameters = parameters(document, item, operation, id, &mut of_callers, warnings)?;
            for key in &of_callers {
                if !keys.iter().any(|known| known.scheme == key.scheme) {
                    keys.push(*key);
                }
            }
            let idempotent = parameters.iter().any(is_idempotency_key);
            let security = operation
                .get("security")
                .or_else(|| document.get("security"));
            let accepted: Vec<&str> = schemes_of(security).collect();
            let bearer = accepted.iter().any(|name| bearer_schemes.contains(name));
            let request_name = operation
                .get("x-hworks-request")
                .and_then(Value::as_str)
                .map_or_else(|| format!("{}Request", pascal(id)), pascal);
            operations.push(Operation {
                id,
                name: camel(id),
                method: method.to_ascii_uppercase(),
                path: segments(path, &parameters, id)?,
                parameters: parameters
                    .into_iter()
                    .filter(|parameter| !is_idempotency_key(parameter))
                    .collect(),
                body: body(document, operation, id)?,
                success: success(document, operation, id, warnings),
                request_name,
                bearer,
                keys: keys
                    .iter()
                    .filter(|key| accepted.contains(&key.scheme))
                    .chain(&of_callers)
                    .copied()
                    .collect(),
                idempotent,
            });
        }
    }

    operations.sort_by(|a, b| (&a.name, a.id).cmp(&(&b.name, b.id)));
    let mut names = Names::reserving(RESERVED_METHODS);
    for operation in &mut operations {
        let unique = names.claim(&operation.name);
        if unique != operation.name {
            warnings.push(format!(
                "the method for operation {:?} is named {unique} because {} is taken",
                operation.id, operation.name
            ));
            operation.name = unique;
        }
    }
    Ok(Api {
        operations,
        cookies,
        keys,
        error: document.get("x-hworks-error"),
    })
}

fn is_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

fn is_idempotency_key(parameter: &Parameter<'_>) -> bool {
    parameter.location == Location::Header
        && parameter.required
        && parameter.wire.eq_ignore_ascii_case("idempotency-key")
}

fn follow<'a>(document: &'a Value, value: &'a Value) -> &'a Value {
    value
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|reference| reference.strip_prefix('#'))
        .and_then(|pointer| document.pointer(pointer))
        .unwrap_or(value)
}

fn parameters<'a>(
    document: &'a Value,
    item: &'a Value,
    operation: &'a Value,
    id: &str,
    of_callers: &mut Vec<Key<'a>>,
    warnings: &mut Vec<String>,
) -> Result<Vec<Parameter<'a>>, Error> {
    let mut parameters: Vec<Parameter<'a>> = Vec::new();
    let listed = [item, operation]
        .into_iter()
        .filter_map(|owner| owner.get("parameters").and_then(Value::as_array))
        .flatten();
    for parameter in listed {
        let parameter = follow(document, parameter);
        let text = |key| parameter.get(key).and_then(Value::as_str);
        let Some(wire) = text("name") else {
            return Err(Error(format!(
                "operation {id:?} has a parameter with no name"
            )));
        };
        let location = match text("in") {
            Some("path") => Location::Path,
            Some("query") => Location::Query,
            Some("header") => Location::Header,
            _ => {
                warnings.push(format!(
                    "parameter {wire:?} of operation {id:?} is not in the path, query or headers; left out"
                ));
                continue;
            }
        };
        let of_caller = parameter.get("x-hworks-caller") == Some(&Value::Bool(true));
        if of_caller && location == Location::Header && is_header_name(wire) {
            of_callers.push(Key {
                scheme: wire,
                header: wire,
            });
            continue;
        }
        let required =
            location == Location::Path || parameter.get("required") == Some(&Value::Bool(true));
        parameters.retain(|other| other.wire != wire || other.location != location);
        parameters.push(Parameter {
            wire,
            field: text("x-hworks-name").unwrap_or(wire),
            location,
            required,
            schema: parameter.get("schema").unwrap_or(ANY),
        });
    }
    Ok(parameters)
}

// Literal path text is percent-encoded and starts with one slash, so it can never name another host.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/%".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

fn segments(path: &str, parameters: &[Parameter<'_>], id: &str) -> Result<Vec<Segment>, Error> {
    let mut pieces = path.split('{');
    let first = pieces.next().unwrap_or_default();
    let mut segments = vec![Segment::Text(format!(
        "/{}",
        encode(first.trim_start_matches('/'))
    ))];
    for piece in pieces {
        let parameter = piece.split_once('}').and_then(|(name, text)| {
            let name = name.trim_start_matches('*');
            parameters
                .iter()
                .find(|p| p.location == Location::Path && p.wire == name)
                .map(|parameter| (parameter, text))
        });
        let Some((parameter, text)) = parameter else {
            return Err(Error(format!(
                "operation {id:?} has a route parameter in {path:?} with no matching path parameter"
            )));
        };
        segments.push(Segment::Field(parameter.field.to_owned()));
        if !text.is_empty() {
            segments.push(Segment::Text(encode(text)));
        }
    }
    Ok(segments)
}

fn body<'a>(
    document: &'a Value,
    operation: &'a Value,
    id: &str,
) -> Result<Option<Body<'a>>, Error> {
    let Some(body) = operation.get("requestBody") else {
        return Ok(None);
    };
    let body = follow(document, body);
    let content = body.get("content").and_then(Value::as_object);
    if let Some(field) = body.get("x-hworks-name").and_then(Value::as_str) {
        let mut types = content.into_iter().flat_map(Map::keys);
        let media = match (types.next(), types.next()) {
            (Some(only), None) if !only.contains('*') => only,
            _ => "application/octet-stream",
        };
        return Ok(Some(Body::Raw { field, media }));
    }
    for (media, encoding) in [
        ("application/json", Encoding::Json),
        ("application/x-www-form-urlencoded", Encoding::Form),
        ("multipart/form-data", Encoding::Multipart),
    ] {
        if let Some(entry) = content.and_then(|content| content.get(media)) {
            let schema = entry.get("schema").unwrap_or(ANY);
            return Ok(Some(Body::Fields(encoding, schema)));
        }
    }
    Err(Error(format!(
        "operation {id:?} has a request body that is neither JSON nor a form"
    )))
}

fn success<'a>(
    document: &'a Value,
    operation: &'a Value,
    id: &str,
    warnings: &mut Vec<String>,
) -> Success<'a> {
    let mut responses = operation
        .get("responses")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(status, _)| status.starts_with('2'));
    let Some((_, response)) = responses.next() else {
        warnings.push(format!(
            "operation {id:?} has no success response; its method returns nothing"
        ));
        return Success::Empty;
    };
    if responses.next().is_some() {
        warnings.push(format!(
            "operation {id:?} has several success responses; the first is used"
        ));
    }
    let content = follow(document, response)
        .get("content")
        .and_then(Value::as_object)
        .filter(|content| !content.is_empty());
    let Some(content) = content else {
        return Success::Empty;
    };
    let schema = |media| {
        content
            .get(media)
            .map(|entry: &'a Value| entry.get("schema").unwrap_or(ANY))
    };
    if let Some(schema) = schema("application/json") {
        Success::Json(schema)
    } else if let Some(schema) = schema("text/event-stream") {
        Success::Events(schema)
    } else {
        if !content.contains_key("application/octet-stream") {
            warnings.push(format!(
                "operation {id:?} answers with an unsupported content type; its method returns a Blob"
            ));
        }
        Success::Blob
    }
}
