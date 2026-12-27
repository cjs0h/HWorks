use std::any::{TypeId, type_name};
use std::collections::HashSet;

use axum::http::Method;
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde_json::{Map, Value};

use super::{
    BOUND, FieldDecl, FieldInfo, FieldKind, FieldSource, Flag, Flat, MARKING, Marker, Request,
    RequestInfo, Shape, Text,
};
use crate::services::walk::short_name;

pub(crate) struct Target<'a> {
    pub(crate) endpoint: &'a str,
    pub(crate) method: &'a Method,
    pub(crate) params: &'a [&'a str],
    pub(crate) anonymous: bool,
}

pub(crate) fn route_params(route: &str) -> Vec<&str> {
    let mut params = Vec::new();
    let mut rest = route;
    while let Some(open) = rest.find('{') {
        rest = &rest[open + 1..];
        if let Some(escaped) = rest.strip_prefix('{') {
            rest = escaped;
            continue;
        }
        let Some(close) = rest.find('}') else { break };
        params.push(rest[..close].trim_start_matches('*'));
        rest = &rest[close + 1..];
    }
    params
}

// The schema of a type, with what it refers to.
struct Types {
    root: Value,
    definitions: Map<String, Value>,
}

impl Types {
    fn of(schema: fn(&mut SchemaGenerator) -> Schema) -> Self {
        let mut generator = SchemaGenerator::default();
        let root = schema(&mut generator).to_value();
        Self {
            root,
            definitions: generator.definitions().clone(),
        }
    }

    fn object(&self) -> &Value {
        follow(&self.root, &self.definitions)
    }
}

// Goes through a request's fields, and those of whatever it flattens, as the binder will.
struct Walk<'a> {
    target: &'a Target<'a>,
    request: String,
    form: bool,
    // Where a field comes from when nothing says otherwise.
    rest: FieldSource,
    fields: Vec<FieldInfo>,
    // How a text value of each flattened map or enum of the body is read.
    opens: Vec<Text>,
    problems: &'a mut Vec<String>,
}

