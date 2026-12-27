mod bind;
mod budget;
mod costly;
mod de;
mod flatten;
mod form;
mod json;
mod resolve;
mod shim;

use std::any::TypeId;
use std::cell::Cell;
use std::marker::PhantomData;
use std::thread::LocalKey;

use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::validation::Validate;

pub use bind::{Binder, Slot, outside_binding};
pub(crate) use bind::{Incoming, bind, essence, essence_of};
#[cfg(feature = "remote")]
pub(crate) use bind::{Unfit, within};
pub use de::{BindError, Node, Renamed};
pub use hworks_macros::FlattenType;

pub use budget::{Budget, current};
pub use shim::{
    FromAdjacent, FromBuffer, counted, counted_adjacent, is_counted, sized, tagged, untagged,
};

pub(crate) use json::too_deep;

pub use flatten::{Flat, FlatProbe, Flatten, Shape, ViaFlatten, ViaOpaque, flat};
pub(crate) use resolve::{Target, resolve, route_params};

pub(crate) type SchemaFn = fn(&mut SchemaGenerator) -> Schema;

#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a request type",
    note = "add #[request] to it, or use `()` for no input"
)]
pub trait Request:
    DeserializeOwned + JsonSchema + Validate + Flatten + Send + Sync + 'static
{
    #[doc(hidden)]
    fn declaration() -> RequestDecl;
}

impl Request for () {
    fn declaration() -> RequestDecl {
        RequestDecl {
            type_name: "()",
            form: false,
            deny_unknown_fields: false,
        }
    }
}

pub enum Marker {
    Header(&'static str),
    Claim(&'static str),
    Query,
}

pub struct RequestDecl {
    pub type_name: &'static str,
    pub form: bool,
    pub deny_unknown_fields: bool,
}

pub struct FieldDecl {
    pub name: &'static str,
    pub serde_name: &'static str,
    pub serialize_name: &'static str,
    pub aliases: &'static [&'static str],
    pub marker: Option<Marker>,
    pub optional: bool,
    pub repeated: bool,
    // Set on flattened fields.
    pub flatten: Option<Flat>,
    pub kind: fn() -> FieldKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FieldKind {
    Value,
    File,
    Upload,
    Raw,
}

impl FieldKind {
    // Whether the body is handed over as it arrives, so that nothing has read it before.
    pub(crate) fn streams(self) -> bool {
        matches!(self, Self::Upload | Self::Raw)
    }
}

pub trait SpecialField {
    const KIND: FieldKind;
}

impl<T: SpecialField> SpecialField for Option<T> {
    const KIND: FieldKind = T::KIND;
}

impl<T: SpecialField> SpecialField for Vec<T> {
    const KIND: FieldKind = T::KIND;
}

pub struct KindProbe<T>(PhantomData<fn() -> T>);

impl<T> KindProbe<T> {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self(PhantomData)
    }
}

pub trait ViaSpecial {
    fn kind(&self) -> FieldKind;
}

impl<T: SpecialField> ViaSpecial for KindProbe<T> {
    fn kind(&self) -> FieldKind {
        T::KIND
    }
}

pub trait ViaValue {
    fn kind(&self) -> FieldKind;
}

impl<T> ViaValue for &KindProbe<T> {
    fn kind(&self) -> FieldKind {
        FieldKind::Value
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldSource {
    Route,
    Query,
    Header,
    Claim,
    Body,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Text {
    Plain,
    Integer,
    Number,
    Boolean,
    List(Box<Text>),
    // A form field that holds JSON text.
    Json,
}

impl Text {
    pub(crate) fn holds_json(&self) -> bool {
        match self {
            Text::Json => true,
            Text::List(item) => **item == Text::Json,
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct FieldInfo {
    // The Rust name.
    pub name: String,
    pub wire_name: String,
    // The key serde deserializes from; `serialize_name` can differ.
    pub serde_name: String,
    pub serialize_name: String,
    pub source: FieldSource,
    pub optional: bool,
    pub repeated: bool,
    pub kind: FieldKind,
    pub flattened: bool,
    pub(crate) aliases: &'static [&'static str],
    pub(crate) text: Text,
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct RequestInfo {
    pub type_name: &'static str,
    pub type_id: TypeId,
    // The type's `schema_id`: how its schema is known among the others.
    pub(crate) identity: String,
    pub form: bool,
    pub fields: Vec<FieldInfo>,
    pub rest: FieldSource,
    pub open: bool,
    // How a text value of each flattened map or enum is read. They take the body's keys that no
    // field names.
    pub(crate) open_fields: Vec<Text>,
    pub(crate) deny_unknown_fields: bool,
    schema: SchemaFn,
}

impl RequestInfo {
    pub fn schema(&self, generator: &mut SchemaGenerator) -> Schema {
        let mut schema = (self.schema)(generator);
        if let Some(properties) = schema.get_mut("properties") {
            for field in self.fields.iter().filter(|f| f.kind == FieldKind::File) {
                if let Some(property) = properties.get_mut(&field.serde_name) {
                    only_the_file(property);
                }
            }
        }
        schema
    }

    pub fn field_schema(
        &self,
        field: &FieldInfo,
        generator: &mut SchemaGenerator,
    ) -> Option<Schema> {
        let schema = self.schema(generator);
        let property = schema.get("properties")?.get(&field.serde_name)?;
        Schema::try_from(property.clone()).ok()
    }

    pub fn reads_body(&self) -> bool {
        self.fields.iter().any(|f| f.source == FieldSource::Body) || !self.open_fields.is_empty()
    }
}

thread_local! {
    // While startup works out the sources of fields.
    static MARKING: Cell<bool> = const { Cell::new(false) };
}

// Raises the flag above until dropped.
struct Flag(&'static LocalKey<Cell<bool>>, bool);

impl Flag {
    fn raise(flag: &'static LocalKey<Cell<bool>>) -> Self {
        Self(flag, flag.replace(true))
    }
}

impl Drop for Flag {
    fn drop(&mut self) {
        self.0.set(self.1);
    }
}

// Debug builds of large types take much stack for each level of nesting, so it is grown as
// needed. serde_json's own limit on nesting stays.
fn stacked<D>(deserializer: D) -> serde_stacker::Deserializer<D> {
    let mut deserializer = serde_stacker::Deserializer::new(deserializer);
    deserializer.red_zone = 256 * 1024;
    deserializer
}

const BOUND: &str = "x-hworks-bound";

// Put on the schema of a type with marked fields, so that startup sees it inside another type.
pub fn mark_bound(schema: &mut Schema) {
    if MARKING.get() {
        schema.insert(BOUND.to_owned(), Value::Bool(true));
    }
}

// A form has no null file and no default one, but `Option` adds "null" to the type and
// `#[serde(default)]` adds a default. That a file may be left out is said by `required`.
fn only_the_file(property: &mut Value) {
    if let Some(object) = property.as_object_mut() {
        object.remove("default");
    }
    if let Some(kind) = property.get_mut("type")
        && let Some(name) = kind
            .as_array()
            .and_then(|names| names.iter().find(|name| *name != "null"))
    {
        *kind = name.clone();
    }
}
