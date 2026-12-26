mod schema;
mod text;

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, LinkedList, VecDeque};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fmt::Write;
use std::marker::PhantomData;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::num::{
    NonZeroI8, NonZeroI16, NonZeroI32, NonZeroI64, NonZeroI128, NonZeroIsize, NonZeroU8,
    NonZeroU16, NonZeroU32, NonZeroU64, NonZeroU128, NonZeroUsize, Wrapping,
};
use std::ops::{Bound, Range, RangeInclusive};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{
    AtomicBool, AtomicI8, AtomicI16, AtomicI32, AtomicI64, AtomicIsize, AtomicU8, AtomicU16,
    AtomicU32, AtomicU64, AtomicUsize,
};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, SystemTime};

use serde::Serialize;
use serde_json::Value;
use validator::{ValidateEmail, ValidateUrl};

use crate::errors::{ApiError, FieldErrors, Problem, cut_key, cut_message, cut_path};
use crate::jobs::JobId;

pub use schema::Keyword;
pub use text::{custom_message, length_message};

// Client input decides how many failures there are and how deep they are.
const MAX_FAILURES: usize = 100;
// Reading a host name outside ASCII costs far more for each byte than anything else does, and one
// request can hold thousands of them. So it may hold only this many bytes of them.
pub(crate) const MAX_INTERNATIONAL_BYTES: usize = 32 * 1024;
const TOO_MANY_HOSTS: &str = "cannot be checked: too many international host names in one request";
// Twice what a JSON body can nest, because a newtype adds a level that the body does not show.
const MAX_DEPTH: usize = 256;
// What the stack must still hold before the descent takes another step, and how much more it is
// given when it does not. A level of a wide type takes tens of kilobytes in a debug build.
const STACK_RED_ZONE: usize = 256 * 1024;
const STACK_PIECE: usize = 4 * 1024 * 1024;

// Whether a rule is written anywhere inside a type, which what a type is read `from` may not
// hold. There is a constant for each level of nesting, as a type may hold itself: past the last,
// a type that holds anything counts as ruled.
macro_rules! per_level {
    ($apply:ident $($with:tt)?) => {
        $apply!($($with)? RULED0 RULED1 RULED2 RULED3 RULED4 RULED5 RULED6 RULED7 RULED8);
    };
}

// No rules, unless a type says otherwise.
macro_rules! none {
    ($($level:ident)+) => {$(
        #[doc(hidden)]
        const $level: bool = false;
    )+};
}

// What a container says: whether anything it holds has rules.
macro_rules! any {
    (@ $level:ident ($($inner:ty),+)) => {
        false $(|| <$inner as Validate>::$level)+
    };
    ($inner:tt $($level:ident)+) => {
        $( const $level: bool = any!(@ $level $inner); )+
    };
}

macro_rules! holds {
    ($($inner:ty),+) => {
        const PLAIN: bool = true $(&& <$inner as Validate>::PLAIN)+;
        per_level!(any ($($inner),+));
    };
}

// Every type inside a request or a dto is `Validate`, so no rule in it is passed over unseen.
#[diagnostic::on_unimplemented(
    message = "HWorks cannot validate `{Self}`, which is inside a request or a dto",
    label = "HWorks cannot validate `{Self}`",
    note = "if `{Self}` is your type, add #[dto] to it",
    note = "for a type from `chrono`, `uuid`, `rust_decimal`, `bigdecimal` or `time`, turn on the HWorks feature of that name",
    note = "for your own type that checks itself as it is read, write `impl hworks::Validate for {Self} {{}}`; otherwise put #[validate(skip)] on the field. With either of these, nothing inside `{Self}` is validated"
)]
pub trait Validate {
    per_level!(none);

    // Whether there is nothing to check in any value of the type, so that many are not walked.
    #[doc(hidden)]
    const PLAIN: bool = false;