impl Walk<'_> {
    // `queried` inside a flattened field marked #[query].
    fn walk(&mut self, declared: Vec<FieldDecl>, types: &Types, queried: bool, flattened: bool) {
        for field in declared {
            match &field.flatten {
                Some(flat) => {
                    let queried = queried || matches!(field.marker, Some(Marker::Query));
                    self.flattened(field.name, flat, queried);
                }
                None => self.field(field, types, queried, flattened),
            }
        }
    }

    fn flattened(&mut self, name: &str, flat: &Flat, queried: bool) {
        let types = Types::of(flat.schema);
        let source = if queried {
            FieldSource::Query
        } else {
            self.rest
        };
        match (flat.shape)() {
            Shape::Fields(declared) => self.walk(declared, &types, queried, true),
            Shape::Map => self.map(name, &types, source),
            Shape::Enum => self.enumeration(name, &types, source),
            Shape::Unsupported(reason) => self.problem(
                name,
                format_args!(
                    "cannot be flattened, because {reason}: flatten a map, or a type made with \
                     #[dto] or #[request]"
                ),
            ),
        }
    }

    // A flattened map takes the keys that no field names.
    fn map(&mut self, name: &str, types: &Types, source: FieldSource) {
        if source == FieldSource::Query {
            self.refuse_text(name, "map", "the query string");
        }
        let values = map_values(types.object());
        let formed = self.form && source == FieldSource::Body;
        let text = values.and_then(|v| shape(v, &types.definitions, formed));
        if let Some(values) = values {
            self.check_held(name, values, types);
        }
        if source == FieldSource::Body {
            self.opens.push(text.unwrap_or(Text::Plain));
        }
    }

    // Text cannot carry what serde needs to pick the variant, so only a JSON body can.
    fn enumeration(&mut self, name: &str, types: &Types, source: FieldSource) {
        if source == FieldSource::Query {
            self.refuse_text(name, "enum", "the query string");
        } else if self.form {
            self.refuse_text(name, "enum", "a form");
        }
        self.check_held(name, types.object(), types);
        if source == FieldSource::Body {
            self.opens.push(Text::Plain);
        }
    }

    fn refuse_text(&mut self, field: &str, what: &str, place: &str) {
        self.problem(
            field,
            format_args!(
                "is a flattened {what}, which cannot be read from {place}: use ordinary fields, \
                 or send the request as JSON"
            ),
        );
    }

    fn field(&mut self, field: FieldDecl, types: &Types, queried: bool, flattened: bool) {
        let kind = (field.kind)();
        let name = field.name;
        // A route names a field as a client knows it. It may name one of the request's own fields
        // by its Rust name too. Not a flattened one, whose type renamed it away from the route.
        let published = field.serde_name;
        let names = [Some(published), (!flattened).then_some(name)];
        let mut names = names.into_iter().flatten();
        let param = names.find(|name| self.target.params.contains(name));
        let in_route = param.is_some();
        let marked_elsewhere = matches!(field.marker, Some(Marker::Header(_) | Marker::Claim(_)));
        if let Some(param) = param.filter(|_| field.marker.is_some()) {
            self.problem(
                name,
                format_args!(
                    "is in the route as `{{{param}}}` and also has a source attribute: a field has \
                     one source, so rename it or remove the attribute"
                ),
            );
        } else if queried && (in_route || marked_elsewhere) {
            self.problem(
                name,
                format_args!(
                    "is inside a flattened #[query] field, which takes everything from the query \
                     string, and also comes from the route, a header or a claim: a field has one \
                     source"
                ),
            );
        }
        let (source, wire_name) = match (field.marker, param) {
            (Some(Marker::Header(header)), _) => (FieldSource::Header, header),
            (Some(Marker::Claim(claim)), _) => (FieldSource::Claim, claim),
            (Some(Marker::Query), _) => (FieldSource::Query, published),
            (None, Some(param)) => (FieldSource::Route, param),
            (None, None) if queried => (FieldSource::Query, published),
            (None, None) => (self.rest, published),
        };
        let schema = types.object();
        let property = property(schema, field.serde_name);
        let formed = self.form && source == FieldSource::Body;
        let text = property.and_then(|p| shape(p, &types.definitions, formed));
        if let Some(property) = property
            && kind == FieldKind::Value
        {
            self.check_held(name, property, types);
        }
        if (property.is_some() && text.is_none() && kind == FieldKind::Value)
            || (matches!(text, Some(Text::List(_))) && source == FieldSource::Route)
        {
            self.check_text_source(name, source);
        }
        self.fields.push(FieldInfo {
            name: name.to_owned(),
            wire_name: wire_name.to_owned(),
            serde_name: field.serde_name.to_owned(),
            serialize_name: field.serialize_name.to_owned(),
            source,
            optional: property.map_or(field.optional, |_| !requires(schema, field.serde_name)),
            repeated: match &text {
                Some(text) => matches!(text, Text::List(_)),
                None => field.repeated,
            },
            kind,
            flattened,
            aliases: field.aliases,
            text: text.unwrap_or(Text::Plain),
        });
    }

    fn problem(&mut self, field: &str, what: std::fmt::Arguments<'_>) {
        self.problems.push(format!(
            "`{}`: the field `{field}` of `{}` {what}",
            self.target.endpoint, self.request
        ));
    }

    // What a field's type must not hold: binding fills neither from inside another type.
    fn check_held(&mut self, field: &str, schema: &Value, types: &Types) {
        if holds(schema, types, is_file) {
            self.problem(
                field,
                format_args!(
                    "holds a file or a raw body inside another type: make it a field of the \
                     request itself, which for a file is a #[request(form)]"
                ),
            );
        }
        if holds(schema, types, is_bound) {
            self.problem(
                field,
                format_args!(
                    "holds a type with #[header], #[claim] or #[query] fields, which only the \
                     request itself can fill: flatten that type into the request, or move those \
                     fields into it"
                ),
            );
        }
    }

    fn check_text_source(&mut self, field: &str, source: FieldSource) {
        let place = match source {
            FieldSource::Query => "the query string",
            FieldSource::Route => "the route",
            FieldSource::Header => "a header",
            FieldSource::Claim | FieldSource::Body => return,
        };
        self.problem(
            field,
            format_args!(
                "is read from {place}, and its type cannot come from there: use text, numbers, \
                 booleans, enums or a list of them, or send it in the body of a POST"
            ),
        );
    }
}

