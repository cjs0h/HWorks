//! `name:type` arguments, and what each type is in an entity, a migration, a request and a test.

use super::columns::{self, Engine};
use super::names::{is_snake_case, pascal};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Field {
    /// As given. The column of a reference is `<name>_id`: see `column`.
    pub name: String,
    pub kind: Kind,
    /// The type of the developer's own that holds the value, in place of the one of `kind`.
    pub own: Option<Own>,
    pub optional: bool,
    pub unique: bool,
    pub stored: Stored,
}

/// What a hand-written entity says of a column beyond its type.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Stored {
    /// The name in the table, when it is not the field's.
    pub column: Option<String>,
    /// The variant of `Column`, when it is not the field's name.
    pub variant: Option<String>,
    /// The `ColumnType`, when it is not the usual one of the kind.
    pub column_type: Option<String>,
    /// The length of a `String`, when the entity writes one.
    pub length: Option<u32>,
    /// Whether SQLite stores it, which keeps 15 digits of a decimal.
    pub on_sqlite: bool,
    /// The precision and scale of a `Decimal`, when they are not 16 and 4.
    pub digits: Option<(u32, u32)>,
    /// `default_value` or `default_expr`, as the entity writes it.
    pub default: Option<String>,
    pub comment: Option<String>,
    pub extra: Option<String>,
    pub index: bool,
    /// The name of a key that is unique together with the other columns that name it.
    pub unique_key: Option<String>,
    /// Whether a reference has no foreign key, and what the key does when it has one.
    pub skip_key: bool,
    pub on_delete: Option<String>,
    pub on_update: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    String,
    Text,
    Email,
    Url,
    Smallint,
    Int,
    Bigint,
    Real,
    Float,
    Decimal,
    Bool,
    Uuid,
    Datetime,
    Timestamp,
    Date,
    Time,
    Json,
    Jsonb,
    Bytes,
    Inet,
    Macaddr,
    Vector,
    Array(Box<Kind>),
    Ref(Box<Reference>),
    /// Any other type, as code outside the entity's file names it. Its column is in `Stored`,
    /// when it is known.
    Other(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Reference {
    pub entity: String,
    /// The field of the entity that holds it.
    pub column: String,
    /// The field it points to, and what that is; only the entity's file can tell.
    pub to: String,
    pub id: Field,
}

/// A type that the project defines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Own {
    /// Such as `crate::language::Language`.
    pub path: String,
    pub values: Values,
    /// Whether it has what a request and a response need of it.
    pub ready: bool,
}

/// How a value of a type of the project's own is written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Values {
    /// One of these expressions: an enum.
    OneOf(Vec<String>),
    /// The type around the value of the field: a newtype.
    Around,
    Unknown,
}

// The length of a `String` whose entity writes none, as `.sync_schema(..)` has it on MySQL.
const STRING: u32 = 255;
// The longest address mail can be sent to.
pub(super) const EMAIL: u32 = 254;

pub(super) const TYPES: &str = "string, text, email, url, smallint, int, bigint, real, float, \
                                decimal, bool, uuid, datetime, timestamp, date, time, json, \
                                jsonb, bytes, inet, macaddr, vector, array:<type> or ref:<entity>";

// A unique key of MySQL holds no more than this.
pub(super) const UNIQUE_URL: u32 = 768;
// The most characters that always fit the `text` column of MySQL.
const TEXT: u32 = 16_000;
// The most bytes of its `blob` column.
const BLOB: u32 = 65_535;
// The most items of an array.
const ITEMS: u32 = 1000;
// The digits a `Decimal` of Rust always holds.
const DIGITS: u32 = 28;

// MySQL's `TIMESTAMP`, which a date and time would otherwise be, drops the fraction of a second
// and ends in 2038; its `DATETIME` and `TIME` drop the fraction too.
const MYSQL_DATETIME: &str = "custom(\"datetime(6)\")";
const MYSQL_TIME: &str = "custom(\"time(6)\")";

pub(super) fn parse(given: &[String]) -> Result<Vec<Field>, String> {
    let mut fields: Vec<Field> = Vec::new();
    for argument in given {
        let field = one(argument)?;
        // Two names that give one column, or one variant of the entity's `Column`. A reference
        // also takes its own name, for the relation.
        let same = |other: &Field| {
            pascal(&other.column()) == pascal(&field.column())
                || other.name == field.column()
                || other.column() == field.name
        };
        if fields.iter().any(same) {
            return Err(format!("field `{}` is given twice", field.name));
        }
        fields.push(field);
    }
    Ok(fields)
}

// The types that take nothing after their name.
fn plain(given: &str) -> Option<Kind> {
    Some(match given {
        "string" => Kind::String,
        "text" => Kind::Text,
        "email" => Kind::Email,
        "url" => Kind::Url,
        "smallint" => Kind::Smallint,
        "int" => Kind::Int,
        "bigint" => Kind::Bigint,
        "real" => Kind::Real,
        "float" => Kind::Float,
        "decimal" => Kind::Decimal,
        "bool" => Kind::Bool,
        "uuid" => Kind::Uuid,
        "datetime" => Kind::Datetime,
        "timestamp" => Kind::Timestamp,
        "date" => Kind::Date,
        "time" => Kind::Time,
        "json" => Kind::Json,
        "jsonb" => Kind::Jsonb,
        "bytes" => Kind::Bytes,
        "inet" => Kind::Inet,
        "macaddr" => Kind::Macaddr,
        "vector" => Kind::Vector,
        _ => return None,
    })
}

