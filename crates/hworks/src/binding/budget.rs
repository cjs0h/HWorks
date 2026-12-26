// A typed value can take far more memory than the text it is read from, and untagged and tagged
// enums have the same text read many times over. So a request has only so much to spend, and none
// of it is guessed: memory is charged wherever a byte is kept, by the Rust type that keeps it, and
// work wherever a byte or a value is touched.

// What a request may spend for each byte that its body may have, and never less than this: what
// a few bytes are built into does not shrink with the limit.
const MEMORY_PER_BYTE: usize = 8;
const LEAST_MEMORY: usize = 256 * 1024;
// The work it may do for each byte that it has, white space between JSON values apart, and never
// less than this. A value read is one unit of work, and so is each byte of text handed on.
pub(super) const WORK_PER_BYTE: usize = 16;
pub(super) const LEAST_WORK: usize = 64 * 1024;
// Building a value also costs a unit for each so many bytes of its size, each time it is tried.
const BYTES_PER_UNIT: usize = 64;
// A byte that is only looked at, to find where a value ends, is passed far faster than one that is
// handed on.
pub(super) const SCANNED_PER_UNIT: usize = 8;
// What the sizes of the values being read, one inside another, may come to, each with what its
// level adds to them. So a type that reads nothing of what it recurses on ends too.
pub(super) const MOST_IN_THE_MAKING: usize = 1280 * 1024;
const LEVEL: usize = 256;
// How many untagged enums may try their variants one inside another, and how many tagged values
// may be read again, whatever the counting says.
pub(super) const MOST_UNTAGGED: usize = 4;
pub(super) const MOST_TAGGED: usize = 32;
// What reading one level takes of the stack, and what each byte of its value adds to that, as a
// debug build moves a value through many places.
const STACK_PER_LEVEL: usize = 256 * 1024;
const STACK_PER_BYTE: usize = if cfg!(debug_assertions) { 32 } else { 8 };

use std::any::type_name;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::Rc;

use serde::de::{
    DeserializeSeed, Deserializer, EnumAccess, Error, MapAccess, SeqAccess, VariantAccess, Visitor,
};

use super::costly;
use crate::validation::MAX_INTERNATIONAL_BYTES;

const JSON_VALUE: &str = "serde_json::value::Value";

// How a list or a map grows, which says how much room it has made beyond what it holds.
#[derive(Clone, Copy, PartialEq)]
enum Shape {
    // A `Vec` and what is made of one, which doubles its room from four places.
    List,
    // A node of its own for each item.
    Linked,
    // A `HashMap` or `HashSet`: a power of two of places, of which seven in eight are filled.
    Hash,
    // A `BTreeMap` or `BTreeSet`, whose nodes of eleven places may be half empty.
    Tree,
    // Any other, such as an `IndexMap`: as a tree, with an index beside it.
    Other,
}

impl Shape {
    // The shape of what a visitor of `V` builds from a map, or else from a list.
    fn of<V>(map: bool) -> Self {
        let name = type_name::<V>();
        let is = |paths: &[&str]| paths.iter().any(|path| name.starts_with(path));
        if name == JSON_VALUE {
            return if map { Self::Tree } else { Self::List };
        }
        if is(&[
            "alloc::vec::Vec<",
            "alloc::collections::vec_deque::",
            "alloc::collections::binary_heap::",
        ]) {
            Self::List
        } else if is(&["std::collections::hash::", "hashbrown::"]) {
            Self::Hash
        } else if is(&["alloc::collections::btree::", "serde_json::map::"]) {
            Self::Tree
        } else if is(&["alloc::collections::linked_list::"]) {
            Self::Linked
        } else {
            Self::Other
        }
    }