pub(crate) fn resolve<R: Request>(target: &Target<'_>, problems: &mut Vec<String>) -> RequestInfo {
    let declared = R::declaration();
    let request = short_name(type_name::<R>());
    let endpoint = target.endpoint;
    let rest = if *target.method == Method::GET || *target.method == Method::DELETE {
        FieldSource::Query
    } else {
        FieldSource::Body
    };

    // Makes types with marked fields say so in their schemas.
    let marking = Flag::raise(&MARKING);
    let mut walk = Walk {
        target,
        request: request.clone(),
        form: declared.form,
        rest,
        fields: Vec::new(),
        opens: Vec::new(),
        problems,
    };
    if let Shape::Fields(shape) = R::shape() {
        let types = Types::of(<R as JsonSchema>::json_schema);
        walk.walk(shape, &types, false, false);
    }
    let Walk {
        fields,
        opens,
        problems,
        ..
    } = walk;
    drop(marking);

    let mut used = HashSet::new();
    for field in &fields {
        let names = std::iter::once(field.serde_name.as_str()).chain(field.aliases.iter().copied());
        for name in names {
            if !used.insert(name) {
                problems.push(format!(
                    "`{endpoint}`: two fields of `{request}` are both read from `{name}`: rename \
                     one of them"
                ));
            }
        }
    }

    check_files(target, &request, declared.form, &fields, problems);
    check_upload(endpoint, &request, &fields, !opens.is_empty(), problems);

    for param in target.params {
        let route = fields.iter().filter(|f| f.source == FieldSource::Route);
        if route.filter(|f| f.wire_name == *param).count() > 1 {
            problems.push(format!(
                "`{endpoint}`: `{{{param}}}` is the Rust name of one field of `{request}` and the \
                 published name of another: rename one of them"
            ));
        }
        // One with a source attribute has its problem already.
        let named = |f: &FieldInfo| f.serde_name == *param || (!f.flattened && f.name == *param);
        if fields.iter().any(named) {
            continue;
        }
        problems.push(match fields.iter().find(|f| f.name == *param) {
            Some(renamed) => format!(
                "`{endpoint}`: the route has `{{{param}}}`, but the field `{param}` of \
                 `{request}` is published as `{name}`: write `{{{name}}}` in the route",
                name = renamed.serde_name
            ),
            None => format!(
                "`{endpoint}`: the route has `{{{param}}}`, but `{request}` has no field named \
                 `{param}`: add the field or remove it from the route"
            ),
        });
    }
    if target.anonymous {
        for field in &fields {
            if field.source == FieldSource::Claim && !field.optional {
                problems.push(format!(
                    "`{endpoint}`: the field `{}` of `{request}` comes from the `{}` claim, but \
                     the endpoint allows anonymous callers: make it an `Option` or remove \
                     allow_anonymous()",
                    field.name, field.wire_name
                ));
            }
        }
    }

    RequestInfo {
        type_name: type_name::<R>(),
        type_id: TypeId::of::<R>(),
        identity: <R as JsonSchema>::schema_id().into_owned(),
        form: declared.form,
        fields,
        rest,
        open: !opens.is_empty(),
        open_fields: opens,
        deny_unknown_fields: declared.deny_unknown_fields,
        schema: <R as JsonSchema>::json_schema,
    }
}