fn one(argument: &str) -> Result<Field, String> {
    let mut parts = argument.split(':').peekable();
    let name = parts.next().unwrap_or_default();
    if !is_snake_case(name) || name.len() > 61 {
        return Err(format!(
            "field {name:?}: give name:type, the name a snake_case identifier that is not a keyword"
        ));
    }
    let refused = |why: &str| Err(format!("field `{name}`: {why}"));
    let Some(mut given) = parts.next() else {
        return refused(&format!("give it a type: {TYPES}"));
    };
    let mut optional = false;
    if let Some(stripped) = given.strip_suffix('?') {
        (given, optional) = (stripped, true);
    }
    let more = match given {
        "ref" | "array" => parts.next(),
        "string" | "decimal" | "vector" => parts.next_if(|next| *next != "unique"),
        _ => None,
    };
    let more = more.map(|more| match more.strip_suffix('?') {
        Some(more) => {
            optional = true;
            more
        }
        None => more,
    });
    let mut stored = Stored::default();
    let kind = match (given, more) {
        ("ref", Some(entity)) if is_snake_case(entity) => Kind::Ref(Box::new(Reference {
            entity: entity.to_owned(),
            column: format!("{name}_id"),
            to: "id".to_owned(),
            id: Field::new("id", Kind::Int, false, false),
        })),
        ("ref", _) => return refused("name the entity it points to: ref:<entity>, in snake_case"),
        ("array", more) => match more.and_then(plain) {
            // The rules of an address or a document are not for a list of them.
            Some(
                Kind::Email
                | Kind::Url
                | Kind::Json
                | Kind::Jsonb
                | Kind::Bytes
                | Kind::Inet
                | Kind::Macaddr
                | Kind::Vector,
            )
            | None => {
                return refused(
                    "name what it holds: array:<type>, one of string, text, smallint, int, \
                     bigint, real, float, decimal, bool, uuid, datetime, timestamp, date and time",
                );
            }
            Some(item) => Kind::Array(Box::new(item)),
        },
        ("string", Some(length)) => {
            stored.length = length.parse().ok().filter(|length| *length > 0);
            if stored.length.is_none() {
                return refused(&format!(
                    "`{length}` is no length: give string:<characters>, such as string:12"
                ));
            }
            Kind::String
        }
        ("decimal", Some(digits)) => {
            stored.digits = digits
                .split_once(',')
                .and_then(|(all, after)| Some((all.parse().ok()?, after.parse().ok()?)))
                .filter(|&(all, after)| (1..=DIGITS).contains(&all) && after <= all);
            if stored.digits.is_none() {
                return refused(&format!(
                    "`{digits}` are no digits: give decimal:<all>,<after the point>, such as \
                     decimal:20,4, with at most {DIGITS} in all"
                ));
            }
            Kind::Decimal
        }
        ("vector", length) => {
            let length = match length.map(str::parse::<u32>) {
                None => "None".to_owned(),
                Some(Ok(length)) if length > 0 => format!("Some({length})"),
                Some(_) => {
                    return refused("give the numbers it holds: vector:<count>, such as vector:3");
                }
            };
            stored.column_type = Some(format!("Vector({length})"));
            Kind::Vector
        }
        _ => match plain(given) {
            Some(kind) => kind,
            None => return refused(&format!("`{given}` is not a type: use {TYPES}")),
        },
    };
    let unique = match parts.next() {
        None => false,
        Some("unique") => true,
        Some(other) => return refused(&format!("`{other}` is not known: only `:unique` is")),
    };
    if parts.next().is_some() {
        return refused("has more parts than name:type:unique");
    }
    if unique && kind == Kind::Bool {
        return refused("a `bool` column cannot be unique: it would allow two rows");
    }
    if matches!(kind, Kind::Ref(_)) && name.ends_with("_id") {
        return refused("name the relation, not its column: the column gets `_id` by itself");
    }
    Ok(Field {
        stored,
        ..Field::new(name, kind, optional, unique)
    })
}

impl Kind {
    /// The type in the entity and outside it. See `Field::import`.
    pub fn rust(&self) -> String {
        let plain = match self {
            Self::String | Self::Text | Self::Email | Self::Url => "String",
            Self::Smallint => "i16",
            Self::Int => "i32",
            Self::Bigint => "i64",
            Self::Real => "f32",
            Self::Float => "f64",
            Self::Bool => "bool",
            Self::Decimal => "Decimal",
            Self::Uuid => "Uuid",
            Self::Datetime => "DateTimeUtc",
            Self::Timestamp => "DateTime",
            Self::Date => "Date",
            Self::Time => "Time",
            Self::Json | Self::Jsonb => "Json",
            Self::Bytes => "Vec<u8>",
            Self::Inet => "IpNetwork",
            // The prelude of sea_orm lacks it.
            Self::Macaddr => "hworks::mac_address::MacAddress",
            Self::Vector => "PgVector",
            Self::Array(item) => return format!("Vec<{}>", item.rust()),
            Self::Ref(reference) => return reference.id.plain_type(),
            Self::Other(rust) => rust,
        };
        plain.to_owned()
    }

