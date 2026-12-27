use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, header::CONTENT_TYPE};
use serde::de::{self, DeserializeOwned, Deserializer, IgnoredAny};

use super::budget::{
    self, Budget, Counted, LEAST_WORK, Limit, MOST_IN_THE_MAKING, MOST_TAGGED, MOST_UNTAGGED,
    WORK_PER_BYTE,
};
use super::de::{BindError, Node, Segment};
use super::json::{self, Refused};
use super::{FieldInfo, FieldKind, FieldSource, Request, RequestInfo, Text, form, stacked};
use crate::auth::{Principal, RequestHead};
use crate::errors::{ApiError, cut_key, cut_path};
use crate::pipeline::Payload;
use crate::upload::{Accepts, Memory, RawBody};
use crate::validation::MAX_INTERNATIONAL_BYTES;

// Room on the stack for each level of a body, for the recursion of a type that binding does not
// count, such as serde's own over what it has buffered for a type without `#[dto]`.
const STACK_PER_LEVEL: usize = 128 * 1024;
const MOST_LEVELS: usize = 128;

pub(crate) struct Incoming<'a> {
    pub(crate) endpoint: &'a str,
    pub(crate) head: &'a RequestHead,
    pub(crate) params: Result<&'a [(String, String)], ()>,
    pub(crate) principal: Option<&'a Principal>,
    pub(crate) body: Payload,
    pub(crate) body_limit: usize,
    // For a raw body.
    pub(crate) accepts: Option<&'a Accepts>,
    pub(crate) memory: Memory,
}

// The values of a request's fields, each from its own source, in the order the request's shape
// lists them. Generated code builds the request from these and from nothing else.
pub struct Binder {
    fields: std::vec::IntoIter<(String, Node)>,
    rests: std::vec::IntoIter<Node>,
    budget: Rc<Budget>,
}

impl Binder {
    pub fn field(&mut self) -> Slot {
        let field = self.fields.next();
        let (name, node) = field.unwrap_or((String::new(), Node::Missing));
        let budget = self.budget.clone();
        Slot { name, node, budget }
    }

    // What a flattened map or enum reads: the keys that no field names.
    pub fn rest<T: DeserializeOwned>(&mut self) -> Result<T, BindError> {
        let node = self.rests.next().unwrap_or(Node::Missing);
        let node = Counted::new(stacked(node), &self.budget);
        self.budget.read(size_of::<T>(), || T::deserialize(node))
    }
}

pub struct Slot {
    name: String,
    node: Node,
    budget: Rc<Budget>,
}

impl Slot {
    pub fn present(&self) -> bool {
        !matches!(self.node, Node::Missing)
    }

    pub fn read<T: DeserializeOwned>(self) -> Result<T, BindError> {
        // What serde_json refuses is read again, to say where and why.
        if let Node::Json(raw) = &self.node {
            let budget = &self.budget;
            if let Some(value) = budget.attempt(|| json::read(&raw.text, budget)) {
                return Ok(value);
            }
        }
        self.read_with(|node| T::deserialize(node))
    }

