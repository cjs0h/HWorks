//! `name:type` arguments, and what each type is in an entity, a migration, a request and a test.

use super::names::{is_snake_case, pascal};

#[derive(Clone)]
pub(super) struct Field {
    /// As given. The column of a reference is `<name>_id`: see `column`.
    pub name: String,
    pub kind: Kind,
    pub optional: bool,
    pub unique: bool,
    pub stored: Stored,
}

/// What a hand-written entity says of a column beyond its type.
#[derive(Clone, Default)]
pub(super) struct Stored {
    /// The name in the table, when it is not the field's.
    pub column: Option<std::string::String>,
    /// The length of a `String`, when the entity writes one.
    pub length: Option<u32>,
    /// The precision and scale of a `Decimal`, when they are not 16 and 4.
    pub digits: Option<(u32, u32)>,
    /// `default_value`, as the entity writes it.
    pub default: Option<std::string::String>,
    pub index: bool,
    /// The name of a key that is unique together with the other columns that name it.
    pub unique_key: Option<std::string::String>,
    /// Whether a reference has no foreign key, and what the key does when it has one.
    pub skip_key: bool,
    pub on_delete: Option<std::string::String>,
    pub on_update: Option<std::string::String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    String,
    Text,
    Email,
    Url,
    Int,
    Bigint,
    Float,
    Decimal,
    Bool,
    Uuid,
    Datetime,
    Date,
    Json,
    /// `big` when the referenced id is a `bigint`; only the entity's file can tell.
    Ref {
        entity: std::string::String,
        big: bool,
    },
}

// The length of a `String` whose entity writes none, as `.sync_schema(..)` has it on MySQL.
const STRING: u32 = 255;
// The longest address mail can be sent to.
pub(super) const EMAIL: u32 = 254;

const TYPES: &str = "string, text, email, url, int, bigint, float, decimal, bool, uuid, datetime, \
                     date, json or ref:<entity>";

// A unique key of MySQL holds no more than this.
const UNIQUE_URL: u32 = 768;
// The most characters that always fit the `text` column of MySQL.
const TEXT: u32 = 16_000;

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