    fn import(&self) -> Option<&'static str> {
        Some(match self {
            Self::Decimal => "Decimal",
            Self::Uuid => "Uuid",
            Self::Datetime => "DateTimeUtc",
            Self::Timestamp => "DateTime",
            Self::Date => "Date",
            Self::Time => "Time",
            Self::Json | Self::Jsonb => "Json",
            Self::Inet => "IpNetwork",
            Self::Vector => "PgVector",
            Self::Array(item) => return item.import(),
            Self::Ref(reference) => return reference.id.import(),
            _ => return None,
        })
    }

    /// The feature of hworks that the type comes with, when no database brings it.
    pub fn feature(&self) -> Option<&'static str> {
        match self {
            Self::Inet => Some("ipnetwork"),
            Self::Macaddr => Some("mac_address"),
            Self::Vector => Some("pgvector"),
            _ => None,
        }
    }

    /// Whether two values that are equal are always the same: a type of floating point is not.
    pub fn is_eq(&self) -> bool {
        match self {
            Self::Real | Self::Float | Self::Vector => false,
            Self::Array(item) => item.is_eq(),
            Self::Other(rust) => !["f32", "f64"].iter().any(|float| rust.contains(float)),
            _ => true,
        }
    }

    /// The column sea_orm gives the type of Rust when the entity says nothing.
    pub fn default_column(&self) -> Option<String> {
        let plain = match self {
            Self::String | Self::Text | Self::Email | Self::Url => "String(StringLen::None)",
            Self::Smallint => "SmallInteger",
            Self::Int => "Integer",
            Self::Bigint => "BigInteger",
            Self::Real => "Float",
            Self::Float => "Double",
            Self::Decimal => "Decimal(None)",
            Self::Bool => "Boolean",
            Self::Uuid => "Uuid",
            Self::Datetime => "TimestampWithTimeZone",
            Self::Timestamp => "DateTime",
            Self::Date => "Date",
            Self::Time => "Time",
            Self::Json | Self::Jsonb => "Json",
            Self::Bytes => "VarBinary(StringLen::None)",
            Self::Inet => "Inet",
            Self::Macaddr => "MacAddr",
            Self::Vector => "Vector(None)",
            Self::Array(item) => {
                let item = item.default_column()?;
                return Some(format!("Array(RcOrArc::new(ColumnType::{item}))"));
            }
            Self::Ref(reference) => return reference.id.default_column(),
            Self::Other(_) => return None,
        };
        Some(plain.to_owned())
    }

    // An expression for a value; each `n` from 1 to 9 gives another one, `bool` apart.
    fn sample(&self, name: &str, n: u32) -> Option<String> {
        Some(match self {
            Self::String | Self::Text => format!("\"{name} {n}\".to_owned()"),
            Self::Email => format!("\"user{n}@example.com\".to_owned()"),
            Self::Url => format!("\"https://example.com/{n}\".to_owned()"),
            Self::Smallint | Self::Int | Self::Bigint => n.to_string(),
            Self::Real | Self::Float => format!("{n}.5"),
            Self::Decimal => format!("\"{n}.25\".parse().unwrap()"),
            Self::Bool => (n % 2 == 1).to_string(),
            Self::Uuid => format!("\"00000000-0000-0000-0000-{n:012}\".parse().unwrap()"),
            Self::Datetime => format!("\"2030-01-0{n}T03:04:05Z\".parse().unwrap()"),
            Self::Timestamp => format!("\"2030-01-0{n}T03:04:05\".parse().unwrap()"),
            Self::Date => format!("\"2030-01-0{n}\".parse().unwrap()"),
            Self::Time => format!("\"03:04:0{n}\".parse().unwrap()"),
            Self::Json | Self::Jsonb => format!("hworks::serde_json::json!({{ \"n\": {n} }})"),
            Self::Bytes => format!("vec![{n}, 2, 3]"),
            Self::Inet => format!("\"10.0.0.{n}/32\".parse().unwrap()"),
            Self::Macaddr => format!("\"02:00:00:00:00:0{n}\".parse().unwrap()"),
            Self::Vector => format!("vec![{n}.5, 2.0, 3.0].into()"),
            Self::Array(item) => format!("vec![{}]", item.sample(name, n)?),
            Self::Ref(reference) => reference.id.id_sample(n)?,
            Self::Other(rust) => match rust.as_str() {
                "i8" | "u8" | "u16" | "u32" | "u64" => n.to_string(),
                _ => return None,
            },
        })
    }
}

// The types of the language that a column holds and no short name stands for.
const PRIMITIVES: [&str; 5] = ["i8", "u16", "u32", "u64", "u8"];

// The types a `String` column can also have that hold any text.
fn holds_text(column_type: &str) -> bool {
    column_type == "String(StringLen::Max)"
        || columns::between(column_type, "custom(\"", "\")").is_some_and(|given| {
            let given = given.to_ascii_lowercase();
            ["citext", "text", "tinytext", "mediumtext", "longtext"].contains(&given.as_str())
        })
}

impl Field {
    pub fn new(name: &str, kind: Kind, optional: bool, unique: bool) -> Self {
        Self {
            name: name.to_owned(),
            kind,
            own: None,
            optional,
            unique,
            stored: Stored::default(),
        }
    }

    /// The field of the entity, the request and the response.
    pub fn column(&self) -> String {
        match &self.kind {
            Kind::Ref(reference) => reference.column.clone(),
            _ => self.name.clone(),
        }
    }

    /// The name of the column in the table.
    pub fn table_column(&self) -> String {
        self.stored.column.clone().unwrap_or_else(|| self.column())
    }

    /// The variant of the entity's `Column`.
    pub fn variant(&self) -> String {
        let given = self.stored.variant.clone();
        given.unwrap_or_else(|| pascal(&self.column()))
    }

    /// Whether rows must differ in the field, alone or with others.
    pub fn is_keyed(&self) -> bool {
        self.unique || self.stored.unique_key.is_some()
    }

