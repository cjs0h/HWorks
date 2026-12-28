use serde_json::{Value, json};

use super::Model;
use crate::binding::FieldKind;
use crate::endpoint::{EndpointMeta, GroupInfo};
use crate::pipeline::BodyLimit;
use crate::upload::{Accepts, accepted};
use crate::{cache, idempotency, rate_limit, server_cache};

// One entry for each endpoint of the model the router is built from, in its order. What the
// framework serves through `App::route` is no endpoint and is left out.
pub(super) fn list(model: &Model) -> String {
    let entries = model.endpoints().iter().map(|e| entry(e)).collect();
    let text = format!("{:#}\n", Value::Array(entries));
    // serde_json leaves some control characters as they are, and this may reach a terminal.
    // Line breaks are only ever between values here: inside strings they are escaped already.
    let mut safe = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() && c != '\n' {
            safe.push_str(&format!("\\u{:04x}", u32::from(c)));
        } else {
            safe.push(c);
        }
    }
    safe
}

fn entry(endpoint: &EndpointMeta) -> Value {
    let access = &endpoint.access;
    let fields = &endpoint.request.fields;
    let file = |kind| matches!(kind, FieldKind::File | FieldKind::Upload);
    json!({
        "method": endpoint.method.as_str(),
        "path": endpoint.path,
        "endpoint": endpoint.name,
        "groups": endpoint.groups.iter().map(GroupInfo::name).collect::<Vec<_>>(),
        "access": {
            "anonymous": access.is_anonymous(),
            // Every list has to be passed, with any one of its names.
            "roles": access.role_rules(),
            "permissions": access.permission_rules(),
            "policy": access.has_policy(),
            // Any one of these, and no other. Null takes every way that need not be named.
            "sign_in_by": access.sign_in_by_names(),
        },
        "version": endpoint.version,
        "deprecated_at": endpoint.deprecate_at,
        "cache": cache::stores(endpoint),
        "output_cache": server_cache::stores(endpoint),
        "throttle": rate_limit::throttled(endpoint),
        "idempotent": idempotency::idempotent(endpoint),
        "max_body": endpoint.extensions.get::<BodyLimit>().map(|limit| limit.0),
        "form": endpoint.request.form,
        "upload": fields.iter().any(|field| file(field.kind)),
        // Of a raw body.
        "accepts": accepted(endpoint).map(Accepts::types),
        "event_stream": endpoint.response.doc.content_type == Some("text/event-stream"),
    })
}