    #[doc(hidden)]
    fn validate(&self, _checker: &mut Checker<'_>) {}
}

// `Validate` as `Checker` holds it: a trait with constants cannot be a trait object.
pub trait Descend {
    fn descend(&self, checker: &mut Checker<'_>);
}

impl<T: Validate + ?Sized> Descend for T {
    fn descend(&self, checker: &mut Checker<'_>) {
        self.validate(checker);
    }
}

// Generated code passes each field through here, so that the build error names a type that
// cannot be validated, and names it once.
pub fn checked<T: Validate>(value: &T) -> &dyn Descend {
    value
}

// The same error for what a type is read `from`.
pub fn source<T: Validate + ?Sized>() {}

// Asks a type for a constant of `Validate` in generated code, and says `false` where it is not
// one, which is an error that `checked` or `source` reports.
pub struct Ruled<T: ?Sized>(PhantomData<T>);

pub trait Unruled {
    per_level!(none);
}

impl<T: ?Sized> Unruled for Ruled<T> {}

macro_rules! ask {
    ($($level:ident)+) => {
        $( pub const $level: bool = T::$level; )+
    };
}

impl<T: Validate + ?Sized> Ruled<T> {
    per_level!(ask);
}

pub struct Checker<'a> {
    errors: FieldErrors,
    path: String,
    // Whether the path has a part, which an empty key of a client's map leaves no trace of.
    started: bool,
    depth: usize,
    failures: usize,
    // Bytes of international host names read so far.
    international: usize,
    // The names the client used for the fields of the request itself.
    rename: &'a dyn Fn(&str) -> Option<&'a str>,
}

pub(crate) fn check<'a>(
    value: &dyn Descend,
    rename: &'a dyn Fn(&str) -> Option<&'a str>,
) -> Result<(), ApiError> {
    let mut checker = Checker {
        errors: FieldErrors::new(),
        path: String::new(),
        started: false,
        depth: 0,
        failures: 0,
        international: 0,
        rename,
    };
    value.descend(&mut checker);
    if checker.full() {
        let detail = format!("the list stops at the first {MAX_FAILURES} failed rules");
        Err(ApiError::bad_request(detail).with_errors(checker.errors))
    } else {
        checker.errors.into_result()
    }
}

impl<'a> Checker<'a> {
    pub fn name<'k>(&self, key: &'k str) -> &'k str
    where
        'a: 'k,
    {
        if self.depth == 0 {
            (self.rename)(key).unwrap_or(key)
        } else {
            key
        }
    }

    // Once enough has failed the request is refused, and looking further would only cost.
    pub fn full(&self) -> bool {
        self.failures == MAX_FAILURES
    }

    pub fn fail(&mut self, key: &str, message: impl Into<String>) {
        if self.full() {
            return;
        }
        let mark = self.push(self.name(key));
        self.record(&message.into());
        self.cut(mark);
    }

    // A flattened map has no name in the document, so its failure goes to each of its entries,
    // or to the field itself when there is none.
    pub fn fail_entries(&mut self, entries: &[String], field: &str, message: impl Into<String>) {
        let message = message.into();
        if entries.is_empty() {
            self.fail(field, message.as_str());
        }
        for key in entries {
            let mark = self.mark();
            self.part(key);
            self.record(&message);
            self.cut(mark);
        }
    }

    pub fn field(&mut self, key: &str, value: &dyn Descend) {
        let mark = self.push(self.name(key));
        self.enter(value);
        self.cut(mark);
    }

    pub fn item(&mut self, index: usize, value: &dyn Descend) {
        let mark = self.mark();
        // Writing to a `String` cannot fail.
        let _ = write!(self.path, "[{index}]");
        self.started = true;
        self.enter(value);
        self.cut(mark);
    }

    // A map entry: the key, and then the value.
    pub fn entry<K: Serialize + Validate>(&mut self, key: &K, value: &dyn Descend) {
        let mark = self.mark();
        self.part(&key_name(key));
        self.enter(key);
        self.enter(value);
        self.cut(mark);
    }

    pub fn under(&mut self, key: &str, checks: impl FnOnce(&mut Self)) {
        let mark = self.push(key);
        checks(self);
        self.cut(mark);
    }

    // Why the value is not a URL, if it is not. The parser's work on a host grows much faster
    // than the host does, so one too long to be a host is refused before the parser sees it.
    pub fn url_failure<T: ValidateUrl + ?Sized>(
        &mut self,
        value: &T,
        schemes: &[&str],
    ) -> Option<&'static str> {
        const INVALID: &str = "must be a valid URL";
        let url = value.as_url_string()?;
        let Some(host) =
            text::link_host(&url, schemes).filter(|host| host.len() <= text::MAX_HOST_BYTES)
        else {
            return Some(INVALID);
        };
        // A host in punycode is costly to read.
        if host.to_ascii_lowercase().contains("xn--") && !self.afford(host.len()) {
            return Some(TOO_MANY_HOSTS);
        }
        (!url.validate_url()).then_some(INVALID)
    }

    pub fn email_failure<T: ValidateEmail + ?Sized>(&self, value: &T) -> Option<&'static str> {
        let address = value.as_email_string()?;
        (!text::is_email(&address)).then_some("must be a valid email address")
    }

    fn afford(&mut self, bytes: usize) -> bool {
        self.international = self.international.saturating_add(bytes);
        self.international <= MAX_INTERNATIONAL_BYTES
    }

    // Where to cut the path back to.
    fn mark(&self) -> (usize, bool) {
        (self.path.len(), self.started)
    }

    fn cut(&mut self, (length, started): (usize, bool)) {
        self.path.truncate(length);
        self.started = started;
    }

    // Adds the name of a field. What the document does not name adds nothing.
    fn push(&mut self, name: &str) -> (usize, bool) {
        let mark = self.mark();
        if !name.is_empty() {
            self.part(name);
        }
        mark
    }

    // Adds a part, which an entry of a map has even when its key is empty.
    fn part(&mut self, name: &str) {
        if self.started {
            self.path.push('.');
        }
        self.path.push_str(name);
        self.started = true;
    }

    fn record(&mut self, message: &str) {
        if !self.full() {
            self.failures += 1;
            self.errors.add(cut_path(&self.path), cut_message(message));
        }
    }

    // A value deeper than the limit is not looked into: it fails, so the request is refused.
    fn enter(&mut self, value: &dyn Descend) {
        if self.depth == MAX_DEPTH {
            self.record("is nested too deeply");
        } else if !self.full() {
            self.depth += 1;
            stacker::maybe_grow(STACK_RED_ZONE, STACK_PIECE, || value.descend(self));
            self.depth -= 1;
        }
    }
}