    // The places it has made for `items` items.
    #[inline]
    fn places(self, items: usize) -> usize {
        match (self, items) {
            (_, 0) => 0,
            (Self::List, _) => items.next_power_of_two().max(4),
            (Self::Linked, _) => items,
            (Self::Hash, ..=3) => 4,
            (Self::Hash, ..=7) => 8,
            (Self::Hash, ..=14) => 16,
            (Self::Hash, _) => (items.saturating_mul(8) / 7).next_power_of_two(),
            (Self::Tree | Self::Other, _) => items.saturating_mul(2).max(11),
        }
    }

    // What the item that follows the first `items` takes, if it is of `size` bytes.
    #[inline]
    fn cost(self, items: usize, size: usize) -> usize {
        let beside = match self {
            Self::Linked => 32,
            Self::Hash => 1,
            Self::Other => 16,
            Self::List | Self::Tree => 0,
        };
        let places = self.places(items + 1) - self.places(items);
        size.saturating_add(beside).saturating_mul(places)
    }
}

// Whether a visitor of this value fills a buffer, serde's or ours, which only its name tells.
// What it holds is at least four words.
fn is_buffer<V>() -> bool {
    size_of::<V>() >= 4 * size_of::<usize>() && {
        let name = type_name::<V>();
        // Asked for every value of free-form JSON, which costs more than reading a short one.
        name != JSON_VALUE
            && (name.contains("private::content::Content<")
                || name.contains("private::de::content::Content<")
                || is_ours::<V>())
    }
}

// serde hands out what it has buffered by value. A buffer made from that takes its place once it
// is whole: until then there are both.
fn given<D>() -> bool {
    size_of::<D>() >= 4 * size_of::<usize>() && {
        let name = type_name::<D>();
        name.contains("::ContentDeserializer<") || name.contains("binding::shim::Replay<")
    }
}

// Whether a text is copied into a buffer even when it is only lent: ours has no room for a loan.
fn is_ours<V>() -> bool {
    type_name::<V>().ends_with("binding::shim::Tree")
}

// The least that the allocator sets aside for anything.
pub(super) const LEAST_ALLOCATION: usize = 32;

// What a box takes beyond its place, when what it holds is no larger than that.
fn boxed<V>() -> usize {
    // A box is one or two words.
    let thin = size_of::<usize>();
    if size_of::<V>() != thin && size_of::<V>() != 2 * thin {
        return 0;
    }
    let name = type_name::<V>();
    let name = name.strip_prefix("core::option::Option<").unwrap_or(name);
    if name.starts_with("alloc::boxed::Box<") {
        LEAST_ALLOCATION
    } else {
        0
    }
}

// Which limit a request came to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Limit {
    Memory,
    Work,
    Hosts,
    Depth,
    Untagged,
    Tagged,
}

// An enum that reads what it holds more than once.
#[derive(Clone, Copy)]
pub(super) enum Nest {
    Untagged,
    Tagged,
}

pub struct Budget {
    // The most that may be built and kept.
    memory: usize,
    built: Cell<usize>,
    // What serde's buffers hold now.
    held: Cell<usize>,
    // What of that is there only until the buffer it is made from is gone.
    twice: Cell<usize>,
    limit: usize,
    work: Cell<usize>,
    // The bytes of international host names read.
    hosts: Cell<usize>,
    // The untagged and the tagged enums being read, one inside another.
    untagged: Cell<usize>,
    tagged: Cell<usize>,
    // The sizes of the values being read, one inside another.
    making: Cell<usize>,
    // What the value being read has been given room for.
    room: Cell<usize>,
    // Whether the last key read was the name of a field.
    named: Cell<bool>,
    refused: Cell<Option<Limit>>,
}

thread_local! {
    // The budget of the request being bound, for what serde reads without being handed it.
    static CURRENT: RefCell<Option<Rc<Budget>>> = const { RefCell::new(None) };
}

pub fn current() -> Option<Rc<Budget>> {
    CURRENT.with_borrow(Clone::clone)
}

// Reads with `budget` as the request's own, which lasts as long as the reading does.
pub(super) fn during<T>(budget: Rc<Budget>, read: impl FnOnce() -> T) -> T {
    struct Restore(Option<Rc<Budget>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CURRENT.set(self.0.take());
        }
    }
    let _restore = Restore(CURRENT.replace(Some(budget)));
    read()
}

