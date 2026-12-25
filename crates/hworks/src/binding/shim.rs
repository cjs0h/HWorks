// serde builds the fields of an untagged or tagged enum, and a flattened part, out of a buffer of
// its own, with deserializers that it makes itself and that nothing here would see. HWorks writes
// the `Deserialize` of a `#[dto]` and of a `#[request]`, so that those fields come here, to be read
// on the budget of the request being bound. Outside binding they are only read.

use std::any::type_name;
use std::fmt;
use std::marker::PhantomData;

use serde::de::value::{MapAccessDeserializer, MapDeserializer, SeqDeserializer};
use serde::de::{
    self, Deserialize, Deserializer, IntoDeserializer, MapAccess, SeqAccess, Unexpected, Visitor,
};

use super::budget::{Budget, Counted, Nest, current};

const UNITS_PER_VARIANT: usize = 8;

pub fn counted<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<T, D::Error> {
    match current() {
        Some(budget) if !is_missing::<D>() => budget.field(deserializer, |d| T::deserialize(d)),
        _ => T::deserialize(deserializer),
    }
}

// Whether what reads is counted already.
pub fn is_counted<D>() -> bool {
    type_name::<D>().starts_with("hworks::binding::budget::Counted<")
}

// What serde reads a field from that the input leaves out. There is nothing there to count.
fn is_missing<D>() -> bool {
    type_name::<D>().contains("::MissingFieldDeserializer<")
}

// serde reads an adjacently tagged enum from the input if its tag comes first, and that is
// counted already. Otherwise it has buffered the content.
pub fn counted_adjacent<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<T, D::Error> {
    match current() {
        Some(budget) if !is_counted::<D>() && !is_missing::<D>() => {
            budget.replayed(deserializer, |d| T::deserialize(d))
        }
        _ => T::deserialize(deserializer),
    }
}

// The types of a variant's field in the copy of an enum that HWorks has serde derive. They are
// read as the field's type is, also when the field is left out, so that it may be left out exactly
// when serde alone would let it.
pub struct FromBuffer<T>(pub T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for FromBuffer<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        counted(deserializer).map(Self)
    }
}

pub struct FromAdjacent<T>(pub T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for FromAdjacent<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        counted_adjacent(deserializer).map(Self)
    }
}

// For a type that serde reads without asking for a value of that type, such as an enum: how large
// it is would otherwise not be seen, and a boxed one would cost nothing.
pub fn sized<'de, T, D: Deserializer<'de>>(
    deserializer: D,
    read: impl FnOnce(D) -> Result<T, D::Error>,
) -> Result<T, D::Error> {
    match current() {
        Some(budget) => budget.sized(deserializer, read),
        None => read(deserializer),
    }
}

// An untagged enum, or one with an untagged variant, of which serde tries the variants one by one.
// An attempt that fails before it reads a value is seen by nothing else, and costs as much as
// several values do: beyond the two variants that an enum has at least, each is charged.
pub fn untagged<'de, T, D: Deserializer<'de>>(
    deserializer: D,
    variants: usize,
    read: impl FnOnce(D) -> Result<T, D::Error>,
) -> Result<T, D::Error> {
    if let Some(budget) = current() {
        budget.touch(variants.saturating_sub(2).saturating_mul(UNITS_PER_VARIANT));
    }
    nested(Nest::Untagged, deserializer, read)
}

// An internally tagged enum.
pub fn tagged<'de, T, D: Deserializer<'de>>(
    deserializer: D,
    read: impl FnOnce(D) -> Result<T, D::Error>,
) -> Result<T, D::Error> {
    nested(Nest::Tagged, deserializer, read)
}

fn nested<'de, T, D: Deserializer<'de>>(
    nest: Nest,
    deserializer: D,
    read: impl FnOnce(D) -> Result<T, D::Error>,
) -> Result<T, D::Error> {
    match current() {
        Some(budget) => budget.nest(nest, || budget.sized(deserializer, read)),
        None => read(deserializer),
    }
}