fn one(argument: &str) -> Result<Field, String> {
    let mut parts = argument.split(':');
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
    let target = if given == "ref" || given == "ref?" {
        parts.next()
    } else {
        None
    };
    let mut optional = false;
    if let Some(stripped) = given.strip_suffix('?') {
        (given, optional) = (stripped, true);
    }
    let target = target.map(|target| match target.strip_suffix('?') {
        Some(target) => {
            optional = true;
            target
        }
        None => target,
    });
    let kind = match (given, target) {
        ("string", _) => Kind::String,
        ("text", _) => Kind::Text,
        ("email", _) => Kind::Email,
        ("url", _) => Kind::Url,
        ("int", _) => Kind::Int,
        ("bigint", _) => Kind::Bigint,
        ("float", _) => Kind::Float,
        ("decimal", _) => Kind::Decimal,
        ("bool", _) => Kind::Bool,
        ("uuid", _) => Kind::Uuid,
        ("datetime", _) => Kind::Datetime,
        ("date", _) => Kind::Date,
        ("json", _) => Kind::Json,
        ("ref", Some(entity)) if is_snake_case(entity) => Kind::Ref {
            entity: entity.to_owned(),
            big: false,
        },
        ("ref", _) => return refused("name the entity it points to: ref:<entity>, in snake_case"),
        _ => return refused(&format!("`{given}` is not a type: use {TYPES}")),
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
    if unique && matches!(kind, Kind::Text | Kind::Json) {
        return refused("a `text` or `json` column cannot be unique on every database");
    }
    if matches!(kind, Kind::Ref { .. }) && name.ends_with("_id") {
        return refused("name the relation, not its column: the column gets `_id` by itself");
    }
    Ok(Field::new(name, kind, optional, unique))
}

impl Field {
    pub fn new(name: &str, kind: Kind, optional: bool, unique: bool) -> Self {
        Self {
            name: name.to_owned(),
            kind,
            optional,
            unique,
            stored: Stored::default(),
        }
    }

    /// The field of the entity, the request and the response.
    pub fn column(&self) -> String {
        match self.kind {
            Kind::Ref { .. } => format!("{}_id", self.name),
            _ => self.name.clone(),
        }
    }

    /// The name of the column in the table.
    pub fn table_column(&self) -> std::string::String {
        self.stored.column.clone().unwrap_or_else(|| self.column())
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
    /// back as it was: SQLite keeps 15 in all.
    pub fn exact_digits(&self) -> (u32, u32) {
        let (precision, scale) = self.digits();
        (precision.min(15).saturating_sub(scale), scale)
    }

    /// The type in the entity, the request and the response. See `import`.
    pub fn rust_type(&self) -> String {
        let plain = match self.kind {
            Kind::String | Kind::Text | Kind::Email | Kind::Url => "String",
            Kind::Int | Kind::Ref { big: false, .. } => "i32",
            Kind::Bigint | Kind::Ref { big: true, .. } => "i64",
            Kind::Float => "f64",
            Kind::Bool => "bool",
            Kind::Decimal => "Decimal",
            Kind::Uuid => "Uuid",
            Kind::Datetime => "DateTimeUtc",
            Kind::Date => "Date",
            Kind::Json => "Json",
        };
        if self.optional {
            format!("Option<{plain}>")
        } else {
            plain.to_owned()
        }
    }

    /// The name to import from `hworks::sea_orm::entity::prelude` outside an entity's file.
    pub fn import(&self) -> Option<&'static str> {
        match self.kind {
            Kind::Decimal => Some("Decimal"),
            Kind::Uuid => Some("Uuid"),
            Kind::Datetime => Some("DateTimeUtc"),
            Kind::Date => Some("Date"),
            Kind::Json => Some("Json"),
            _ => None,
        }
    }

    fn url_length(&self) -> u32 {
        let usual = if self.unique { UNIQUE_URL } else { 2048 };
        self.stored.length.unwrap_or(usual)
    }

    fn email_length(&self) -> u32 {
        self.stored.length.unwrap_or(EMAIL)
    }

    /// The `#[sea_orm(..)]` line of the field in the entity, when it needs one.
    pub fn column_attribute(&self) -> Option<std::string::String> {
        let column = match self.kind {
            Kind::Text => Some("column_type = \"Text\"".to_owned()),
            Kind::Email => Some(format!("column_type = \"String(StringLen::N({EMAIL}))\"")),
            Kind::Url => Some(format!(
                "column_type = \"String(StringLen::N({}))\"",
                self.url_length()
            )),
            // SQLite takes a precision of 16 at most.
            Kind::Decimal => Some("column_type = \"Decimal(Some((16, 4)))\"".to_owned()),
            _ => None,
        };
        let unique = self.unique.then(|| "unique".to_owned());
        let parts: Vec<_> = column.into_iter().chain(unique).collect();
        (!parts.is_empty()).then(|| format!("#[sea_orm({})]", parts.join(", ")))
    }

    /// The column in a migration, with the functions of `sea_orm_migration::schema`.
    pub fn migration_column(&self) -> std::string::String {
        let (function, length) = match self.kind {
            // The entity and the table agree without a length, which `.sync_schema(..)` gives
            // MySQL as 255 and PostgreSQL not at all.
            Kind::String => match self.stored.length {
                Some(length) => ("string_len", format!(", {length}")),
                None => ("string", Default::default()),
            },
            Kind::Email => ("string_len", format!(", {}", self.email_length())),
            Kind::Url => ("string_len", format!(", {}", self.url_length())),
            Kind::Text => ("text", std::string::String::new()),
            Kind::Int | Kind::Ref { big: false, .. } => ("integer", Default::default()),
            Kind::Bigint | Kind::Ref { big: true, .. } => ("big_integer", Default::default()),
            Kind::Float => ("double", Default::default()),
            Kind::Decimal => {
                let (precision, scale) = self.digits();
                ("decimal_len", format!(", {precision}, {scale}"))
            }
            Kind::Bool => ("boolean", Default::default()),
            Kind::Uuid => ("uuid", Default::default()),
            Kind::Datetime => ("timestamp_with_time_zone", Default::default()),
            Kind::Date => ("date", Default::default()),
            Kind::Json => ("json", Default::default()),
        };
        let column = self.table_column();
        let kind = match (self.optional, self.unique) {
            (false, false) => "",
            (false, true) => "_uniq",
            (true, _) => "_null",
        };
        let made = format!("{function}{kind}(\"{column}\"{length})");
        self.settled(made, self.optional && self.unique)
    }

    /// `made`, a column of a migration, with the unique key it still needs and its default.
    pub fn settled(&self, made: std::string::String, unique: bool) -> std::string::String {
        let key = if unique { ".unique_key()" } else { "" };
        let default = self
            .stored
            .default
            .as_ref()
            .map_or_else(Default::default, |value| format!(".default({value})"));
        if key.is_empty() && default.is_empty() {
            made
        } else {
            format!("{made}{key}{default}.take()")
        }
    }

    /// The `#[validate(..)]` line of the field in a request, when its type has a rule.
    pub fn validation(&self) -> Option<std::string::String> {
        let rules = match self.kind {
            Kind::String => format!("length(min = 1, max = {})", self.longest()),
            Kind::Text => format!("length(min = 1, max = {TEXT})"),
            Kind::Email => format!("email, length(max = {})", self.email_length()),
            Kind::Url => format!("url, length(max = {})", self.url_length()),
            _ => return None,
        };
        Some(format!("#[validate({rules})]"))
    }

    /// An expression for a request's value, without the `Some` of an optional field. Each `n`
    /// from 1 to 9 gives another value, `bool` apart. For a reference it is the id `n`.
    pub fn sample(&self, n: u32) -> std::string::String {
        match self.kind {
            // A column too short for the name gets the number alone.
            Kind::String if self.name.len() + 2 > self.longest() as usize => {
                format!("\"{n}\".to_owned()")
            }
            Kind::String | Kind::Text => format!("\"{} {n}\".to_owned()", self.name),
            Kind::Email => format!("\"user{n}@example.com\".to_owned()"),
            Kind::Url => format!("\"https://example.com/{n}\".to_owned()"),
            Kind::Int | Kind::Bigint | Kind::Ref { .. } => n.to_string(),
            Kind::Float => format!("{n}.5"),
            Kind::Decimal => {
                let value = match self.exact_digits() {
                    (0, _) => format!("0.{n}"),
                    (_, 0) => n.to_string(),
                    (_, 1) => format!("{n}.5"),
                    _ => format!("{n}.25"),
                };
                format!("\"{value}\".parse().unwrap()")
            }
            Kind::Bool => (n % 2 == 1).to_string(),
            Kind::Uuid => format!("\"00000000-0000-0000-0000-00000000000{n}\".parse().unwrap()"),
            Kind::Datetime => format!("\"2030-01-0{n}T03:04:05Z\".parse().unwrap()"),
            Kind::Date => format!("\"2030-01-0{n}\".parse().unwrap()"),
            Kind::Json => format!("hworks::serde_json::json!({{ \"n\": {n} }})"),
        }
    }

    /// An expression the validation rule refuses, for the types that have one.
    pub fn invalid_sample(&self) -> Option<std::string::String> {
        match self.kind {
            Kind::String | Kind::Text => Some("String::new()".to_owned()),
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
            assert_eq!(field.migration_column(), column, "{given}");
            assert_eq!(field.column_attribute().as_deref(), attribute, "{given}");
            assert_eq!(field.validation().as_deref(), rule, "{given}");
            assert_eq!(field.invalid_sample().is_some(), rule.is_some(), "{given}");
            assert_ne!(field.sample(1), field.sample(2), "{given}");
        }
    }

    #[test]
    fn what_a_hand_written_entity_says_is_carried_over() {
        let mut price = field("a:decimal?:unique");
        price.stored.digits = Some((10, 2));
        price.stored.default = Some("\"0\"".to_owned());
        price.stored.column = Some("Price".to_owned());
        assert_eq!(
            price.migration_column(),
            "decimal_len_null(\"Price\", 10, 2).unique_key().default(\"0\").take()"
        );
        assert_eq!(price.exact_digits(), (8, 2));
        price.stored.digits = Some((16, 4));
        assert_eq!(price.exact_digits(), (11, 4));

        let mut code = field("name:string");
        code.stored.length = Some(3);
        assert_eq!(code.migration_column(), "string_len(\"name\", 3)");
        assert_eq!(
            code.validation().unwrap(),
            "#[validate(length(min = 1, max = 3))]"
        );
        assert_eq!(code.sample(2), "\"2\".to_owned()");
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
            (&["body:text:unique"], "body"),
            (&["extra:json:unique"], "extra"),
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
