use std::any::type_name;
use std::collections::HashSet;
use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;

use axum::body::Bytes;
use serde::de::value::StringDeserializer;
use serde::de::{
    self, Deserialize, DeserializeOwned, DeserializeSeed, Deserializer, EnumAccess, Expected,
    IgnoredAny, IntoDeserializer, MapAccess, SeqAccess, Unexpected, VariantAccess, Visitor,
};
use serde_json::Value;

use super::json::{self, Raw};
use crate::upload::{Attachment, HANDOVER, RawBody, UploadStream, UploadedFile, hand_over};

// A value not yet read. Where it came from decides how it is read.
pub enum Node {
    Missing,
    Claim(Value),
    // From the route, the query string, a header or a form.
    Text(Vec<String>),
    // A value of the body as JSON text, checked for how deep it goes.
    Json(Raw),
    // The keys of a JSON body that are not among the names.
    Rest(Bytes, Arc<HashSet<String>>),
    // What is left of a form.
    Map(Vec<(String, Node)>),
    List(Vec<Node>),
    Files(Vec<UploadedFile>),
    Stream(UploadStream),
    Raw(RawBody),
}

const MAX_KEY_CHARS: usize = 256;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Segment {
    Key(String),
    Index(usize),
}

#[derive(Debug)]
pub struct BindError {
    pub(crate) path: Vec<Segment>,
    pub(crate) message: String,
}

impl BindError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            path: Vec::new(),
            message: message.into(),
        }
    }

    // For a type that startup refuses, so that it is never built.
    pub fn unsupported() -> Self {
        Self::new("is invalid")
    }

    pub(crate) fn under(mut self, segment: Segment) -> Self {
        self.path.insert(0, segment);
        self
    }

    pub(crate) fn at(field: &str, message: &str) -> Self {
        // A client chooses how long a key that no field takes is.
        let field = field.chars().take(MAX_KEY_CHARS).collect();
        Self::new(message).under(Segment::Key(field))
    }

    pub(crate) fn required() -> Self {
        Self::new("is required")
    }
}

// The names a client may use that errors do not report, of one type or one struct variant.
// `#[request]`, `#[dto]` and `#[response]` submit them.
pub struct Renamed {
    // The full name of a marker beside the type: the type's own, behind `__NamesOf`.
    pub beside: fn() -> &'static str,
    pub variant: &'static str,
    // What a client sends, what a path then says, and what a map key says.
    pub sent: &'static [(&'static str, &'static str, &'static str)],
}

inventory::collect!(Renamed);

// Whether `full`, the full name of a type, is that of the type the marker is beside.
fn is_beside(marker: &str, full: &str) -> bool {
    marker.rsplit_once("__NamesOf").is_some_and(|(path, name)| {
        let rest = full.strip_prefix(path).and_then(|s| s.strip_prefix(name));
        rest.is_some_and(|generics| generics.is_empty() || generics.starts_with('<'))
    })
}

// `of` is the full name of the type being read: serde passes only the last one.
fn renamed(of: &str, variant: &str, sent: &str) -> Option<(&'static str, &'static str)> {
    inventory::iter::<Renamed>
        .into_iter()
        .filter(|r| r.variant == variant && is_beside((r.beside)(), of))
        .flat_map(|r| r.sent)
        .find(|(from, ..)| *from == sent)
        .map(|&(_, path, key)| (path, key))
}

impl BindError {
    // Gives the field or the variant that the path starts with the name validation gives it.
    fn renamed(mut self, of: &str, variant: &str) -> Self {
        if let Some(Segment::Key(sent)) = self.path.first_mut()
            && let Some((path, _)) = renamed(of, variant, sent)
        {
            *sent = path.to_owned();
        }
        self
    }
}

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BindError {}

fn one_of(names: &[&str]) -> BindError {
    let names: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
    BindError::new(format!("must be one of {}", names.join(", ")))
}

impl de::Error for BindError {
    fn custom<T: fmt::Display>(_: T) -> Self {
        Self::new("is invalid")
    }

    fn missing_field(field: &'static str) -> Self {
        Self::at(field, "is required")
    }