    pub fn read_with<T>(
        self,
        read: impl FnOnce(Counted<'_, serde_stacker::Deserializer<Node>>) -> Result<T, BindError>,
    ) -> Result<T, BindError> {
        // What is read piece by piece has to be JSON, which only reading all of it says.
        if matches!(&self.node, Node::Json(raw) if !json::valid(&raw.text)) {
            return Err(BindError::new("is not valid JSON"));
        }
        let node = Counted::new(stacked(self.node), &self.budget);
        let value = self.budget.read(size_of::<T>(), || read(node));
        value.map_err(|e| e.under(Segment::Key(self.name)))
    }
}

// A type with fields that come from elsewhere than the body implements `Deserialize` with
// this, which refuses. Whatever read it that way, such as `axum::Json` on a route of the
// application's own, would take those fields from what a client sends.
pub fn outside_binding<'de, T, D: Deserializer<'de>>(_: D) -> Result<T, D::Error> {
    let message = "this type is bound by hworks, and nothing else can read it: in a test, read a \
                   response with `json()`";
    Err(de::Error::custom(message))
}

// Every name a field takes, with the index of the field if it reads that name from the body.
type Names<'a> = HashMap<&'a str, Option<usize>>;

fn names_of(field: &FieldInfo) -> impl Iterator<Item = &str> {
    std::iter::once(field.serde_name.as_str()).chain(field.aliases.iter().copied())
}

pub(crate) async fn bind<R: Request>(
    info: &RequestInfo,
    incoming: Incoming<'_>,
) -> Result<R, ApiError> {
    let params = incoming
        .params
        .map_err(|()| ApiError::bad_request("the request path is not valid"))?;
    let mut values: Vec<Node> = info.fields.iter().map(|_| Node::Missing).collect();
    claims(info, incoming.principal, &mut values)?;
    let mut rests: Vec<Node> = info
        .open_fields
        .iter()
        .map(|_| Node::Map(Vec::new()))
        .collect();

    let mut names = Names::new();
    for (index, field) in info.fields.iter().enumerate() {
        let index = (field.source == FieldSource::Body).then_some(index);
        names.extend(names_of(field).map(|name| (name, index)));
    }

    // How deep the client's JSON goes, and how much it sent, white space between values apart,
    // which bounds what is read of it.
    let mut depth = 0;
    let headers = incoming.head.headers.values().map(|value| value.len());
    let mut sent_bytes = incoming.head.uri.query().map_or(0, str::len) + headers.sum::<usize>();
    // A JSON body, kept to say that it is not one, which its values may only show as they are read.
    let mut json_sent = None;
    let raw = info.fields.iter().position(|f| f.kind == FieldKind::Raw);
    if info.reads_body() {
        match (incoming.body, raw) {
            (Payload::Unread(body), Some(raw)) => {
                let (accepts, limit) = (incoming.accepts, incoming.body_limit);
                let headers = &incoming.head.headers;
                let body = RawBody::received(accepts, headers, body, limit, incoming.memory)?;
                values[raw] = Node::Raw(body);
            }
            (body, _) if info.form => {
                let sent = form::read(info, incoming.head, body, incoming.body_limit).await?;
                sent_bytes += sent.iter().map(|(k, v)| k.len() + v.size()).sum::<usize>();
                form_body(info, sent, &names, &mut values, &mut rests)?;
            }
            (Payload::Read(bytes), _) if !bytes.is_empty() => {
                json_sent = Some(bytes.clone());
                let (deep, spaces) =
                    json_body(info, incoming.head, &bytes, &names, &mut values, &mut rests)?;
                depth = deep;
                sent_bytes += bytes.len().saturating_sub(spaces);
            }
            _ => {}
        }
    }

    let query = query(incoming.head);
    for (field, value) in info.fields.iter().zip(&mut values) {
        let texts = match field.source {
            FieldSource::Route => params
                .iter()
                .filter(|(name, _)| *name == field.wire_name)
                .map(|(_, value)| value.clone())
                .collect(),
            FieldSource::Header => header(incoming.head, field)?,
            FieldSource::Query => {
                let mut found = names_of(field).filter_map(|name| query.get(name));
                let texts = found.next().cloned().unwrap_or_default();
                if found.next().is_some() {
                    let twice = BindError::at(&field.serde_name, "must be given only once");
                    return Err(reject(info, twice));
                }
                texts
            }
            FieldSource::Claim | FieldSource::Body => continue,
        };
        if !texts.is_empty() {
            *value = Node::Text(texts);
        }
    }

    if info.deny_unknown_fields
        && info.rest == FieldSource::Query
        && let Some(key) = query.keys().find(|key| !names.contains_key(key.as_str()))
    {
        return Err(reject(info, BindError::at(key, "is not expected")));
    }

    for (field, value) in info.fields.iter().zip(&mut values) {
        if field.text.holds_json()
            && let Node::Text(texts) = value
        {
            for text in texts.iter() {
                let (deep, spaces) = json::depth(text.as_bytes());
                depth = depth.max(deep);
                sent_bytes = sent_bytes.saturating_sub(spaces);
            }
            *value = parse(std::mem::take(texts), &field.text)
                .map_err(|e| reject(info, e.under(Segment::Key(field.serde_name.clone()))))?;
        }
    }

    let names = info.fields.iter().map(|f| f.serde_name.clone());
    let fields: Vec<(String, Node)> = names.zip(values).collect();
    let budget = Rc::new(Budget::new(incoming.body_limit, sent_bytes));
    let mut binder = Binder {
        fields: fields.into_iter(),
        rests: rests.into_iter(),
        budget: budget.clone(),
    };
    let room = depth.min(MOST_LEVELS) * STACK_PER_LEVEL;
    let deep = MOST_LEVELS * STACK_PER_LEVEL;
    let request = budget::during(budget.clone(), || {
        stacker::maybe_grow(room, deep, || R::bind(&mut binder))
    });
    if let Some(limit) = budget.refused() {
        let (endpoint, body_limit) = (incoming.endpoint, incoming.body_limit);
        report(endpoint, body_limit, &budget, limit);
        if limit == Limit::Depth {
            // The answer to a body that is nested too deeply, under the field it was read for.
            let too_deep = BindError::new(json::TOO_DEEP);
            let field = request.err().and_then(|e| e.path.into_iter().next());
            let too_deep = match field {
                Some(field) => too_deep.under(field),
                None => too_deep,
            };
            return Err(reject(info, too_deep));
        }
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "the body expands to too much memory",
        ));
    }
    request.map_err(|error| match &json_sent {
        Some(body) if !json::valid(body) => ApiError::bad_request(NOT_JSON),
        _ => reject(info, error),
    })
}