    /// The entity a reference points to.
    pub fn target(&self) -> Option<&str> {
        match &self.kind {
            Kind::Ref(reference) => Some(&reference.entity),
            _ => None,
        }
    }

    /// Whether another file can name the type: one of the language, or by its path.
    pub fn is_nameable(&self) -> bool {
        match &self.kind {
            _ if self.own.is_some() => true,
            Kind::Other(rust) => {
                let item = rust.trim_start_matches("Vec<").trim_end_matches('>');
                item.contains("::") || PRIMITIVES.contains(&item)
            }
            Kind::Ref(reference) => reference.id.is_nameable(),
            _ => true,
        }
    }

    /// Why sea_orm does not read the type back from `engine`, though it makes the column.
    pub fn unread(&self, engine: Engine) -> Option<String> {
        let kind = match &self.kind {
            Kind::Ref(reference) => &reference.id.kind,
            kind => kind,
        };
        let Kind::Other(rust) = kind else { return None };
        let name = engine.name();
        match (engine, rust.as_str()) {
            (Engine::Postgres, "i8" | "u8" | "u16" | "u64") | (Engine::Sqlite, "u64") => Some(
                format!("sea_orm has no `{rust}` on {name}: make it an `i16`, `i32` or `i64`"),
            ),
            // It makes a `bigint` and reads an `integer`.
            (Engine::Postgres, "u32") if self.column_type(false).as_deref() != Some("Integer") => {
                Some(format!(
                    "sea_orm reads a `{rust}` from {name} only with column_type = \"Integer\": add \
                     that, or make it an `i64`"
                ))
            }
            _ => None,
        }
    }

    /// Whether an endpoint can take the value as a part of its path.
    pub fn fits_a_path(&self) -> bool {
        let fits = match &self.kind {
            Kind::Smallint | Kind::Int | Kind::Bigint | Kind::Uuid => true,
            Kind::String => self.takes_text() || self.exact_length().is_some(),
            Kind::Other(rust) => PRIMITIVES.contains(&rust.as_str()),
            _ => false,
        };
        fits && self.own.is_none()
    }

    /// The most characters of each text in an array of them.
    pub fn longest_item(&self) -> Option<u32> {
        match &self.kind {
            _ if self.own.is_some() => None,
            Kind::Array(item) if **item == Kind::String => Some(STRING),
            Kind::Array(item) if **item == Kind::Text => Some(TEXT),
            _ => None,
        }
    }

    /// The most characters a `String` takes.
    pub fn longest(&self) -> u32 {
        self.stored.length.unwrap_or(STRING)
    }

    /// The precision and scale of a `Decimal`.
    pub fn digits(&self) -> (u32, u32) {
        self.stored.digits.unwrap_or((16, 4))
    }

    /// How many digits a `Decimal` may have before the point, and how many after it, to come
    /// back as it was. `None` for a column that takes any.
    pub fn exact_digits(&self) -> Option<(u32, u32)> {
        if self.stored.column_type.is_some() {
            return None;
        }
        let (precision, scale) = self.digits();
        // The tests of a project may run on SQLite when the project does not, so what fits there
        // is held to it.
        let kept = match precision <= 16 || self.stored.on_sqlite {
            true => 15,
            false => DIGITS,
        };
        Some((precision.min(kept).saturating_sub(scale), scale))
    }

    // Without the `Option`.
    fn plain_type(&self) -> String {
        match &self.own {
            Some(own) => own.path.clone(),
            None => self.kind.rust(),
        }
    }

    /// The type in the entity, the request and the response. See `import`.
    pub fn rust_type(&self) -> String {
        let plain = self.plain_type();
        if self.optional {
            format!("Option<{plain}>")
        } else {
            plain
        }
    }