    fn duplicate_field(field: &'static str) -> Self {
        Self::at(field, "must be given only once")
    }

    fn unknown_field(field: &str, _: &'static [&'static str]) -> Self {
        Self::at(field, "is not expected")
    }

    fn unknown_variant(_: &str, expected: &'static [&'static str]) -> Self {
        one_of(expected)
    }

    fn invalid_length(_: usize, _: &dyn Expected) -> Self {
        Self::new("has the wrong number of items")
    }

    fn invalid_value(unexpected: Unexpected<'_>, _: &dyn Expected) -> Self {
        match unexpected {
            Unexpected::Signed(_) | Unexpected::Unsigned(_) => Self::new("is out of range"),
            _ => Self::new("is invalid"),
        }
    }
}

enum Scalar {
    Text(String),
    Json(Value),
}

impl Node {
    fn single(self) -> Result<Scalar, BindError> {
        // Stands for an object or a list, which no single value can be: they are not read.
        let container = Scalar::Json(Value::Array(Vec::new()));
        match self {
            Node::Text(mut values) => match (values.pop(), values.is_empty()) {
                (Some(value), true) => Ok(Scalar::Text(value)),
                _ => Err(BindError::new("must be given only once")),
            },
            Node::Claim(Value::String(text)) => Ok(Scalar::Text(text)),
            Node::Claim(value) => Ok(Scalar::Json(value)),
            Node::Json(raw) => match raw.text.first() {
                Some(b'{' | b'[') => Ok(container),
                _ => json::scalar(&raw.text).map(Scalar::Json),
            },
            Node::Rest(..) | Node::Map(_) | Node::List(_) => Ok(container),
            Node::Files(_) | Node::Stream(_) | Node::Raw(_) => {
                Err(BindError::new("must not be a file"))
            }
            Node::Missing => Err(BindError::required()),
        }
    }

    // The bytes of text that a field of a form holds.
    pub(super) fn size(&self) -> usize {
        match self {
            Node::Text(texts) => texts.iter().map(String::len).sum(),
            _ => 0,
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Node::Missing => true,
            Node::Claim(value) => value.is_null(),
            Node::Json(raw) => raw.text.as_ref() == b"null",
            Node::Text(values) => values.is_empty(),
            Node::Files(files) => files.is_empty(),
            Node::Rest(..) | Node::Map(_) | Node::List(_) | Node::Stream(_) | Node::Raw(_) => false,
        }
    }

    fn present(&self) -> Result<(), BindError> {
        match self {
            Node::Missing => Err(BindError::required()),
            _ => Ok(()),
        }
    }
}

pub(crate) fn number_error(text: &str, otherwise: &str) -> BindError {
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        BindError::new("is out of range")
    } else {
        BindError::new(otherwise)
    }
}

fn json_integer<'de, V: Visitor<'de>>(value: &Value, visitor: V) -> Result<V::Value, BindError> {
    if let Value::Number(number) = value {
        if let Some(n) = number.as_u64() {
            return visitor.visit_u64(n);
        }
        if let Some(n) = number.as_i64() {
            return visitor.visit_i64(n);
        }
    }
    Err(BindError::new("must be a whole number"))
}

macro_rules! integers {
    ($($method:ident $visit:ident $ty:ty,)*) => {$(
        fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
            match self.single()? {
                Scalar::Text(text) => match text.parse::<$ty>() {
                    Ok(number) => visitor.$visit(number),
                    Err(_) => Err(number_error(&text, "must be a whole number")),
                },
                Scalar::Json(value) => json_integer(&value, visitor),
            }
        }
    )*};
}

macro_rules! floats {
    ($($method:ident $visit:ident $ty:ty,)*) => {$(
        fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
            let number = match self.single()? {
                Scalar::Text(text) => text.parse::<$ty>().ok(),
                Scalar::Json(value) => value.as_f64().map(|n| n as $ty),
            };
            match number {
                Some(number) if number.is_finite() => visitor.$visit(number),
                _ => Err(BindError::new("must be a number")),
            }
        }
    )*};
}