impl Budget {
    // Reads what serde has buffered from a copy of it, which is a tagged value read again.
    pub fn replayed<'de, T, D: Deserializer<'de>>(
        &self,
        deserializer: D,
        read: impl FnOnce(Counted<'_, Replay<D::Error>>) -> Result<T, D::Error>,
    ) -> Result<T, D::Error> {
        self.nest(Nest::Tagged, || {
            // The copy is a buffer of its own, and is built on the budget like any other.
            let tree = Tree::deserialize(Counted::new(deserializer, self))?;
            self.field(Replay::of(tree), read)
        })
    }
}

// What serde had buffered, to be read once more. The deserializer it made for it cannot be
// wrapped as it is: what wraps it would differ at each level of a type that holds itself.
enum Tree {
    Unit,
    Bool(bool),
    Unsigned(u64),
    Signed(i64),
    Float(f64),
    Text(String),
    List(Vec<Tree>),
    Object(Vec<(Tree, Tree)>),
}

impl<'de> Deserialize<'de> for Tree {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Build;

        impl<'de> Visitor<'de> for Build {
            type Value = Tree;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any value")
            }

            fn visit_unit<E: de::Error>(self) -> Result<Tree, E> {
                Ok(Tree::Unit)
            }

            fn visit_none<E: de::Error>(self) -> Result<Tree, E> {
                Ok(Tree::Unit)
            }

            fn visit_some<D: Deserializer<'de>>(self, value: D) -> Result<Tree, D::Error> {
                Tree::deserialize(value)
            }

            fn visit_newtype_struct<D: Deserializer<'de>>(
                self,
                value: D,
            ) -> Result<Tree, D::Error> {
                Tree::deserialize(value)
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Tree, E> {
                Ok(Tree::Bool(value))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Tree, E> {
                Ok(Tree::Unsigned(value))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Tree, E> {
                Ok(Tree::Signed(value))
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Tree, E> {
                Ok(Tree::Float(value))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Tree, E> {
                Ok(Tree::Text(value.to_owned()))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Tree, E> {
                Ok(Tree::Text(value))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Tree, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element()? {
                    items.push(item);
                }
                Ok(Tree::List(items))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Tree, A::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    entries.push(entry);
                }
                Ok(Tree::Object(entries))
            }
        }

        deserializer.deserialize_any(Build)
    }
}

pub struct Replay<E> {
    tree: Tree,
    error: PhantomData<E>,
}

impl<E: de::Error> Replay<E> {
    fn of(tree: Tree) -> Self {
        Self {
            tree,
            error: PhantomData,
        }
    }
}

impl<'de, E: de::Error> IntoDeserializer<'de, E> for Replay<E> {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self {
        self
    }
}

fn object<'de, E: de::Error>(
    entries: Vec<(Tree, Tree)>,
) -> MapDeserializer<'de, impl Iterator<Item = (Replay<E>, Replay<E>)>, E> {
    let entries = entries.into_iter();
    MapDeserializer::new(entries.map(|(key, value)| (Replay::of(key), Replay::of(value))))
}

impl<'de, E: de::Error> Deserializer<'de> for Replay<E> {
    type Error = E;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, E> {
        match self.tree {
            Tree::Unit => visitor.visit_unit(),
            Tree::Bool(value) => visitor.visit_bool(value),
            Tree::Unsigned(value) => visitor.visit_u64(value),
            Tree::Signed(value) => visitor.visit_i64(value),
            Tree::Float(value) => visitor.visit_f64(value),
            Tree::Text(value) => visitor.visit_string(value),
            Tree::List(items) => {
                let mut items = SeqDeserializer::new(items.into_iter().map(Replay::of));
                let value = visitor.visit_seq(&mut items)?;
                items.end()?;
                Ok(value)
            }
            Tree::Object(entries) => {
                let mut entries = object(entries);
                let value = visitor.visit_map(&mut entries)?;
                entries.end()?;
                Ok(value)
            }
        }
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, E> {
        match self.tree {
            Tree::Unit => visitor.visit_none(),
            _ => visitor.visit_some(self),
        }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        visitor: V,
    ) -> Result<V::Value, E> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, E> {
        match self.tree {
            Tree::Text(variant) => visitor.visit_enum(variant.into_deserializer()),
            Tree::Object(entries) if entries.len() == 1 => {
                MapAccessDeserializer::new(object(entries))
                    .deserialize_enum(name, variants, visitor)
            }
            _ => Err(de::Error::invalid_type(Unexpected::Other("value"), &"enum")),
        }
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, E> {
        visitor.visit_unit()
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf unit
        unit_struct seq tuple tuple_struct map struct identifier
    }
}