impl Budget {
    // For a request of `input` bytes that count, to an endpoint that takes bodies of `body_limit`.
    pub(super) fn new(body_limit: usize, input: usize) -> Self {
        Self {
            memory: body_limit.saturating_mul(MEMORY_PER_BYTE).max(LEAST_MEMORY),
            built: Cell::default(),
            held: Cell::default(),
            twice: Cell::default(),
            limit: input.saturating_mul(WORK_PER_BYTE).max(LEAST_WORK),
            work: Cell::default(),
            hosts: Cell::default(),
            untagged: Cell::default(),
            tagged: Cell::default(),
            making: Cell::default(),
            room: Cell::default(),
            named: Cell::default(),
            refused: Cell::default(),
        }
    }

    pub(super) fn memory(&self) -> usize {
        self.memory
    }

    pub(super) fn limit(&self) -> usize {
        self.limit
    }

    pub(super) fn refused(&self) -> Option<Limit> {
        self.refused.get()
    }

    // A reading that is made again, to say what was wrong, if it gives nothing: what it built is
    // gone, so it is charged only once. The work was done, and counts twice.
    pub(super) fn attempt<T>(&self, read: impl FnOnce() -> Option<T>) -> Option<T> {
        let before = (self.built.get(), self.held.get(), self.hosts.get());
        let value = read();
        if value.is_none() && self.refused.get().is_none() {
            self.built.set(before.0);
            self.held.set(before.1);
            self.hosts.set(before.2);
        }
        value
    }

    // Reads a value of `size` bytes that is built. What serde buffered for it is gone when it has
    // been read, and what was built for a reading that failed is dropped with it.
    pub(super) fn read<T, E: Error>(
        &self,
        size: usize,
        read: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let (built, held) = (self.built.get(), self.held.get());
        let room = self.room.replace(size);
        let value = self.level(size, read);
        self.room.set(room);
        if self.refused.get().is_none() {
            self.held.set(held);
            if value.is_err() {
                self.built.set(built);
            }
        }
        value
    }

    // Reads one value, on a stack with room for it.
    fn deeper<T>(&self, size: usize, read: impl FnOnce() -> T) -> T {
        self.touch(size / BYTES_PER_UNIT);
        let room = STACK_PER_LEVEL + size.min(MOST_IN_THE_MAKING) * STACK_PER_BYTE;
        stacker::maybe_grow(room, 4 * room, read)
    }

    // Reads an enum that reads what it holds more than once, of which only so many may be read
    // one inside another.
    pub(super) fn nest<T, E: Error>(
        &self,
        nest: Nest,
        read: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let (count, most, limit) = match nest {
            Nest::Untagged => (&self.untagged, MOST_UNTAGGED, Limit::Untagged),
            Nest::Tagged => (&self.tagged, MOST_TAGGED, Limit::Tagged),
        };
        if count.get() >= most {
            return self.refuse(limit);
        }
        count.set(count.get() + 1);
        let value = read();
        count.set(count.get() - 1);
        value
    }

    // Reads one value inside another.
    fn level<T, E: Error>(&self, size: usize, read: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let making = self.making.get();
        self.make(size.saturating_add(LEVEL))?;
        let value = self.deeper(size, read);
        self.making.set(making);
        value
    }

    // Reads what goes into serde's buffer, or a key, which stays as long as what holds it.
    fn part<T>(&self, size: usize, read: impl FnOnce() -> T) -> T {
        let room = self.room.replace(size);
        let value = self.deeper(size, read);
        self.room.set(room);
        value
    }

    fn refuse<T, E: Error>(&self, limit: Limit) -> Result<T, E> {
        if self.refused.get().is_none() {
            self.refused.set(Some(limit));
        }
        Err(E::custom("refused"))
    }