fn texts(values: Vec<String>) -> impl Iterator<Item = Node> {
    values.into_iter().map(|v| Node::Text(vec![v]))
}

fn claims<'de, V: Visitor<'de>>(value: Value, visitor: V) -> Result<V::Value, BindError> {
    match value {
        Value::Null => visitor.visit_unit(),
        Value::Bool(value) => visitor.visit_bool(value),
        Value::Number(number) => match (number.as_u64(), number.as_i64(), number.as_f64()) {
            (Some(n), _, _) => visitor.visit_u64(n),
            (_, Some(n), _) => visitor.visit_i64(n),
            (_, _, Some(n)) => visitor.visit_f64(n),
            _ => Err(BindError::new("must be a number")),
        },
        Value::String(text) => visitor.visit_string(text),
        Value::Array(items) => list(items.into_iter().map(Node::Claim), visitor),
        Value::Object(map) => entries(
            map.into_iter().map(|(k, v)| (k, Node::Claim(v))).collect(),
            visitor,
        ),
    }
}

impl<'de> Deserializer<'de> for Node {
    type Error = BindError;

    integers! {
        deserialize_i8 visit_i8 i8,
        deserialize_i16 visit_i16 i16,
        deserialize_i32 visit_i32 i32,
        deserialize_i64 visit_i64 i64,
        deserialize_i128 visit_i128 i128,
        deserialize_u8 visit_u8 u8,
        deserialize_u16 visit_u16 u16,
        deserialize_u32 visit_u32 u32,
        deserialize_u64 visit_u64 u64,
        deserialize_u128 visit_u128 u128,
    }