    /// The name to import from `hworks::sea_orm::entity::prelude` outside an entity's file.
    pub fn import(&self) -> Option<&'static str> {
        match self.own {
            Some(_) => None,
            None => self.kind.import(),
        }
    }

    /// Whether a value is copied by using it.
    pub fn is_copy(&self) -> bool {
        match &self.kind {
            _ if self.own.is_some() => false,
            Kind::Ref(reference) => reference.id.is_copy(),
            Kind::String
            | Kind::Text
            | Kind::Email
            | Kind::Url
            | Kind::Json
            | Kind::Jsonb
            | Kind::Bytes
            | Kind::Vector
            | Kind::Array(_) => false,
            Kind::Other(rust) => PRIMITIVES.contains(&rust.as_str()),
            _ => true,
        }
    }

    /// The value behind the reference `given`, as an owned one.
    pub fn owned(&self, given: &str) -> String {
        match &self.kind {
            _ if self.is_copy() => format!("*{given}"),
            Kind::Ref(reference) => reference.id.owned(given),
            Kind::String | Kind::Text | Kind::Email | Kind::Url if self.own.is_none() => {
                format!("{given}.as_str()")
            }
            // `clone` of a type that is `Copy` as well is a warning of clippy.
            _ => format!("{given}.to_owned()"),
        }
    }

    /// The setting of the schema for a type that has none of its own.
    pub fn schema(&self) -> Option<String> {
        let sent = match &self.kind {
            _ if self.own.is_some() => return None,
            Kind::Inet | Kind::Macaddr => "String",
            Kind::Vector => "Vec<f32>",
            Kind::Other(rust) => match rust.rsplit("::").next().unwrap_or_default() {
                "OffsetDateTime"
                | "PrimitiveDateTime"
                | "TextUuid"
                | "TimeDate"
                | "TimeDateTime"
                | "TimeDateTimeWithTimeZone"
                | "TimeTime" => "String",
                _ => return None,
            },
            _ => return None,
        };
        let sent = match self.optional {
            true => format!("Option<{sent}>"),
            false => sent.to_owned(),
        };
        Some(format!("#[schemars(with = \"{sent}\")]"))
    }

    fn url_length(&self) -> u32 {
        let usual = if self.unique { UNIQUE_URL } else { 2048 };
        self.stored.length.unwrap_or(usual)
    }

    fn email_length(&self) -> u32 {
        self.stored.length.unwrap_or(EMAIL)
    }

    /// The column sea_orm gives the type of Rust when the entity says nothing.
    pub fn default_column(&self) -> Option<String> {
        self.kind.default_column()
    }

    /// The `ColumnType`, without the `ColumnType::`; `None` for a type that does not say.
    pub fn column_type(&self, mysql: bool) -> Option<String> {
        if let Some(given) = &self.stored.column_type {
            return Some(given.clone());
        }
        let sized = |length: u32| format!("String(StringLen::N({length}))");
        Some(match &self.kind {
            // The entity and the table agree without a length, which `.sync_schema(..)` gives
            // MySQL as 255 and PostgreSQL not at all.
            Kind::String => match self.stored.length {
                Some(length) => sized(length),
                None => return self.default_column(),
            },
            Kind::Email => sized(self.email_length()),
            Kind::Url => sized(self.url_length()),
            Kind::Text => "Text".to_owned(),
            Kind::Decimal => {
                let (precision, scale) = self.digits();
                format!("Decimal(Some(({precision}, {scale})))")
            }
            Kind::Jsonb => "JsonBinary".to_owned(),
            Kind::Bytes => "Blob".to_owned(),
            Kind::Datetime | Kind::Timestamp if mysql => MYSQL_DATETIME.to_owned(),
            Kind::Time if mysql => MYSQL_TIME.to_owned(),
            Kind::Array(item) if **item == Kind::Text => {
                "Array(RcOrArc::new(ColumnType::Text))".to_owned()
            }
            Kind::Ref(reference) => return reference.id.column_type(mysql),
            _ => return self.default_column(),
        })
    }

    /// The `#[sea_orm(..)]` line of the field in the entity, when it needs one.
    pub fn column_attribute(&self, mysql: bool) -> Option<String> {
        let column = self
            .column_type(mysql)
            .filter(|column| Some(column) != self.default_column().as_ref())
            .map(|column| format!("column_type = \"{}\"", column.replace('"', "\\\"")));
        let unique = self.unique.then(|| "unique".to_owned());
        let parts: Vec<_> = column.into_iter().chain(unique).collect();
        (!parts.is_empty()).then(|| format!("#[sea_orm({})]", parts.join(", ")))
    }

    /// The column in a migration, with the functions of `sea_orm_migration::schema`; `None` for a
    /// type that does not say what its column is.
    pub fn migration_column(&self, mysql: bool) -> Option<String> {
        let column_type = self.column_type(mysql)?;
        let (made, settled) = columns::made(
            &column_type,
            &self.table_column(),
            self.optional,
            self.unique,
        );
        let mut more = String::new();
        if !settled {
            more.push_str(".unique_key()");
        }
        if let Some(value) = &self.stored.default {
            more.push_str(&format!(".default({value})"));
        }
        if let Some(comment) = &self.stored.comment {
            more.push_str(&format!(".comment({comment})"));
        }
        if let Some(extra) = &self.stored.extra {
            more.push_str(&format!(".extra({extra})"));
        }
        Some(match more.as_str() {
            "" => made,
            more => format!("{made}{more}.take()"),
        })
    }

    // The exact length of a `char(n)`, which PostgreSQL gives back filled up with spaces.
    fn exact_length(&self) -> Option<u32> {
        let given = self.stored.column_type.as_deref()?;
        let length = columns::between(given, "Char(Some(", "))")?;
        length.parse().ok()
    }

    // Whether the column takes any text up to its length.
    fn takes_text(&self) -> bool {
        self.stored.column_type.as_deref().is_none_or(holds_text)
    }

    /// The `#[validate(..)]` line of the field in a request, when its type has a rule.
    pub fn validation(&self) -> Option<String> {
        if self.own.is_some() {
            return None;
        }
        let rules = match &self.kind {
            Kind::String if self.exact_length().is_some() => {
                format!("length(equal = {})", self.exact_length()?)
            }
            Kind::String | Kind::Text if !self.takes_text() => return None,
            Kind::Text => format!("length(min = 1, max = {TEXT})"),
            Kind::String if self.stored.column_type.is_some() => {
                format!("length(min = 1, max = {TEXT})")
            }
            Kind::String => format!("length(min = 1, max = {})", self.longest()),
            Kind::Email => format!("email, length(max = {})", self.email_length()),
            Kind::Url => format!("url, length(max = {})", self.url_length()),
            Kind::Bytes => match self.stored.column_type.as_deref() {
                None => format!("length(max = {BLOB})"),
                Some(given) => {
                    let sized = columns::between(given, "VarBinary(StringLen::N(", "))");
                    let exact = columns::between(given, "Binary(", ")");
                    match (sized, exact) {
                        (Some(length), _) => format!("length(max = {length})"),
                        (_, Some(length)) => format!("length(equal = {length})"),
                        _ if given == "VarBinary(StringLen::None)" => {
                            format!("length(max = {STRING})")
                        }
                        _ => return None,
                    }
                }
            },
            // Each item has a rule of its own, where it needs one.
            Kind::Array(_) => format!("length(max = {ITEMS})"),
            // More is no number of PostgreSQL and SQLite.
            Kind::Other(rust) if rust == "u64" => format!("range(max = {})", i64::MAX),
            Kind::Ref(reference) => return reference.id.validation(),
            _ => return None,
        };
        Some(format!("#[validate({rules})]"))
    }

    /// An expression for a request's value, without the `Some` of an optional field. Each `n`
    /// from 1 to 9 gives another value, `bool` and an enum apart. For a reference it is the id
    /// `n`. `None` for a type of which no value can be told.
    pub fn sample(&self, n: u32) -> Option<String> {
        match &self.own {
            Some(own) => self.of(own, self.plain_sample(n), n),
            None => self.plain_sample(n),
        }
    }

    fn of(&self, own: &Own, plain: Option<String>, n: u32) -> Option<String> {
        match &own.values {
            Values::OneOf(values) => {
                let first = n.saturating_sub(1) as usize;
                values.get(first % values.len().max(1)).cloned()
            }
            Values::Around => Some(format!("{}({})", own.path, plain?)),
            Values::Unknown => None,
        }
    }

    fn plain_sample(&self, n: u32) -> Option<String> {
        if let Some(length) = self.exact_length() {
            let digits = n.to_string();
            let text: String = digits.chars().cycle().take(length as usize).collect();
            return Some(format!("\"{text}\".to_owned()"));
        }
        match &self.kind {
            Kind::String | Kind::Text if !self.takes_text() => None,
            // A column too short for the name gets the number alone.
            Kind::String if self.name.len() + 2 > self.longest() as usize => {
                Some(format!("\"{n}\".to_owned()"))
            }
            Kind::Decimal => {
                let value = match self.exact_digits() {
                    Some((0, _)) => format!("0.{n}"),
                    Some((_, 0)) => n.to_string(),
                    Some((_, 1)) => format!("{n}.5"),
                    _ => format!("{n}.25"),
                };
                Some(format!("\"{value}\".parse().unwrap()"))
            }
            Kind::Bytes => {
                let given = self.stored.column_type.as_deref().unwrap_or_default();
                match columns::between(given, "Binary(", ")") {
                    Some(length) => Some(format!("vec![{n}; {length}]")),
                    None => self.kind.sample(&self.name, n),
                }
            }
            Kind::Vector => {
                let given = self.stored.column_type.as_deref().unwrap_or_default();
                match columns::between(given, "Vector(Some(", "))") {
                    Some(length) => Some(format!("vec![{n}.5; {length}].into()")),
                    None => self.kind.sample(&self.name, n),
                }
            }
            kind => kind.sample(&self.name, n),
        }
    }

    /// The id `n`, for a field that is a primary key.
    pub fn id_sample(&self, n: u32) -> Option<String> {
        let plain = match &self.kind {
            Kind::String | Kind::Text if self.exact_length().is_none() => {
                self.takes_text().then(|| format!("\"{n}\".to_owned()"))
            }
            _ => self.plain_sample(n),
        };
        match &self.own {
            Some(own) => self.of(own, plain, n),
            None => plain,
        }
    }

    /// An expression the validation rule refuses, for the types that have one.
    pub fn invalid_sample(&self) -> Option<String> {
        if self.own.is_some() {
            return None;
        }
        match &self.kind {
            Kind::String | Kind::Text if self.exact_length().is_some() || self.takes_text() => {
                Some("String::new()".to_owned())
            }
            Kind::Email => Some("\"not an address\".to_owned()".to_owned()),
            Kind::Url => Some("\"not a url\".to_owned()".to_owned()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(given: &[&str]) -> Result<Vec<Field>, String> {
        parse(&given.iter().map(|g| (*g).to_owned()).collect::<Vec<_>>())
    }

    fn field(given: &str) -> Field {
        parsed(&[given]).unwrap().remove(0)
    }

    #[test]
    fn each_type_has_its_column_its_rust_type_and_its_rule() {
        for (given, rust, column, attribute, rule) in [
            (
                "a:string",
                "String",
                "string(\"a\")",
                None,
                Some("#[validate(length(min = 1, max = 255))]"),
            ),
            (
                "a:text?",
                "Option<String>",
                "text_null(\"a\")",
                Some("#[sea_orm(column_type = \"Text\")]"),
                Some("#[validate(length(min = 1, max = 16000))]"),
            ),
            (
                "a:email:unique",
                "String",
                "string_len_uniq(\"a\", 254)",
                Some("#[sea_orm(column_type = \"String(StringLen::N(254))\", unique)]"),
                Some("#[validate(email, length(max = 254))]"),
            ),
            (
                "a:url",
                "String",
                "string_len(\"a\", 2048)",
                Some("#[sea_orm(column_type = \"String(StringLen::N(2048))\")]"),
                Some("#[validate(url, length(max = 2048))]"),
            ),
            (
                "a:url?:unique",
                "Option<String>",
                "string_len_null(\"a\", 768).unique_key().take()",
                Some("#[sea_orm(column_type = \"String(StringLen::N(768))\", unique)]"),
                Some("#[validate(url, length(max = 768))]"),
            ),
            ("a:int", "i32", "integer(\"a\")", None, None),
            ("a:bigint", "i64", "big_integer(\"a\")", None, None),
            ("a:float", "f64", "double(\"a\")", None, None),
            (
                "a:decimal",
                "Decimal",
                "decimal_len(\"a\", 16, 4)",
                Some("#[sea_orm(column_type = \"Decimal(Some((16, 4)))\")]"),
                None,
            ),
            ("a:bool", "bool", "boolean(\"a\")", None, None),
            ("a:uuid", "Uuid", "uuid(\"a\")", None, None),
            (
                "a:datetime",
                "DateTimeUtc",
                "timestamp_with_time_zone(\"a\")",
                None,
                None,
            ),
            ("a:date", "Date", "date(\"a\")", None, None),
            ("a:json", "Json", "json(\"a\")", None, None),
            (
                "a:jsonb:unique",
                "Json",
                "json_binary_uniq(\"a\")",
                Some("#[sea_orm(column_type = \"JsonBinary\", unique)]"),
                None,
            ),
            ("a:smallint", "i16", "small_integer(\"a\")", None, None),
            ("a:real", "f32", "float(\"a\")", None, None),
            ("a:timestamp", "DateTime", "date_time(\"a\")", None, None),
            ("a:time", "Time", "time(\"a\")", None, None),
            (
                "a:bytes",
                "Vec<u8>",
                "blob(\"a\")",
                Some("#[sea_orm(column_type = \"Blob\")]"),
                Some("#[validate(length(max = 65535))]"),
            ),
            (
                "a:string:12:unique",
                "String",
                "string_len_uniq(\"a\", 12)",
                Some("#[sea_orm(column_type = \"String(StringLen::N(12))\", unique)]"),
                Some("#[validate(length(min = 1, max = 12))]"),
            ),
            (
                "a:decimal:20,4?",
                "Option<Decimal>",
                "decimal_len_null(\"a\", 20, 4)",
                Some("#[sea_orm(column_type = \"Decimal(Some((20, 4)))\")]"),
                None,
            ),
            (
                "a:array:int",
                "Vec<i32>",
                "array(\"a\", ColumnType::Integer)",
                None,
                Some("#[validate(length(max = 1000))]"),
            ),
            (
                "a:inet",
                "IpNetwork",
                "ColumnDef::new_with_type(\"a\", ColumnType::Inet).not_null()",
                None,
                None,
            ),
            (
                "a:macaddr?",
                "Option<hworks::mac_address::MacAddress>",
                "ColumnDef::new_with_type(\"a\", ColumnType::MacAddr).null()",
                None,
                None,
            ),
            (
                "a:vector:3",
                "PgVector",
                "ColumnDef::new_with_type(\"a\", ColumnType::Vector(Some(3))).not_null()",
                Some("#[sea_orm(column_type = \"Vector(Some(3))\")]"),
                None,
            ),
            ("a:ref:user", "i32", "integer(\"a_id\")", None, None),
            (
                "a:ref:user?:unique",
                "Option<i32>",
                "integer_null(\"a_id\").unique_key().take()",
                Some("#[sea_orm(unique)]"),
                None,
            ),
        ] {
            let field = field(given);
            assert_eq!(field.rust_type(), rust, "{given}");
            assert_eq!(field.migration_column(false).unwrap(), column, "{given}");
            assert_eq!(
                field.column_attribute(false).as_deref(),
                attribute,
                "{given}"
            );
            assert_eq!(field.validation().as_deref(), rule, "{given}");
            let breakable = rule.is_some() && !["a:bytes", "a:array:int"].contains(&given);
            assert_eq!(field.invalid_sample().is_some(), breakable, "{given}");
            assert_ne!(field.sample(1), field.sample(2), "{given}");
        }
    }

    #[test]
    fn mysql_gets_the_columns_that_keep_fractions_of_a_second() {
        for (given, column, attribute) in [
            (
                "a:datetime",
                "custom(\"a\", \"datetime(6)\")",
                "custom(\\\"datetime(6)\\\")",
            ),
            (
                "a:timestamp",
                "custom(\"a\", \"datetime(6)\")",
                "custom(\\\"datetime(6)\\\")",
            ),
            (
                "a:time?",
                "custom_null(\"a\", \"time(6)\")",
                "custom(\\\"time(6)\\\")",
            ),
        ] {
            let field = field(given);
            assert_eq!(field.migration_column(true).unwrap(), column);
            let wanted = format!("#[sea_orm(column_type = \"{attribute}\")]");
            assert_eq!(field.column_attribute(true).unwrap(), wanted);
        }
    }

    #[test]
    fn a_column_of_a_fixed_size_gets_values_of_that_size() {
        let sized = |kind: Kind, column: &str| {
            let mut field = Field::new("a", kind, false, false);
            field.stored.column_type = Some(column.to_owned());
            field
        };
        for (field, value, rule) in [
            (
                sized(Kind::String, "Char(Some(4))"),
                "\"2222\".to_owned()",
                Some("#[validate(length(equal = 4))]"),
            ),
            (
                sized(Kind::Bytes, "Binary(3)"),
                "vec![2; 3]",
                Some("#[validate(length(equal = 3))]"),
            ),
            (
                sized(Kind::Bytes, "VarBinary(StringLen::N(9))"),
                "vec![2, 2, 3]",
                Some("#[validate(length(max = 9))]"),
            ),
            (
                sized(Kind::Vector, "Vector(Some(2))"),
                "vec![2.5; 2].into()",
                None,
            ),
        ] {
            assert_eq!(field.sample(2).unwrap(), value);
            assert_eq!(field.validation().as_deref(), rule, "{value}");
        }
        // A text that only some values fit has none that can be made up.
        let odd = sized(Kind::String, "custom(\"tsquery\")");
        assert!(odd.sample(1).is_none() && odd.validation().is_none());
        let free = sized(Kind::String, "custom(\"citext\")");
        assert!(free.sample(1).is_some() && free.validation().is_some());
    }

    #[test]
    fn a_type_of_the_project_is_made_from_what_it_is() {
        let own = |kind: Kind, values: Values| Field {
            own: Some(Own {
                path: "crate::a::Own".to_owned(),
                values,
                ready: true,
            }),
            ..Field::new("a", kind, true, false)
        };
        let listed = ["crate::a::Own::Ar", "crate::a::Own::En"].map(str::to_owned);
        let listed = own(
            Kind::Other("crate::a::Own".to_owned()),
            Values::OneOf(listed.to_vec()),
        );
        assert_eq!(listed.rust_type(), "Option<crate::a::Own>");
        assert_eq!(listed.sample(1).unwrap(), "crate::a::Own::Ar");
        assert_eq!(listed.sample(2).unwrap(), "crate::a::Own::En");
        assert_eq!(listed.sample(3).unwrap(), "crate::a::Own::Ar");

        let around = own(Kind::Uuid, Values::Around);
        assert_eq!(
            around.id_sample(7).unwrap(),
            "crate::a::Own(\"00000000-0000-0000-0000-000000000007\".parse().unwrap())"
        );
        // Its own rules are not this command's to know.
        assert!(around.import().is_none() && around.validation().is_none());
        assert!(own(Kind::String, Values::Unknown).sample(1).is_none());
    }

    #[test]
    fn what_a_hand_written_entity_says_is_carried_over() {
        let mut price = field("a:decimal?:unique");
        price.stored.digits = Some((10, 2));
        price.stored.default = Some("\"0\"".to_owned());
        price.stored.column = Some("Price".to_owned());
        assert_eq!(
            price.migration_column(false).unwrap(),
            "decimal_len_null(\"Price\", 10, 2).unique_key().default(\"0\").take()"
        );
        assert_eq!(price.exact_digits(), Some((8, 2)));
        price.stored.digits = Some((16, 4));
        assert_eq!(price.exact_digits(), Some((11, 4)));
        // More than SQLite keeps, which only matters where it does.
        price.stored.digits = Some((20, 4));
        assert_eq!(price.exact_digits(), Some((16, 4)));
        price.stored.on_sqlite = true;
        assert_eq!(price.exact_digits(), Some((11, 4)));
        // A column without digits takes any.
        price.stored.column_type = Some("Decimal(None)".to_owned());
        assert_eq!(price.exact_digits(), None);

        let mut code = field("name:string");
        code.stored.length = Some(3);
        assert_eq!(
            code.migration_column(false).unwrap(),
            "string_len(\"name\", 3)"
        );
        assert_eq!(
            code.validation().unwrap(),
            "#[validate(length(min = 1, max = 3))]"
        );
        assert_eq!(code.sample(2).unwrap(), "\"2\".to_owned()");
    }

    #[test]
    fn a_type_sea_orm_does_not_read_is_told_for_the_database_that_has_it_not() {
        for (rust, column, wanted) in [
            ("u8", None, &[Engine::Postgres][..]),
            ("u32", None, &[Engine::Postgres]),
            ("u32", Some("Integer"), &[]),
            ("u64", None, &[Engine::Sqlite, Engine::Postgres]),
            ("crate::a::Own", None, &[]),
        ] {
            let mut field = Field::new("a", Kind::Other(rust.to_owned()), false, false);
            field.stored.column_type = column.map(str::to_owned);
            let unread: Vec<Engine> = Engine::ALL
                .into_iter()
                .filter(|engine| field.unread(*engine).is_some())
                .collect();
            assert_eq!(unread, wanted, "{rust} {column:?}");
        }
        assert!(field("a:int").unread(Engine::Postgres).is_none());
    }

    #[test]
    fn a_field_name_leaves_room_for_the_id_of_a_reference() {
        let name = "a".repeat(61);
        assert_eq!(field(&format!("{name}:ref:user")).column().len(), 64);
        let error = parsed(&[&format!("{name}a:int")]).err().unwrap();
        assert!(error.contains(&name), "{error}");
    }

    // A command or an event may carry an `id`; only an entity has one already.
    #[test]
    fn a_field_may_be_called_id() {
        assert_eq!(field("id:bigint").column(), "id");
    }

    #[test]
    fn a_bad_field_is_an_error_that_names_it() {
        for (given, names) in [
            (&["title"][..], "title"),
            (&["Title:string"], "Title"),
            (&["a b:string"], "a b"),
            (&["type:string"], "type"),
            (&[":string"], "\"\""),
            (&["title:str"], "title"),
            (&["title:string:uniq"], "title"),
            (&["title:string:unique:x"], "title"),
            (&["code:string:0"], "code"),
            (&["code:string:12:13"], "code"),
            (&["price:decimal:20"], "price"),
            (&["price:decimal:29,4"], "price"),
            (&["price:decimal:4,5"], "price"),
            (&["tags:array"], "tags"),
            (&["tags:array:json"], "tags"),
            (&["tags:array:array:int"], "tags"),
            (&["embedding:vector:0"], "embedding"),
            (&["author:ref"], "author"),
            (&["author:ref:User"], "author"),
            (&["author_id:ref:user"], "author_id"),
            (&["title:string", "title:int"], "title"),
            (&["a_b:int", "a__b:int"], "a__b"),
            (&["author:ref:user", "author_id:int"], "author_id"),
            (&["author:ref:user", "author:string"], "author"),
            (&["author_id:int", "author:ref:user"], "author"),
            (&["done:bool:unique"], "done"),
        ] {
            let error = parsed(given).err().unwrap_or_else(|| panic!("{given:?}"));
            assert!(error.contains(names), "{given:?}: {error}");
        }
    }
}