fn key_name<K: Serialize>(key: &K) -> String {
    let name = match serde_json::to_value(key) {
        Ok(Value::String(text)) => text,
        Ok(other) => other.to_string(),
        Err(_) => "?".to_owned(),
    };
    cut_key(&name).into_owned()
}

// PostgreSQL refuses a NUL in text, so a string with one would fail where it is stored. Every
// string says so itself, and so do its boxes and `Cow`, which pass the check on.
impl Validate for str {
    fn validate(&self, checker: &mut Checker<'_>) {
        // Many bytes at a time, as this is done to all that a client sends.
        if memchr::memchr(0, self.as_bytes()).is_some() {
            checker.fail("", "must not contain the NUL character");
        }
    }
}

impl Validate for String {
    fn validate(&self, checker: &mut Checker<'_>) {
        self.as_str().validate(checker);
    }
}

// Types with nothing inside to validate.
macro_rules! leaves {
    ($($leaf:ty),+ $(,)?) => {$(
        // Kept out of the build error, whose list would change with the features that are on.
        #[diagnostic::do_not_recommend]
        impl Validate for $leaf {
            const PLAIN: bool = true;
        }
    )+};
}

leaves!((), bool, char, f32, f64);
leaves!(
    u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize
);
leaves!(
    NonZeroU8,
    NonZeroU16,
    NonZeroU32,
    NonZeroU64,
    NonZeroU128,
    NonZeroUsize
);
leaves!(
    NonZeroI8,
    NonZeroI16,
    NonZeroI32,
    NonZeroI64,
    NonZeroI128,
    NonZeroIsize
);
leaves!(
    AtomicBool,
    AtomicU8,
    AtomicU16,
    AtomicU32,
    AtomicU64,
    AtomicUsize
);
leaves!(AtomicI8, AtomicI16, AtomicI32, AtomicI64, AtomicIsize);
leaves!(
    Duration, SystemTime, Path, PathBuf, OsStr, OsString, CStr, CString
);
leaves!(
    IpAddr,
    Ipv4Addr,
    Ipv6Addr,
    SocketAddr,
    SocketAddrV4,
    SocketAddrV6
);
leaves!(Value, serde_json::Map<String, Value>, serde_json::Number);
leaves!(url::Url, Problem, JobId);

// The column types of the database layer, each under the feature of its crate.
#[cfg(feature = "uuid")]
leaves!(uuid::Uuid);
#[cfg(feature = "rust_decimal")]
leaves!(rust_decimal::Decimal);
#[cfg(feature = "bigdecimal")]
leaves!(bigdecimal::BigDecimal);
#[cfg(feature = "ipnetwork")]
leaves!(ipnetwork::IpNetwork);
#[cfg(feature = "mac_address")]
leaves!(mac_address::MacAddress);
#[cfg(all(
    feature = "pgvector",
    any(feature = "sqlite", feature = "postgres", feature = "mysql")
))]
leaves!(sea_orm::entity::prelude::PgVector);
#[cfg(feature = "chrono")]
leaves!(chrono::NaiveDate);
#[cfg(feature = "time")]
leaves!(
    time::Date,
    time::Time,
    time::PrimitiveDateTime,
    time::OffsetDateTime
);