// Startup check 13.
fn check_files(
    target: &Target<'_>,
    request: &str,
    form: bool,
    fields: &[FieldInfo],
    problems: &mut Vec<String>,
) {
    let (endpoint, method) = (target.endpoint, target.method);
    let bodiless = *method == Method::GET || *method == Method::DELETE;
    for field in fields {
        let what = match field.kind {
            FieldKind::File => "an `UploadedFile`",
            FieldKind::Upload => "an `UploadStream`",
            FieldKind::Raw => "a `RawBody`",
            FieldKind::Value => continue,
        };
        let raw = field.kind == FieldKind::Raw;
        let start = format!(
            "`{endpoint}`: the field `{}` of `{request}` is {what}",
            field.name
        );
        if form && raw {
            problems.push(format!(
                "{start}, which is the body as it was sent and not a form: put #[request] on \
                 `{request}`, without `form`"
            ));
        } else if !form && !raw {
            problems.push(format!(
                "{start}, which is read from a form: put #[request(form)] on `{request}`"
            ));
        }
        if bodiless {
            problems.push(format!(
                "{start}, and a {method} request has no body: use post, put or patch"
            ));
        } else if field.source != FieldSource::Body {
            let body = if raw { "body" } else { "form body" };
            problems.push(format!(
                "{start}, which is read from the {body} only: keep its name out of the route and \
                 remove its source attribute"
            ));
        }
    }
}

fn check_upload(
    endpoint: &str,
    request: &str,
    fields: &[FieldInfo],
    open_body: bool,
    problems: &mut Vec<String>,
) {
    let Some(upload) = fields.iter().find(|f| f.kind.streams()) else {
        return;
    };
    let name = &upload.name;
    let kind = match upload.kind {
        FieldKind::Raw => "RawBody",
        _ => "UploadStream",
    };
    if upload.optional || upload.repeated {
        problems.push(format!(
            "`{endpoint}`: the field `{name}` of `{request}` must be a plain `{kind}`, not an \
             `Option` or a `Vec` of one"
        ));
    }
    let others: Vec<String> = fields
        .iter()
        .filter(|f| f.source == FieldSource::Body && f.serde_name != upload.serde_name)
        .map(|f| format!("`{}`", f.serde_name))
        .collect();
    if !others.is_empty() || open_body {
        let others = match others.is_empty() {
            true => "a flattened map".to_owned(),
            false => others.join(", "),
        };
        problems.push(format!(
            "`{endpoint}`: `{request}` has the `{kind}` field `{name}`, which takes the \
             whole body, and also reads {others} from the body: send other values in the route, \
             the query string (#[query]) or headers"
        ));
    }
}

// Whether a value of this schema can hold an object that `found` accepts.
fn holds(schema: &Value, types: &Types, found: fn(&Map<String, Value>) -> bool) -> bool {
    let mut pending = vec![schema];
    let mut seen = HashSet::new();
    while let Some(value) = pending.pop() {
        match value {
            Value::Object(object) => {
                if found(object) {
                    return true;
                }
                if let Some(target) = object.get("$ref").and_then(Value::as_str)
                    && seen.insert(target)
                {
                    match target.strip_prefix("#/$defs/") {
                        Some(name) => pending.extend(types.definitions.get(name)),
                        // A type that holds itself.
                        None if target == "#" => pending.push(&types.root),
                        None => {}
                    }
                }
                pending.extend(object.values());
            }
            Value::Array(items) => pending.extend(items),
            _ => {}
        }
    }
    false
}

fn is_file(object: &Map<String, Value>) -> bool {
    let text = |t: &Value| t == "string";
    object.get("format").is_some_and(|f| f == "binary")
        && object.get("type").is_some_and(|t| match t {
            // An optional one may say `["string", "null"]`.
            Value::Array(all) => all.iter().any(text),
            one => text(one),
        })
}

fn is_bound(object: &Map<String, Value>) -> bool {
    object.contains_key(BOUND)
}