    floats! {
        deserialize_f32 visit_f32 f32,
        deserialize_f64 visit_f64 f64,
    }

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        match self {
            Node::Missing => Err(BindError::required()),
            Node::Text(mut values) if values.len() == 1 => {
                visitor.visit_string(values.pop().unwrap_or_default())
            }
            Node::Text(values) => list(texts(values), visitor),
            Node::List(items) => list(items.into_iter(), visitor),
            Node::Claim(value) => claims(value, visitor),
            Node::Json(raw) => match raw.text.first() {
                Some(b'{') => json::object(raw, None, visitor),
                Some(b'[') => json::array(raw, visitor),
                _ => claims(json::scalar(&raw.text)?, visitor),
            },
            Node::Rest(body, skip) => json::object(body.into(), Some(&skip), visitor),
            Node::Map(map) => entries(map, visitor),
            Node::Files(_) | Node::Stream(_) | Node::Raw(_) => {
                Err(BindError::new("must not be a file"))
            }
        }
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        let value = match self.single()? {
            Scalar::Text(text) => text.parse().ok(),
            Scalar::Json(value) => value.as_bool(),
        };
        match value {
            Some(value) => visitor.visit_bool(value),
            None => Err(BindError::new("must be true or false")),
        }
    }

    fn deserialize_char<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        let text = match self.single()? {
            Scalar::Text(text) | Scalar::Json(Value::String(text)) => text,
            Scalar::Json(_) => return Err(BindError::new("must be a single character")),
        };
        let mut chars = text.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => visitor.visit_char(c),
            _ => Err(BindError::new("must be a single character")),
        }
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        match self.single()? {
            Scalar::Text(text) | Scalar::Json(Value::String(text)) => visitor.visit_string(text),
            Scalar::Json(_) => Err(BindError::new("must be text")),
        }
    }

    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        self.deserialize_str(visitor)
    }

    fn deserialize_bytes<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        self.deserialize_any(visitor)
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        self.deserialize_any(visitor)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        if self.is_empty() {
            visitor.visit_none()
        } else {
            visitor.visit_some(self)
        }
    }

    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        self.present()?;
        // What is JSON has to say `null`, as it has to for serde_json.
        let null = match &self {
            Node::Json(_) | Node::Claim(_) => self.is_empty(),
            _ => true,
        };
        if !null {
            return Err(BindError::new("must be null"));
        }
        visitor.visit_unit()
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        visitor: V,
    ) -> Result<V::Value, BindError> {
        self.deserialize_unit(visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, BindError> {
        if name != HANDOVER {
            return visitor.visit_newtype_struct(self);
        }
        match self {
            Node::Files(mut files) => match (files.pop(), files.is_empty()) {
                (Some(file), true) => hand_over(Attachment::File(file), visitor),
                _ => Err(BindError::new("must be given only once")),
            },
            Node::Stream(stream) => hand_over(Attachment::Stream(stream), visitor),
            Node::Raw(body) => hand_over(Attachment::Raw(body), visitor),
            Node::Missing => Err(BindError::required()),
            _ => Err(BindError::new("must be a file")),
        }
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        match self {
            Node::Text(values) => list(texts(values), visitor),
            Node::List(items) => list(items.into_iter(), visitor),
            Node::Files(files) => list(files.into_iter().map(|f| Node::Files(vec![f])), visitor),
            Node::Claim(Value::Array(items)) => list(items.into_iter().map(Node::Claim), visitor),
            Node::Claim(one) if !one.is_null() => list(std::iter::once(Node::Claim(one)), visitor),
            Node::Json(raw) if raw.text.first() == Some(&b'[') => json::array(raw, visitor),
            Node::Missing => Err(BindError::required()),
            _ => Err(BindError::new("must be a list")),
        }
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        _: usize,
        visitor: V,
    ) -> Result<V::Value, BindError> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: usize,
        visitor: V,
    ) -> Result<V::Value, BindError> {
        self.deserialize_seq(visitor)
    }

    // Serde also reads a struct with a flattened field as a map.
    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        let of = type_name::<V::Value>();
        let read = match self {
            Node::Claim(Value::Object(map)) => claims(Value::Object(map), visitor),
            Node::Json(raw) if raw.text.first() == Some(&b'{') => json::object(raw, None, visitor),
            Node::Rest(body, skip) => json::object(body.into(), Some(&skip), visitor),
            Node::Map(map) => entries(map, visitor),
            Node::Missing => Err(BindError::required()),
            _ => Err(BindError::new("must be an object")),
        };
        read.map_err(|e| e.renamed(of, ""))
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, BindError> {
        self.deserialize_map(visitor)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, BindError> {
        let (variant, content) = match self {
            Node::Text(mut values) => match (values.pop(), values.is_empty()) {
                (Some(variant), true) => (variant, None),
                _ => return Err(BindError::new("must be given only once")),
            },
            Node::Claim(Value::String(variant)) => (variant, None),
            Node::Claim(Value::Object(map)) if map.len() == 1 => match map.into_iter().next() {
                Some((variant, content)) => (variant, Some(Node::Claim(content))),
                None => return Err(one_of(variants)),
            },
            Node::Json(raw) => match raw.text.first() {
                Some(b'"') => match json::scalar(&raw.text)? {
                    Value::String(variant) => (variant, None),
                    _ => return Err(one_of(variants)),
                },
                Some(b'{') => match json::only_entry(raw) {
                    Some((variant, content)) => (variant, Some(Node::Json(content))),
                    None => return Err(one_of(variants)),
                },
                _ => return Err(one_of(variants)),
            },
            // A flattened enum is the first key that names one of its variants.
            Node::Rest(body, skip) => match json::first_entry(body.into(), &skip, variants) {
                Some((variant, content)) if json::too_deep(&content.text) => {
                    return Err(BindError::at(&variant, json::TOO_DEEP));
                }
                Some((variant, content)) => (variant, Some(Node::Json(content))),
                None => return Err(one_of(variants)),
            },
            Node::Missing => return Err(BindError::required()),
            _ => return Err(one_of(variants)),
        };
        let of = type_name::<V::Value>();
        let published = renamed(of, "", &variant).map(|(path, _)| path.to_owned());
        visitor.visit_enum(Variant {
            of,
            published: published.unwrap_or_else(|| variant.clone()),
            variant,
            content,
        })
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        self.deserialize_str(visitor)
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        visitor.visit_unit()
    }
}

fn list<'de, V: Visitor<'de>>(
    items: impl Iterator<Item = Node>,
    visitor: V,
) -> Result<V::Value, BindError> {
    let mut access = List {
        items,
        next: 0usize,
    };
    let value = visitor.visit_seq(&mut access)?;
    if access.items.next().is_some() {
        return Err(BindError::new("has the wrong number of items"));
    }
    Ok(value)
}

struct List<I> {
    items: I,
    next: usize,
}

impl<'de, I: Iterator<Item = Node>> SeqAccess<'de> for List<I> {
    type Error = BindError;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, BindError> {
        let Some(item) = self.items.next() else {
            return Ok(None);
        };
        let index = self.next;
        self.next += 1;
        seed.deserialize(item)
            .map(Some)
            .map_err(|e| e.under(Segment::Index(index)))
    }
}

fn entries<'de, V: Visitor<'de>>(
    map: Vec<(String, Node)>,
    visitor: V,
) -> Result<V::Value, BindError> {
    visitor.visit_map(Entries {
        rest: map.into_iter(),
        current: None,
    })
}

// Reads a key as text, so that number, boolean and enum keys read as they do in serde_json.
// `quoted` is the key as the body has it. Also gives the key as it is written, which is how an
// error names it.
pub(super) fn key<'de, K: DeserializeSeed<'de>>(
    seed: K,
    name: &str,
    quoted: Option<&[u8]>,
) -> Result<(K::Value, String), BindError> {
    let mut written = None;
    let key = Key {
        sent: name.to_owned(),
        quoted,
        written: &mut written,
    };
    match seed.deserialize(key) {
        Ok(value) => Ok((value, written.unwrap_or_else(|| name.to_owned()))),
        Err(error) if error.path.is_empty() => Err(error.under(Segment::Key(name.to_owned()))),
        // An unknown field is already named.
        Err(error) => Err(error),
    }
}

struct Key<'a> {
    sent: String,
    quoted: Option<&'a [u8]>,
    written: &'a mut Option<String>,
}