// Why `within` read nothing.
#[cfg(feature = "remote")]
pub(crate) enum Unfit {
    // It would take too much memory or time.
    TooMuch,
    Invalid(serde_json::Error),
}

// Reads JSON that no endpoint reads, as `what`, within what a request with a body of up to
// `body_limit` bytes may take.
#[cfg(feature = "remote")]
pub(crate) fn within<T: DeserializeOwned>(
    text: &[u8],
    what: &str,
    body_limit: usize,
) -> Result<T, Unfit> {
    let (depth, spaces) = json::depth(text);
    let budget = Rc::new(Budget::new(body_limit, text.len() - spaces));
    let room = depth.min(MOST_LEVELS) * STACK_PER_LEVEL;
    let deep = MOST_LEVELS * STACK_PER_LEVEL;
    let value = budget::during(budget.clone(), || {
        stacker::maybe_grow(room, deep, || {
            let mut json = serde_json::Deserializer::from_slice(text);
            let counted = Counted::new(&mut json, &budget);
            let value = budget.read(size_of::<T>(), || T::deserialize(counted))?;
            json.end()?;
            Ok(value)
        })
    });
    let Some(limit) = budget.refused() else {
        return value.map_err(Unfit::Invalid);
    };
    report(what, body_limit, &budget, limit);
    Err(match limit {
        Limit::Depth => Unfit::Invalid(de::Error::custom(json::TOO_DEEP)),
        _ => Unfit::TooMuch,
    })
}

const NOT_JSON: &str = "the request body is not valid JSON";

// Says which limit a request came to, for whoever runs the application.
fn report(endpoint: &str, body_limit: usize, budget: &Budget, limit: Limit) {
    match limit {
        Limit::Memory => tracing::debug!(
            target: "hworks",
            "`{endpoint}`: a request needed more than {} bytes of memory, which is 8 times the \
             body limit of {body_limit} and never less than 256 KiB: raise `max_body` to lift it",
            budget.memory(),
        ),
        Limit::Work => tracing::debug!(
            target: "hworks",
            "`{endpoint}`: a request took more than {} units of work to read, one for each value \
             and for each byte of text: it may take {WORK_PER_BYTE} for each byte it sent that is \
             not white space, and never fewer than {LEAST_WORK}. An untagged enum reads a value \
             again for each variant that it tries",
            budget.limit(),
        ),
        Limit::Hosts => tracing::debug!(
            target: "hworks",
            "`{endpoint}`: a request had more than {MAX_INTERNATIONAL_BYTES} bytes of \
             international host names in its URLs, which cost far more to read than other text",
        ),
        Limit::Untagged => tracing::debug!(
            target: "hworks",
            "`{endpoint}`: a request had untagged enums more than {MOST_UNTAGGED} deep inside each \
             other, each of which tries all of its variants again",
        ),
        Limit::Tagged => tracing::debug!(
            target: "hworks",
            "`{endpoint}`: a request had tagged values more than {MOST_TAGGED} deep inside each \
             other, each of which is read from a copy of it",
        ),
        Limit::Depth => tracing::debug!(
            target: "hworks",
            "`{endpoint}`: a request had values inside each other whose types come to more than \
             {MOST_IN_THE_MAKING} bytes: box what a type that holds itself keeps inline",
        ),
    }
}

