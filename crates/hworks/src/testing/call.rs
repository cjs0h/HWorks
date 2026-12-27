use axum::http::header::CONTENT_TYPE;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Serialize;
use serde_json::{Map, Value};

use super::{TestApp, TestRequest};
use crate::binding::{FieldKind, FieldSource, RequestInfo, Text};
use crate::endpoint::EndpointMeta;
use crate::idempotency::Idempotent;
use crate::upload::{UploadedFile, is_raw, set_aside};

const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');
const REST_OF_PATH: &AsciiSet = &SEGMENT.remove(b'/');

pub(super) fn request(app: &TestApp, meta: &EndpointMeta, request: &impl Serialize) -> TestRequest {
    let (json, files) = set_aside(|| serde_json::to_value(request));
    let mut object = match json {
        Ok(Value::Object(object)) => object,
        Ok(_) => Map::new(),
        Err(error) => panic!("the request cannot be written as JSON: {error}"),
    };

    let mut path = meta.path.clone();
    let mut query = form_urlencoded::Serializer::new(String::new());
    let mut headers = Vec::new();
    let mut body = Map::new();

    for field in &meta.request.fields {
        let Some(value) = object
            .remove(&field.serialize_name)
            .filter(|v| !v.is_null())
        else {
            continue;
        };
        match field.source {
            FieldSource::Route => path = fill(&path, &field.wire_name, &text(&value)),
            FieldSource::Query => {
                for value in texts(value) {
                    query.append_pair(&field.wire_name, &value);
                }
            }
            FieldSource::Header => {
                for value in texts(value) {
                    let value = if field.repeated {
                        list_item(value)
                    } else {
                        value
                    };
                    headers.push((field.wire_name.clone(), value));
                }
            }
            FieldSource::Claim => {}
            FieldSource::Body => {
                body.insert(field.serde_name.clone(), value);
            }
        }
    }
    // What a flattened map or enum holds.
    if meta.request.open {
        body.extend(object);
    }

    let query = query.finish();
    if !query.is_empty() {
        path = format!("{path}?{query}");
    }
    // A field may hold the key itself.
    let keyed = headers
        .iter()
        .any(|(name, _): &(String, String)| name.eq_ignore_ascii_case("idempotency-key"));
    let mut test = app.request(meta.method.clone(), path);
    for (name, value) in headers {
        test = test.header(name, value);
    }
    if meta.request.reads_body() {
        let (content_type, body) = if is_raw(meta) {
            // Alone in the request.
            files.first().map(raw).unwrap_or_default()
        } else if meta.request.form {
            form(&meta.request, body, &files)
        } else {
            let json = Value::Object(body).to_string();
            ("application/json".to_owned(), json.into_bytes())
        };
        test = test.header(CONTENT_TYPE.as_str(), content_type).body(body);
    }
    // A key of its own, as the generated client makes one up.
    if meta.extensions.get::<Idempotent>().is_some() && !keyed {
        let mut key = [0u8; 16];
        aws_lc_rs::rand::fill(&mut key).expect("the system has no randomness");
        test = test.header(
            "idempotency-key",
            format!("{:032x}", u128::from_be_bytes(key)),
        );
    }
    test = crate::rate_limit::identify(app, meta, test);
    test
}

fn raw(body: &UploadedFile) -> (String, Vec<u8>) {
    let content_type = body.content_type().unwrap_or_default().to_owned();
    (content_type, body.bytes().to_vec())
}

enum Part<'a> {
    Text(String),
    File(&'a UploadedFile),
}

// Writes the body fields of a form request the way `binding/form.rs` reads them.
fn form(info: &RequestInfo, body: Map<String, Value>, files: &[UploadedFile]) -> (String, Vec<u8>) {
    let mut parts: Vec<(String, Part<'_>)> = Vec::new();
    for (name, value) in body {
        let field = info.fields.iter().find(|f| f.serde_name == name);
        let shape = field.map(|f| &f.text).or(info.open_fields.first());
        let values = match (value, shape) {
            (value, Some(Text::Json)) => vec![value],
            (Value::Array(items), _) => items,
            (value, _) => vec![value],
        };
        for value in values.into_iter().filter(|v| !v.is_null()) {
            let part = match field.map(|f| f.kind) {
                Some(FieldKind::File | FieldKind::Upload) => {
                    let file = value.as_u64().and_then(|n| files.get(n as usize));
                    Part::File(file.expect("a file field holds something else"))
                }
                _ if shape.is_some_and(Text::holds_json) => Part::Text(value.to_string()),
                _ => Part::Text(text(&value)),
            };
            parts.push((name.clone(), part));
        }
    }

    if info.fields.iter().all(|f| f.kind == FieldKind::Value) {
        let mut out = form_urlencoded::Serializer::new(String::new());
        for (name, part) in &parts {
            if let Part::Text(value) = part {
                out.append_pair(name, value);
            }
        }
        let content_type = "application/x-www-form-urlencoded".to_owned();
        return (content_type, out.finish().into_bytes());
    }
    multipart(&parts)
}

fn multipart(parts: &[(String, Part<'_>)]) -> (String, Vec<u8>) {
    let data = |part: &Part<'_>| match part {
        Part::Text(value) => value.as_bytes().to_vec(),
        Part::File(file) => file.bytes().to_vec(),
    };
    let held: Vec<Vec<u8>> = parts.iter().map(|(_, part)| data(part)).collect();
    let mut number = 0;
    let boundary = loop {
        let boundary = format!("hworks-test-{number}");
        let used = |data: &Vec<u8>| {
            data.windows(boundary.len())
                .any(|w| w == boundary.as_bytes())
        };
        if !held.iter().any(used) {
            break boundary;
        }
        number += 1;
    };
    // As browsers write names into a part's headers.
    let quoted = |text: &str| {
        text.replace('"', "%22")
            .replace('\r', "%0D")
            .replace('\n', "%0A")
    };

    let mut out = Vec::new();
    for ((name, part), data) in parts.iter().zip(held) {
        let mut head = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"",
            quoted(name)
        );
        if let Part::File(file) = part {
            let file_name = quoted(file.file_name().unwrap_or_default());
            // A content type has quotes of its own, so only line breaks are taken out.
            let content_type = file
                .content_type()
                .unwrap_or("application/octet-stream")
                .replace(['\r', '\n'], "");
            head.push_str(&format!(
                "; filename=\"{file_name}\"\r\nContent-Type: {content_type}"
            ));
        }
        head.push_str("\r\n\r\n");
        out.extend_from_slice(head.as_bytes());
        out.extend(data);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), out)
}

fn fill(path: &str, name: &str, value: &str) -> String {
    let segment = format!("{{{name}}}");
    if path.contains(&segment) {
        let value = utf8_percent_encode(value, SEGMENT).to_string();
        path.replacen(&segment, &value, 1)
    } else {
        let value = utf8_percent_encode(value, REST_OF_PATH).to_string();
        path.replacen(&format!("{{*{name}}}"), &value, 1)
    }
}

// An item of a list header that would be read as several, or changed, is quoted.
fn list_item(value: String) -> String {
    let plain = !value.is_empty()
        && !value.contains([',', '"'])
        && value.trim_matches([' ', '\t']) == value;
    if plain {
        return value;
    }
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn texts(value: Value) -> Vec<String> {
    match value {
        Value::Array(items) => items.iter().map(text).collect(),
        other => vec![text(&other)],
    }
}