// No database keeps a leap second: MariaDB stores such a value as zero, and every later read
// of the table fails. The `time` types cannot hold one.
#[cfg(feature = "chrono")]
macro_rules! no_leap_second {
    ($([$($generics:tt)*] $time:ty),+) => {$(
        #[diagnostic::do_not_recommend]
        impl<$($generics)*> Validate for $time {
            fn validate(&self, checker: &mut Checker<'_>) {
                // chrono counts one as nanoseconds past the second.
                if chrono::Timelike::nanosecond(self) >= 1_000_000_000 {
                    checker.fail("", "must not be a leap second");
                }
            }
        }
    )+};
}

#[cfg(feature = "chrono")]
no_leap_second!(
    [] chrono::NaiveTime,
    [] chrono::NaiveDateTime,
    [Tz: chrono::TimeZone] chrono::DateTime<Tz>
);

impl<T: Validate> Validate for Option<T> {
    holds!(T);

    fn validate(&self, checker: &mut Checker<'_>) {
        if let Some(value) = self {
            value.validate(checker);
        }
    }
}

impl<T: Validate + ?Sized> Validate for &T {
    holds!(T);

    fn validate(&self, checker: &mut Checker<'_>) {
        (**self).validate(checker);
    }
}

macro_rules! pointers {
    ($($pointer:ident),*) => {$(
        impl<T: Validate + ?Sized> Validate for $pointer<T> {
            holds!(T);

            fn validate(&self, checker: &mut Checker<'_>) {
                (**self).validate(checker);
            }
        }

    )*};
}

pointers!(Box, Arc, Rc);

impl<T: Validate + ToOwned + ?Sized> Validate for Cow<'_, T> {
    holds!(T);

    fn validate(&self, checker: &mut Checker<'_>) {
        (**self).validate(checker);
    }
}

fn items<'a, T: Validate + 'a>(values: impl Iterator<Item = &'a T>, checker: &mut Checker<'_>) {
    if T::PLAIN {
        return;
    }
    for (index, value) in values.enumerate() {
        if checker.full() {
            break;
        }
        checker.item(index, value);
    }
}

// A set or a heap keeps an order of its own, so an index would point at nothing the client
// sent.
fn unordered<'a, T: Validate + 'a>(values: impl Iterator<Item = &'a T>, checker: &mut Checker<'_>) {
    if T::PLAIN {
        return;
    }
    for value in values {
        if checker.full() {
            break;
        }
        checker.field("", value);
    }
}

macro_rules! lists {
    ($walk:ident: $($list:ident),*) => {$(
        impl<T: Validate> Validate for $list<T> {
            holds!(T);

            fn validate(&self, checker: &mut Checker<'_>) {
                $walk(self.iter(), checker);
            }
        }

    )*};
}

lists!(items: Vec, VecDeque, LinkedList);
lists!(unordered: BTreeSet, BinaryHeap);

impl<T: Validate, S> Validate for HashSet<T, S> {
    holds!(T);

    fn validate(&self, checker: &mut Checker<'_>) {
        unordered(self.iter(), checker);
    }
}

impl<T: Validate> Validate for [T] {
    holds!(T);

    fn validate(&self, checker: &mut Checker<'_>) {
        items(self.iter(), checker);
    }
}

impl<T: Validate, const N: usize> Validate for [T; N] {
    holds!(T);

    fn validate(&self, checker: &mut Checker<'_>) {
        items(self.iter(), checker);
    }
}

fn entries<'a, K: Serialize + Validate + 'a, V: Validate + 'a>(
    map: impl Iterator<Item = (&'a K, &'a V)>,
    checker: &mut Checker<'_>,
) {
    if K::PLAIN && V::PLAIN {
        return;
    }
    for (key, value) in map {
        if checker.full() {
            break;
        }
        checker.entry(key, value);
    }
}

impl<K: Serialize + Validate, V: Validate, S> Validate for HashMap<K, V, S> {
    holds!(K, V);

    fn validate(&self, checker: &mut Checker<'_>) {
        entries(self.iter(), checker);
    }
}

impl<K: Serialize + Validate, V: Validate> Validate for BTreeMap<K, V> {
    holds!(K, V);

    fn validate(&self, checker: &mut Checker<'_>) {
        entries(self.iter(), checker);
    }
}

macro_rules! tuple {
    ($(($item:ident $index:tt))+) => {
        impl<$($item: Validate),+> Validate for ($($item,)+) {
            holds!($($item),+);

            fn validate(&self, checker: &mut Checker<'_>) {
                $(checker.item($index, &self.$index);)+
            }
        }

    };
}

// Serde reads tuples of up to 16 values.
macro_rules! tuples {
    ([$($done:tt)*]) => {};
    ([$($done:tt)*] $next:tt $($rest:tt)*) => {
        tuple!($($done)* $next);
        tuples!([$($done)* $next] $($rest)*);
    };
}

