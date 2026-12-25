use std::collections::{BTreeMap, HashMap};
use std::hash::BuildHasher;
use std::marker::PhantomData;

use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use super::{BindError, Binder, FieldDecl};

// A type whose fields binding can follow: the request itself, and whatever it flattens.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be flattened into a request",
    note = "flatten a map, or a type made with #[request] or #[dto]"
)]
pub trait Flatten: Sized {
    #[doc(hidden)]
    fn shape() -> Shape;
    // Takes the fields in the order `shape` lists them.
    #[doc(hidden)]
    fn bind(binder: &mut Binder) -> Result<Self, BindError>;
}

pub enum Shape {
    Fields(Vec<FieldDecl>),
    Map,
    Enum,
    // Why the type's fields cannot be followed.
    Unsupported(&'static str),
}

pub struct Flat {
    pub schema: fn(&mut SchemaGenerator) -> Schema,
    pub shape: fn() -> Shape,
}

pub fn flat<T: Flatten + JsonSchema>() -> Flat {
    Flat {
        schema: T::json_schema,
        shape: T::shape,
    }
}

impl Flatten for () {
    fn shape() -> Shape {
        Shape::Fields(Vec::new())
    }

    fn bind(_: &mut Binder) -> Result<Self, BindError> {
        Ok(())
    }
}

macro_rules! maps {
    ($($(#[$attribute:meta])* impl<$($param:ident $(: $bound:path)?),*> $map:ty;)*) => {$(
        $(#[$attribute])*
        impl<$($param $(: $bound)?),*> Flatten for $map
        where
            $map: DeserializeOwned,
        {
            fn shape() -> Shape {
                Shape::Map
            }

            fn bind(binder: &mut Binder) -> Result<Self, BindError> {
                binder.rest()
            }
        }
    )*};
}

maps! {
    impl<K, V, S: BuildHasher> HashMap<K, V, S>;
    impl<K, V> BTreeMap<K, V>;
    // Kept out of rustc's list of what can be flattened: it names these differently once a
    // database feature links sqlx, which has names of its own for them.
    #[diagnostic::do_not_recommend]
    impl<> Map<String, Value>;
    #[diagnostic::do_not_recommend]
    impl<> Value;
}

// What a #[dto] flattens need not be something binding can follow.
pub struct FlatProbe<T>(PhantomData<fn() -> T>);

impl<T> FlatProbe<T> {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self(PhantomData)
    }
}

pub trait ViaFlatten<T> {
    fn flat(&self) -> Flat;
    fn bind(&self, binder: &mut Binder) -> Result<T, BindError>;
}

impl<T: Flatten + JsonSchema> ViaFlatten<T> for FlatProbe<T> {
    fn flat(&self) -> Flat {
        flat::<T>()
    }

    fn bind(&self, binder: &mut Binder) -> Result<T, BindError> {
        T::bind(binder)
    }
}

pub trait ViaOpaque<T> {
    fn flat(&self) -> Flat;
    fn bind(&self, binder: &mut Binder) -> Result<T, BindError>;
}

impl<T> ViaOpaque<T> for &FlatProbe<T> {
    fn flat(&self) -> Flat {
        Flat {
            schema: |_| Schema::default(),
            shape: || Shape::Unsupported("its type is not a map or a #[request] or #[dto] type"),
        }
    }

    fn bind(&self, _: &mut Binder) -> Result<T, BindError> {
        Err(BindError::unsupported())
    }
}