// How a field is read from text. `None` when it cannot be; a form field then holds JSON.
fn shape(schema: &Value, definitions: &Map<String, Value>, formed: bool) -> Option<Text> {
    let text = text_shape(schema, definitions, 0);
    if text.is_some() || !formed {
        return text;
    }
    let Some(items) = list_items(schema, definitions) else {
        return Some(Text::Json);
    };
    // Each repeated field is one item.
    let item = text_shape(items, definitions, 0).filter(|item| !matches!(item, Text::List(_)));
    Some(Text::List(Box::new(item.unwrap_or(Text::Json))))
}

fn list_items<'a>(schema: &'a Value, definitions: &'a Map<String, Value>) -> Option<&'a Value> {
    let mut schema = follow(schema, definitions);
    // An optional list is `anyOf` the list and null.
    if let Some(members) = schema.get("anyOf").and_then(Value::as_array) {
        let mut members = members
            .iter()
            .filter(|m| m.get("type").is_none_or(|t| t != "null"));
        match (members.next(), members.next()) {
            (Some(only), None) => schema = follow(only, definitions),
            _ => return None,
        }
    }
    schema.get("items")
}

// The schema of a map's values. For keys that are not any text, the schema says `false` of
// other properties and lists the values under the keys it can describe or name.
fn map_values(schema: &Value) -> Option<&Value> {
    let listed = |under| schema.get(under)?.as_object()?.values().next();
    let others = schema.get("additionalProperties");
    others
        .filter(|values| **values != Value::Bool(false))
        .or_else(|| listed("patternProperties"))
        .or_else(|| listed("properties"))
}

fn property<'a>(schema: &'a Value, name: &str) -> Option<&'a Value> {
    schema.get("properties")?.get(name)
}

fn requires(schema: &Value, name: &str) -> bool {
    schema
        .get("required")
        .and_then(Value::as_array)
        .is_some_and(|all| all.iter().any(|v| v == name))
}

fn follow<'a>(mut schema: &'a Value, definitions: &'a Map<String, Value>) -> &'a Value {
    for _ in 0..16 {
        let target = schema
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|r| r.strip_prefix("#/$defs/"))
            .and_then(|name| definitions.get(name));
        match target {
            Some(target) => schema = target,
            None => break,
        }
    }
    schema
}

fn text_shape(schema: &Value, definitions: &Map<String, Value>, depth: u8) -> Option<Text> {
    if depth > 8 {
        return Some(Text::Plain);
    }
    let schema = follow(schema, definitions);
    let named = |name: &str| match name {
        "string" | "null" => Some(Text::Plain),
        "integer" => Some(Text::Integer),
        "number" => Some(Text::Number),
        "boolean" => Some(Text::Boolean),
        "array" => {
            let item = match schema.get("items") {
                Some(items) => text_shape(items, definitions, depth + 1)?,
                None => Text::Plain,
            };
            (!matches!(item, Text::List(_))).then(|| Text::List(Box::new(item)))
        }
        _ => None,
    };
    match schema.get("type") {
        Some(Value::String(name)) => return named(name),
        Some(Value::Array(names)) => {
            let mut shapes = Vec::new();
            for name in names.iter().filter_map(Value::as_str) {
                if name != "null" {
                    shapes.push(named(name)?);
                }
            }
            return Some(common(shapes));
        }
        _ => {}
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(members) = schema.get(key).and_then(Value::as_array) {
            let mut shapes = Vec::new();
            for member in members {
                if member.get("type").and_then(Value::as_str) != Some("null") {
                    shapes.push(text_shape(member, definitions, depth + 1)?);
                }
            }
            return Some(common(shapes));
        }
    }
    Some(Text::Plain)
}

fn common(mut shapes: Vec<Text>) -> Text {
    shapes.dedup();
    match shapes.len() {
        1 => shapes.remove(0),
        _ => Text::Plain,
    }
}