tuples!([] (A 0) (B 1) (C 2) (D 3) (E 4) (F 5) (G 6) (H 7) (I 8) (J 9) (K 10) (L 11) (M 12)
    (N 13) (O 14) (P 15));

// There is nothing in it to check.
impl<T: ?Sized> Validate for PhantomData<T> {}

impl<T: Validate, E: Validate> Validate for Result<T, E> {
    holds!(T, E);

    fn validate(&self, checker: &mut Checker<'_>) {
        match self {
            Ok(value) => checker.field("Ok", value),
            Err(error) => checker.field("Err", error),
        }
    }
}

impl<T: Validate> Validate for Bound<T> {
    holds!(T);

    fn validate(&self, checker: &mut Checker<'_>) {
        match self {
            Bound::Included(value) => checker.field("Included", value),
            Bound::Excluded(value) => checker.field("Excluded", value),
            Bound::Unbounded => {}
        }
    }
}

impl<T: Validate> Validate for Range<T> {
    holds!(T);

    fn validate(&self, checker: &mut Checker<'_>) {
        checker.field("start", &self.start);
        checker.field("end", &self.end);
    }
}

impl<T: Validate> Validate for RangeInclusive<T> {
    holds!(T);

    fn validate(&self, checker: &mut Checker<'_>) {
        checker.field("start", self.start());
        checker.field("end", self.end());
    }
}

macro_rules! wrappers {
    ($($wrapper:ident $value:ident => $inner:expr),+ $(,)?) => {$(
        impl<T: Validate> Validate for $wrapper<T> {
            holds!(T);

            fn validate(&self, checker: &mut Checker<'_>) {
                let $value = self;
                $inner.validate(checker);
            }
        }
    )+};
}

wrappers!(
    Reverse value => value.0,
    Wrapping value => value.0,
    RefCell value => value.borrow(),
    Mutex value => value.lock().unwrap_or_else(PoisonError::into_inner),
    RwLock value => value.read().unwrap_or_else(PoisonError::into_inner),
);

impl<T: Validate + Copy> Validate for Cell<T> {
    holds!(T);

    fn validate(&self, checker: &mut Checker<'_>) {
        self.get().validate(checker);
    }
}

// Generated code asks about a field's type with `(&&Nested(&field)).items()` and `.keys()`.
// Method lookup takes the first trait below that fits, which needs no bound on the type.
pub struct Nested<'a, T: ?Sized>(pub &'a T);

// A length counts items for anything that iterates, and characters for text.
pub trait ViaList {
    fn items(&self) -> bool {
        true
    }
}

impl<'a, T> ViaList for &Nested<'a, T> where &'a T: IntoIterator {}

pub trait ViaText {
    fn items(&self) -> bool {
        false
    }
}

impl<T: ?Sized> ViaText for Nested<'_, T> {}

// The keys of a map, as many as can each be given a failure.
pub trait ViaKeys {
    fn keys(&self) -> Vec<String>;
}

impl<'a, T: ?Sized, K: Serialize + Validate + 'a, V: 'a> ViaKeys for &Nested<'a, T>
where
    &'a T: IntoIterator<Item = (&'a K, &'a V)>,
{
    fn keys(&self) -> Vec<String> {
        let entries = self.0.into_iter().take(MAX_FAILURES);
        entries.map(|(key, _)| key_name(key)).collect()
    }
}

pub trait ViaNoKeys {
    fn keys(&self) -> Vec<String> {
        Vec::new()
    }
}

impl<T: ?Sized> ViaNoKeys for Nested<'_, T> {}

#[cfg(test)]
mod tests {
    use super::*;

    struct Own;

    impl Validate for Own {}

    #[test]
    fn only_what_has_nothing_to_check_is_plain() {
        fn plain<T: Validate>() -> bool {
            T::PLAIN
        }
        assert!(plain::<u32>() && plain::<Value>() && plain::<Vec<Option<[f64; 3]>>>());
        assert!(plain::<HashMap<u32, (bool, char)>>());
        assert!(!plain::<String>() && !plain::<Box<str>>() && !plain::<Own>());
        assert!(!plain::<Vec<(u32, String)>>() && !plain::<Option<Own>>());
        assert!(!plain::<HashMap<String, u32>>() && !plain::<BTreeMap<u32, String>>());
        assert!(!plain::<std::result::Result<u32, String>>());
        #[cfg(feature = "chrono")]
        assert!(plain::<chrono::NaiveDate>() && !plain::<Vec<chrono::NaiveTime>>());
    }
}