    // Buffers may hold half as much again as what is built and kept.
    pub(super) fn charge<E: Error>(&self, bytes: usize, held: bool) -> Result<(), E> {
        let cell = if held { &self.held } else { &self.built };
        cell.set(cell.get().saturating_add(bytes));
        let all = self.built.get().saturating_add(self.held.get());
        if self.built.get() > self.memory || all > self.memory.saturating_add(self.memory / 2) {
            return self.refuse(Limit::Memory);
        }
        Ok(())
    }

    // Work that whoever reads the next value answers for.
    pub(super) fn touch(&self, units: usize) {
        self.work.set(self.work.get().saturating_add(units));
    }

    pub(super) fn work<E: Error>(&self, units: usize) -> Result<(), E> {
        if let Some(limit) = self.refused.get() {
            return self.refuse(limit);
        }
        self.touch(units);
        if self.work.get() > self.limit {
            return self.refuse(Limit::Work);
        }
        Ok(())
    }

    // An international host name costs far more to read than other text.
    pub(super) fn international<E: Error>(&self, bytes: usize) -> Result<(), E> {
        self.hosts.set(self.hosts.get().saturating_add(bytes));
        if self.hosts.get() > MAX_INTERNATIONAL_BYTES {
            return self.refuse(Limit::Hosts);
        }
        Ok(())
    }

    // Reads what may be transferred from one buffer to another: what takes the old one's place
    // is counted twice only until it has.
    fn transfer<T>(&self, read: impl FnOnce() -> T) -> T {
        let before = self.twice.replace(0);
        let value = read();
        let twice = self.twice.replace(before);
        self.held.set(self.held.get().saturating_sub(twice));
        value
    }

    fn make<E: Error>(&self, size: usize) -> Result<(), E> {
        let making = self.making.get().saturating_add(size);
        if making > MOST_IN_THE_MAKING {
            return self.refuse(Limit::Depth);
        }
        self.making.set(making);
        Ok(())
    }

    // A value larger than the place it goes into, such as a boxed one, takes memory of its own.
    fn room_for<E: Error>(&self, size: usize) -> Result<bool, E> {
        let more = size.saturating_sub(self.room.get());
        if more > 0 {
            self.room.set(size);
            self.make(more)?;
            self.charge(more, false)?;
        }
        Ok(more > 0)
    }

    // Reads a value that serde only says the size of through `read`, as an untagged enum.
    pub(super) fn sized<T, D, E: Error>(
        &self,
        deserializer: D,
        read: impl FnOnce(D) -> Result<T, E>,
    ) -> Result<T, E> {
        let size = size_of::<T>();
        if self.room_for(size)? {
            self.deeper(size, || read(deserializer))
        } else {
            read(deserializer)
        }
    }

    // A field that serde reads out of its own buffer. It lies in what holds it, which has paid
    // for it.
    pub fn field<'de, T, D: Deserializer<'de>>(
        &self,
        deserializer: D,
        read: impl FnOnce(Counted<'_, D>) -> Result<T, D::Error>,
    ) -> Result<T, D::Error> {
        let counted = Counted::new(deserializer, self);
        self.read(size_of::<T>(), || read(counted))
    }
}

// Stands between what reads and what is read, to charge for what is built.
pub struct Counted<'b, T> {
    inner: T,
    budget: &'b Budget,
    // Whether the parts of what is being read each take memory of their own. The fields of a
    // struct and of a tuple do not.
    each: bool,
    // What the list takes with this item of it.
    cost: usize,
    // How many items a list or a map has so far, and how it grows.
    items: usize,
    shape: Shape,
    // The size of the last key of a map, and whether it was the name of a field.
    key_size: usize,
    named: bool,
    // Whether what is read here is inside a list or an object of serde's buffer.
    buffered: bool,
    // Whether it is read from a buffer that is given away.
    given: bool,
    // Whether it is a name that is being read, or a key.
    name: bool,
    key: bool,
}