// Whether serde_json reads `quoted`, a key as JSON text, as a `T`.
fn reads_as_key<T: DeserializeOwned>(quoted: &[u8]) -> bool {
    struct One<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for One<T> {
        type Value = ();

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            map.next_key::<T>()?;
            map.next_value::<IgnoredAny>().map(drop)
        }
    }

    let object = [b"{", quoted, b":0}"].concat();
    let mut json = serde_json::Deserializer::from_slice(&object);
    json.deserialize_map(One::<T>(PhantomData)).is_ok()
}

impl Key<'_> {
    // A number or a boolean is a key exactly when serde_json takes it for one, so it is asked.
    fn is_a<T: DeserializeOwned>(&self) -> bool {
        match self.quoted {
            Some(quoted) => reads_as_key::<T>(quoted),
            None => serde_json::to_vec(&self.sent).is_ok_and(|quoted| reads_as_key::<T>(&quoted)),
        }
    }

    // A whole number that the widest types hold is only too large for this one.
    fn not_whole(&self) -> &'static str {
        match self.is_a::<i128>() || self.is_a::<u128>() {
            true => "is out of range",
            false => "must be a whole number",
        }
    }
}

macro_rules! as_text {
    ($($method:ident)*) => {$(
        fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
            Node::Text(vec![self.sent]).$method(visitor)
        }
    )*};
}

macro_rules! checked {
    ($($method:ident $ty:ty, $otherwise:expr;)*) => {$(
        fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
            if !self.is_a::<$ty>() {
                let otherwise: fn(&Self) -> &'static str = $otherwise;
                return Err(BindError::new(otherwise(&self)));
            }
            Node::Text(vec![self.sent]).$method(visitor)
        }
    )*};
}