fn form_body(
    info: &RequestInfo,
    mut sent: BTreeMap<String, Node>,
    names: &Names<'_>,
    values: &mut [Node],
    rests: &mut [Node],
) -> Result<(), ApiError> {
    for (field, value) in info.fields.iter().zip(values) {
        if field.source != FieldSource::Body {
            continue;
        }
        let mut found = names_of(field).filter_map(|name| sent.remove(name));
        if let Some(node) = found.next() {
            *value = node;
        }
        if found.next().is_some() {
            let twice = BindError::at(&field.serde_name, "must be given only once");
            return Err(reject(info, twice));
        }
    }
    sent.retain(|name, _| !names.contains_key(name.as_str()));

    if info.deny_unknown_fields
        && info.open_fields.is_empty()
        && let Some(key) = sent.keys().next()
    {
        return Err(reject(info, BindError::at(key, "is not expected")));
    }
    for (text, rest) in info.open_fields.iter().zip(rests) {
        let mut entries = Vec::new();
        for (name, node) in &sent {
            let Node::Text(texts) = node else { continue };
            let node = if text.holds_json() {
                parse(texts.clone(), text)
                    .map_err(|e| reject(info, e.under(Segment::Key(name.clone()))))?
            } else {
                Node::Text(texts.clone())
            };
            entries.push((name.clone(), node));
        }
        *rest = Node::Map(entries);
    }
    Ok(())
}

fn json_body(
    info: &RequestInfo,
    head: &RequestHead,
    body: &Bytes,
    names: &Names<'_>,
    values: &mut [Node],
    rests: &mut [Node],
) -> Result<(usize, usize), ApiError> {
    let essence = essence(&head.headers);
    let is_json = essence == "application/json"
        || (essence.starts_with("application/") && essence.ends_with("+json"));
    if !is_json {
        return Err(ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "send the body as application/json",
        ));
    }
    let open = !info.open_fields.is_empty();
    let deny_unknown = info.deny_unknown_fields && !open;
    let picked = json::pick(body, names, deny_unknown).map_err(|refused| match refused {
        Refused::NotAnObject => ApiError::bad_request("the request body must be a JSON object"),
        Refused::NotJson => ApiError::bad_request(NOT_JSON),
        Refused::Field(error) => reject(info, error),
    })?;
    // A flattened part reads the whole body again, piece by piece.
    if open && !json::valid(body) {
        return Err(ApiError::bad_request(NOT_JSON));
    }
    for (index, raw) in picked.values {
        values[index] = Node::Json(raw.into());
    }
    if open {
        let taken: HashSet<String> = names.keys().map(|name| (*name).to_owned()).collect();
        let taken = Arc::new(taken);
        for rest in rests {
            *rest = Node::Rest(body.clone(), taken.clone());
        }
    }
    Ok((picked.depth, picked.spaces))
}

fn claims(
    info: &RequestInfo,
    principal: Option<&Principal>,
    values: &mut [Node],
) -> Result<(), ApiError> {
    for (field, value) in info.fields.iter().zip(values) {
        if field.source != FieldSource::Claim {
            continue;
        }
        match principal.and_then(|p| p.claim_value(&field.wire_name)) {
            Some(claim) if !claim.is_null() => *value = Node::Claim(claim),
            _ if field.optional => {}
            _ => {
                return Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    format!("your sign-in lacks the `{}` claim", field.wire_name),
                ));
            }
        }
    }
    Ok(())
}