impl<'b, T> Counted<'b, T> {
    pub(super) fn new<'de>(inner: T, budget: &'b Budget) -> Self
    where
        T: Deserializer<'de>,
    {
        Self {
            inner,
            budget,
            each: true,
            cost: 0,
            items: 0,
            shape: Shape::List,
            key_size: 0,
            named: false,
            buffered: false,
            given: given::<T>(),
            name: false,
            key: false,
        }
    }

    fn with<U>(&self, inner: U) -> Counted<'b, U> {
        Counted {
            inner,
            budget: self.budget,
            each: self.each,
            cost: 0,
            items: 0,
            shape: Shape::List,
            key_size: 0,
            named: false,
            buffered: self.buffered,
            given: self.given,
            name: false,
            key: false,
        }
    }

    // What a deserializer handed out by what is being read is wrapped in.
    fn handed<'de, D: Deserializer<'de>>(&self, deserializer: D) -> Counted<'b, D> {
        let mut deserializer = self.with(deserializer);
        deserializer.each = true;
        deserializer.given = given::<D>();
        deserializer
    }
}

// Each value read counts, and one larger than its place pays for that.
macro_rules! read {
    ($each:literal: $($method:ident($($arg:ident: $ty:ty),*))*) => {$(
        fn $method<V: Visitor<'de>>(
            self,
            $($arg: $ty,)*
            visitor: V,
        ) -> Result<V::Value, D::Error> {
            self.budget.work(1)?;
            let size = size_of::<V::Value>();
            let larger = !self.buffered
                && !is_buffer::<V::Value>()
                && self.budget.room_for::<D::Error>(size)?;
            let mut visitor = self.with(visitor);
            visitor.each = $each;
            let inner = self.inner;
            if larger {
                self.budget.deeper(size, || inner.$method($($arg,)* visitor))
            } else {
                inner.$method($($arg,)* visitor)
            }
        }
    )*};
}

impl<'de, D: Deserializer<'de>> Deserializer<'de> for Counted<'_, D> {
    type Error = D::Error;