impl<'de> Deserializer<'de> for Key<'_> {
    type Error = BindError;

    checked! {
        deserialize_i8 i8, Self::not_whole;
        deserialize_i16 i16, Self::not_whole;
        deserialize_i32 i32, Self::not_whole;
        deserialize_i64 i64, Self::not_whole;
        deserialize_i128 i128, Self::not_whole;
        deserialize_u8 u8, Self::not_whole;
        deserialize_u16 u16, Self::not_whole;
        deserialize_u32 u32, Self::not_whole;
        deserialize_u64 u64, Self::not_whole;
        deserialize_u128 u128, Self::not_whole;
        deserialize_f32 f32, |_| "must be a number";
        deserialize_f64 f64, |_| "must be a number";
        deserialize_bool bool, |_| "must be true or false";
    }

    as_text! {
        deserialize_any deserialize_char
        deserialize_str deserialize_string deserialize_bytes deserialize_byte_buf
        deserialize_unit deserialize_seq deserialize_map deserialize_identifier
        deserialize_ignored_any
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, BindError> {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        visitor: V,
    ) -> Result<V::Value, BindError> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, BindError> {
        let written = renamed(type_name::<V::Value>(), "", &self.sent);
        *self.written = written.map(|(_, key)| key.to_owned());
        Node::Text(vec![self.sent]).deserialize_enum(name, variants, visitor)
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, BindError> {
        Node::Text(vec![self.sent]).deserialize_unit_struct(name, visitor)
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        length: usize,
        visitor: V,
    ) -> Result<V::Value, BindError> {
        Node::Text(vec![self.sent]).deserialize_tuple(length, visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        length: usize,
        visitor: V,
    ) -> Result<V::Value, BindError> {
        Node::Text(vec![self.sent]).deserialize_tuple_struct(name, length, visitor)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, BindError> {
        Node::Text(vec![self.sent]).deserialize_struct(name, fields, visitor)
    }
}

struct Entries {
    rest: std::vec::IntoIter<(String, Node)>,
    current: Option<(String, Node)>,
}

impl<'de> MapAccess<'de> for Entries {
    type Error = BindError;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, BindError> {
        let Some((name, value)) = self.rest.next() else {
            return Ok(None);
        };
        let (read, written) = key(seed, &name, None)?;
        self.current = Some((written, value));
        Ok(Some(read))
    }

    fn next_value_seed<S: DeserializeSeed<'de>>(&mut self, seed: S) -> Result<S::Value, BindError> {
        let Some((name, value)) = self.current.take() else {
            return Err(BindError::new("is invalid"));
        };
        seed.deserialize(value)
            .map_err(|e| e.under(Segment::Key(name)))
    }
}

struct Variant {
    // The full name of the enum.
    of: &'static str,
    // As it was sent, and as an error names it.
    variant: String,
    published: String,
    content: Option<Node>,
}

impl<'de> EnumAccess<'de> for Variant {
    type Error = BindError;
    type Variant = Content;

    fn variant_seed<V: DeserializeSeed<'de>>(
        self,
        seed: V,
    ) -> Result<(V::Value, Content), BindError> {
        let name: StringDeserializer<BindError> = self.variant.clone().into_deserializer();
        let read = seed.deserialize(name)?;
        let content = Content {
            of: self.of,
            variant: self.published,
            node: self.content,
        };
        Ok((read, content))
    }
}

// What a variant holds. Its errors are under the variant's name, where it is in the body.
struct Content {
    of: &'static str,
    variant: String,
    node: Option<Node>,
}

impl Content {
    fn read<T>(self, read: impl FnOnce(Node) -> Result<T, BindError>) -> Result<T, BindError> {
        let node = self.node.ok_or_else(|| BindError::new("is invalid"));
        node.and_then(read)
            .map_err(|e| e.under(Segment::Key(self.variant)))
    }
}

impl<'de> VariantAccess<'de> for Content {
    type Error = BindError;

    fn unit_variant(self) -> Result<(), BindError> {
        match &self.node {
            Some(node) if !node.is_empty() => {
                Err(BindError::new("is invalid").under(Segment::Key(self.variant)))
            }
            _ => Ok(()),
        }
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, BindError> {
        self.read(|node| seed.deserialize(node))
    }

    fn tuple_variant<V: Visitor<'de>>(self, _: usize, visitor: V) -> Result<V::Value, BindError> {
        self.read(|node| node.deserialize_seq(visitor))
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, BindError> {
        let (of, variant) = (self.of, self.variant.clone());
        self.read(|node| {
            let read = node.deserialize_map(visitor);
            read.map_err(|e| e.renamed(of, &variant))
        })
    }
}