fn query(head: &RequestHead) -> BTreeMap<String, Vec<String>> {
    let mut query: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let text = head.uri.query().unwrap_or_default();
    for (key, value) in form_urlencoded::parse(text.as_bytes()) {
        query
            .entry(key.into_owned())
            .or_default()
            .push(value.into_owned());
    }
    query
}

fn header(head: &RequestHead, field: &FieldInfo) -> Result<Vec<String>, ApiError> {
    let mut values = Vec::new();
    for value in head.headers.get_all(field.wire_name.as_str()) {
        let text = std::str::from_utf8(value.as_bytes())
            .map_err(|_| ApiError::invalid(&field.wire_name, "must be text"))?;
        // To HTTP, a list on one line with commas is the same as one on several lines.
        if field.repeated {
            if !items(text, &mut values) {
                return Err(ApiError::invalid(&field.wire_name, "has an unclosed quote"));
            }
        } else {
            values.push(text.to_owned());
        }
    }
    Ok(values)
}

// The items of a list on one line. A comma inside a quoted string is part of its item. `false`
// for a quote that is never closed, which would take in whatever a proxy appends.
fn items(line: &str, items: &mut Vec<String>) -> bool {
    let (mut start, mut quoted, mut escaped) = (0, false, false);
    let mut add = |item: &str| {
        let item = item.trim_matches([' ', '\t']);
        if !item.is_empty() {
            items.push(unquote(item));
        }
    };
    for (index, c) in line.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted => {
                add(&line[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    add(&line[start..]);
    !quoted
}

// A quoted string stands for what is inside it. Anything else stands for itself.
fn unquote(item: &str) -> String {
    let inner = item.strip_prefix('"').and_then(|i| i.strip_suffix('"'));
    let Some(inner) = inner else {
        return item.to_owned();
    };
    let mut text = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => text.extend(chars.next()),
            '"' => return item.to_owned(),
            _ => text.push(c),
        }
    }
    text
}

// A form field that holds JSON.
fn parse(mut values: Vec<String>, shape: &Text) -> Result<Node, BindError> {
    if let Text::List(item) = shape {
        let items = values.into_iter().enumerate().map(|(index, value)| {
            parse(vec![value], item).map_err(|e| e.under(Segment::Index(index)))
        });
        return items.collect::<Result<_, _>>().map(Node::List);
    }
    let (Some(value), true) = (values.pop(), values.is_empty()) else {
        return Err(BindError::new("must be given only once"));
    };
    if !matches!(shape, Text::Json) {
        return Ok(Node::Text(vec![value]));
    }
    let json = value.trim_ascii();
    match serde_json::from_str::<IgnoredAny>(json) {
        Ok(_) if json::too_deep(json.as_bytes()) => Err(BindError::new(json::TOO_DEEP)),
        Ok(_) => Ok(Node::Json(Bytes::copy_from_slice(json.as_bytes()).into())),
        // A variant without data, of an enum that also has data, may be sent by name.
        Err(_) if !json.starts_with(['{', '[', '"']) => Ok(Node::Text(vec![value])),
        Err(_) => Err(BindError::new("is not valid JSON")),
    }
}

// The content type without its parameters, in lower case.
pub(crate) fn essence(headers: &HeaderMap) -> String {
    let sent = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok());
    essence_of(sent.unwrap_or_default())
}

pub(crate) fn essence_of(content_type: &str) -> String {
    let name = content_type.split(';').next().unwrap_or_default();
    name.trim().to_ascii_lowercase()
}

fn reject(info: &RequestInfo, error: BindError) -> ApiError {
    let mut path = error.path.into_iter();
    let Some(Segment::Key(first)) = path.next() else {
        return ApiError::bad_request(format!("the request {}", error.message));
    };
    let mut key = info
        .fields
        .iter()
        .find(|f| names_of(f).any(|name| name == first))
        .map_or_else(|| cut_key(&first).into_owned(), |f| f.wire_name.clone());
    for segment in path {
        match segment {
            Segment::Key(name) => {
                key.push('.');
                key.push_str(&cut_key(&name));
            }
            Segment::Index(index) => key.push_str(&format!("[{index}]")),
        }
    }
    ApiError::invalid(cut_path(&key), error.message)
}