    read!(true:
        deserialize_any() deserialize_bool() deserialize_i8() deserialize_i16()
        deserialize_i32() deserialize_i64() deserialize_i128() deserialize_u8()
        deserialize_u16() deserialize_u32() deserialize_u64() deserialize_u128()
        deserialize_f32() deserialize_f64() deserialize_char() deserialize_str()
        deserialize_string() deserialize_bytes() deserialize_byte_buf() deserialize_option()
        deserialize_unit() deserialize_seq() deserialize_map() deserialize_ignored_any()
        deserialize_unit_struct(name: &'static str)
        deserialize_newtype_struct(name: &'static str)
        deserialize_enum(name: &'static str, variants: &'static [&'static str])
    );

    read!(false:
        deserialize_tuple(len: usize)
        deserialize_tuple_struct(name: &'static str, len: usize)
        deserialize_struct(name: &'static str, fields: &'static [&'static str])
    );

    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, D::Error> {
        self.budget.work(1)?;
        self.budget.named.set(true);
        let mut visitor = self.with(visitor);
        visitor.name = true;
        self.inner.deserialize_identifier(visitor)
    }

    fn is_human_readable(&self) -> bool {
        self.inner.is_human_readable()
    }
}

macro_rules! visit {
    ($($method:ident($ty:ty) $check:ident)*) => {$(
        fn $method<E: Error>(self, value: $ty) -> Result<V::Value, E> {
            costly::$check::<V::Value, E>(self.budget, value)?;
            self.inner.$method(value)
        }
    )*};
}

macro_rules! text {
    ($($method:ident($ty:ty) $borrowed:literal $owned:literal $check:ident)*) => {$(
        fn $method<E: Error>(self, value: $ty) -> Result<V::Value, E> {
            self.budget.work(value.len())?;
            costly::$check::<V::Value, E>(self.budget, &value)?;
            // A name that serde does not know it may keep, to give it to a flattened part.
            let kept = self.name && size_of::<V::Value>() >= size_of::<String>();
            let buffer = kept || self.buffered || is_buffer::<V::Value>();
            // serde's buffer borrows what it can, and a `String` that one buffer gives to the
            // next is not copied.
            let free = if buffer {
                $borrowed && !is_ours::<V::Value>() || $owned && self.given
            } else {
                self.name
            };
            if !free && !value.is_empty() {
                // A buffer holds many short texts, each of which takes more than its length.
                let bytes = match buffer {
                    true => value.len().max(LEAST_ALLOCATION / 2) + LEAST_ALLOCATION / 2,
                    false => value.len(),
                };
                self.budget.charge(bytes, buffer)?;
            }
            self.inner.$method(value)
        }
    )*};
}

impl<'de, V: Visitor<'de>> Visitor<'de> for Counted<'_, V> {
    type Value = V::Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.expecting(f)
    }

    visit!(
        visit_bool(bool) whole visit_i8(i8) whole visit_i16(i16) whole visit_i32(i32) whole
        visit_i64(i64) whole visit_i128(i128) whole visit_u8(u8) whole visit_u16(u16) whole
        visit_u32(u32) whole visit_u64(u64) whole visit_u128(u128) whole visit_f32(f32) float
        visit_f64(f64) float visit_char(char) whole
    );

    text!(
        visit_str(&str) false false text
        visit_borrowed_str(&'de str) true false text
        visit_string(String) false true text
        visit_bytes(&[u8]) false false whole
        visit_borrowed_bytes(&'de [u8]) true false whole
        visit_byte_buf(Vec<u8>) false true whole
    );

    fn visit_none<E: Error>(self) -> Result<V::Value, E> {
        self.inner.visit_none()
    }

    fn visit_unit<E: Error>(self) -> Result<V::Value, E> {
        self.inner.visit_unit()
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<V::Value, D::Error> {
        let deserializer = self.handed(deserializer);
        self.inner.visit_some(deserializer)
    }

    // How serde reads a flattened `Option`, which fails unless this is passed on.
    fn __private_visit_untagged_option<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<V::Value, ()> {
        let deserializer = self.handed(deserializer);
        self.inner.__private_visit_untagged_option(deserializer)
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<V::Value, D::Error> {
        // A type that is nothing but another may never read anything.
        let budget = self.budget;
        let deserializer = self.handed(deserializer);
        budget.level(0, || self.inner.visit_newtype_struct(deserializer))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<V::Value, A::Error> {
        let buffer = is_buffer::<V::Value>();
        let mut seq = self.with(seq);
        seq.buffered |= buffer;
        seq.each |= seq.buffered;
        if !seq.buffered {
            seq.shape = Shape::of::<V::Value>(false);
        }
        if buffer && self.given {
            self.budget.transfer(|| self.inner.visit_seq(seq))
        } else {
            self.inner.visit_seq(seq)
        }
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<V::Value, A::Error> {
        let buffer = is_buffer::<V::Value>();
        let mut map = self.with(map);
        map.buffered |= buffer;
        map.each |= map.buffered;
        if !map.buffered {
            map.shape = Shape::of::<V::Value>(true);
        }
        if buffer && self.given {
            self.budget.transfer(|| self.inner.visit_map(map))
        } else {
            self.inner.visit_map(map)
        }
    }

    fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<V::Value, A::Error> {
        let data = self.with(data);
        self.inner.visit_enum(data)
    }
}

// An item, a key, a value or the content of a variant.
impl<'de, S: DeserializeSeed<'de>> DeserializeSeed<'de> for Counted<'_, S> {
    type Value = S::Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<S::Value, D::Error> {
        let budget = self.budget;
        let size = size_of::<S::Value>();
        let mut inner = Counted::new(deserializer, budget);
        inner.buffered = self.buffered;
        let buffer = self.buffered || is_buffer::<S::Value>();
        let cost = self.cost.saturating_add(boxed::<S::Value>());
        budget.charge::<D::Error>(cost, buffer)?;
        // serde may keep a key with its value, so what is buffered for it stays. The map charges
        // for it, once it knows whether it was the name of a field.
        if buffer || self.key {
            budget.part(size, || self.inner.deserialize(inner))
        } else {
            budget.read(size, || self.inner.deserialize(inner))
        }
    }
}

impl<'de, A: SeqAccess<'de>> SeqAccess<'de> for Counted<'_, A> {
    type Error = A::Error;

    fn next_element_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, A::Error> {
        let cost = if self.each {
            self.shape.cost(self.items, size_of::<S::Value>())
        } else {
            0
        };
        let mut seed = self.with(seed);
        seed.cost = cost;
        let item = self.inner.next_element_seed(seed)?;
        if item.is_some() {
            self.items += 1;
            if self.buffered && self.given {
                self.budget
                    .twice
                    .set(self.budget.twice.get().saturating_add(cost));
            }
        }
        Ok(item)
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for Counted<'_, A> {
    type Error = A::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, A::Error> {
        let mut seed = self.with(seed);
        seed.key = true;
        self.budget.named.set(false);
        let Some(key) = self.inner.next_key_seed(seed)? else {
            return Ok(None);
        };
        self.key_size = size_of::<K::Value>();
        // A struct read as a map, for the sake of a part that it flattens, puts its fields into
        // no node.
        let growing = matches!(self.shape, Shape::Hash | Shape::Tree);
        self.named = self.budget.named.get() && !growing;
        Ok(Some(key))
    }

    // The map pays for an entry when it comes to its value.
    fn next_value_seed<S: DeserializeSeed<'de>>(&mut self, seed: S) -> Result<S::Value, A::Error> {
        let value = size_of::<S::Value>();
        let entry = self.key_size.saturating_add(value).next_multiple_of(8);
        // What serde keeps of a map is a list of entries: of all of them, or of those that a
        // struct with a flattened part does not take.
        if is_buffer::<S::Value>() {
            let cost = Shape::List.cost(self.items, entry);
            self.items += 1;
            self.budget.charge(cost, true)?;
            if self.buffered && self.given {
                self.budget
                    .twice
                    .set(self.budget.twice.get().saturating_add(cost));
            }
        } else if self.each && (self.named || self.buffered) {
            // A field lies in what holds it, and a tag that serde takes from its buffer in none.
            self.budget.charge(value, false)?;
        } else if self.each {
            let cost = self.shape.cost(self.items, entry);
            self.items += 1;
            self.budget.charge(cost, false)?;
        }
        let seed = self.with(seed);
        self.inner.next_value_seed(seed)
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

impl<'b, 'de, A: EnumAccess<'de>> EnumAccess<'de> for Counted<'b, A> {
    type Error = A::Error;
    type Variant = Counted<'b, A::Variant>;

    fn variant_seed<S: DeserializeSeed<'de>>(
        self,
        seed: S,
    ) -> Result<(S::Value, Self::Variant), A::Error> {
        let (budget, buffered, given) = (self.budget, self.buffered, self.given);
        let (name, variant) = self.inner.variant_seed(seed)?;
        let variant = Counted {
            inner: variant,
            budget,
            each: false,
            cost: 0,
            items: 0,
            shape: Shape::List,
            key_size: 0,
            named: false,
            buffered,
            given,
            name: false,
            key: false,
        };
        Ok((name, variant))
    }
}

impl<'de, A: VariantAccess<'de>> VariantAccess<'de> for Counted<'_, A> {
    type Error = A::Error;

    fn unit_variant(self) -> Result<(), A::Error> {
        self.inner.unit_variant()
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, A::Error> {
        let seed = self.with(seed);
        self.inner.newtype_variant_seed(seed)
    }

    fn tuple_variant<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value, A::Error> {
        let visitor = self.with(visitor);
        self.inner.tuple_variant(len, visitor)
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, A::Error> {
        let visitor = self.with(visitor);
        self.inner.struct_variant(fields, visitor)
    }
}
