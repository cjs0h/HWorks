//! What the type of a field says of its column. A type that the project defines is looked up
//! where its name leads: through `use`, modules and re-exports.

use quote::ToTokens;
use syn::ext::IdentExt;
use syn::{
    Attribute, Expr, Fields, GenericArgument, Item, ItemEnum, ItemStruct, Lit, PathArguments, Type,
    UseTree, Visibility,
};

use super::changes::Changes;
use super::columns::squeezed;
use super::fields::{Kind, Own, Values};

/// The type of a field, without an `Option` around it.
pub(super) struct Described {
    pub kind: Kind,
    pub own: Option<Own>,
    /// The column sea_orm gives the type, when that can be told.
    pub column: Option<String>,
    /// Whether it is one of the hashes of hworks, which no response may hold.
    pub hash: bool,
}

// Types of hworks whose column is one of text.
const HASHES: [&str; 2] = ["PasswordHash", "TokenHash"];

// How many names and newtypes are followed for one type.
const DEPTH: u32 = 12;

// The names that `hworks::sea_orm::entity::prelude` gives to types no short name stands for.
const PRELUDE: [&str; 14] = [
    "BigDecimal",
    "ChronoDateTimeLocal",
    "ChronoDateTimeWithTimeZone",
    "ChronoUnixTimestamp",
    "ChronoUnixTimestampMillis",
    "DateTimeLocal",
    "DateTimeWithTimeZone",
    "TextUuid",
    "TimeDate",
    "TimeDateTime",
    "TimeDateTimeWithTimeZone",
    "TimeTime",
    "TimeUnixTimestamp",
    "TimeUnixTimestampMillis",
];

pub(super) fn describe(changes: &Changes, file: &str, ty: &Type) -> Result<Described, String> {
    of_type(changes, file, ty, DEPTH)
}

/// The last segment of a type's path, and the first of its type arguments.
pub(super) fn parts(ty: &Type) -> Option<(String, Option<&Type>)> {
    let Type::Path(path) = ty else { return None };
    let last = path.path.segments.last()?;
    let argument = match &last.arguments {
        PathArguments::AngleBracketed(given) => given.args.iter().find_map(|a| match a {
            GenericArgument::Type(ty) => Some(ty),
            _ => None,
        }),
        _ => None,
    };
    Some((last.ident.to_string(), argument))
}

fn unknown(rust: String) -> Described {
    Described {
        kind: Kind::Other(rust),
        own: None,
        column: None,
        hash: false,
    }
}

fn of_type(changes: &Changes, file: &str, ty: &Type, depth: u32) -> Result<Described, String> {
    let written = || squeezed(&ty.to_token_stream().to_string());
    let Type::Path(path) = ty else {
        return Ok(unknown(written()));
    };
    if let Some((name, Some(inner))) = parts(ty) {
        if name == "DateTime" {
            let zone = parts(inner).map(|(zone, _)| zone).unwrap_or_default();
            let name = match zone.as_str() {
                "Utc" => "DateTimeUtc",
                "FixedOffset" => "DateTimeWithTimeZone",
                "Local" => "DateTimeLocal",
                _ => return Ok(unknown(written())),
            };
            return Ok(known(name).unwrap_or_else(|| unknown(written())));
        }
        if name != "Vec" {
            return Ok(unknown(written()));
        }
        if parts(inner).is_some_and(|(item, _)| item == "u8") {
            return Ok(plain(Kind::Bytes));
        }
        let inner = of_type(changes, file, inner, depth)?;
        let column = inner
            .column
            .map(|item| format!("Array(RcOrArc::new(ColumnType::{item}))"));
        // A `Vec` of a type that has no short name is one no value is made of.
        let kind = match (inner.own, inner.kind) {
            (Some(own), _) => Kind::Other(format!("Vec<{}>", own.path)),
            (None, Kind::Other(rust)) => Kind::Other(format!("Vec<{rust}>")),
            (None, kind) => Kind::Array(Box::new(kind)),
        };
        return Ok(Described {
            kind,
            own: None,
            column,
            hash: false,
        });
    }
    let mut names: Vec<String> = path
        .path
        .segments
        .iter()
        .map(|segment| segment.ident.unraw().to_string())
        .collect();
    if path.path.leading_colon.is_none() {
        match find(changes, &module_of(changes, file), &names, depth)? {
            Leads::Own { module, item } => return of_item(changes, &module, &item, depth),
            Leads::Out(found) => names = found,
            Leads::Nowhere => {}
        }
    }
    Ok(of_a_crate(&names))
}

// A type that the project does not define.
fn of_a_crate(names: &[String]) -> Described {
    let name = names.last().map_or("", String::as_str);
    let first = names.first().map_or("", String::as_str);
    if first == "hworks" && names.len() == 2 && HASHES.contains(&name) {
        return Described {
            column: Kind::String.default_column(),
            hash: true,
            ..unknown(names.join("::"))
        };
    }
    // Names that say something only with their crate.
    let name = match name {
        "Value" if names.iter().any(|name| name == "serde_json") => "Json",
        "Vector" if names.iter().any(|name| name == "pgvector") => "PgVector",
        "Value" | "Vector" => "",
        name => name,
    };
    // The names of chrono are those of the `time` crate too.
    let name = match (names.iter().any(|name| name == "time"), name) {
        (true, "Date") => "TimeDate",
        (true, "Time") => "TimeTime",
        (_, name) => name,
    };
    let Some(mut found) = known(name) else {
        return unknown(names.join("::"));
    };
    if let Kind::Other(rust) = &mut found.kind
        && names.len() > 1
    {
        *rust = names.join("::");
    }
    found
}

fn plain(kind: Kind) -> Described {
    Described {
        column: kind.default_column(),
        kind,
        own: None,
        hash: false,
    }
}

// The types sea_orm stores, by the names its prelude and their crates give them.
fn known(name: &str) -> Option<Described> {
    let kind = match name {
        "String" => Kind::String,
        "i16" => Kind::Smallint,
        "i32" => Kind::Int,
        "i64" => Kind::Bigint,
        "f32" => Kind::Real,
        "f64" => Kind::Float,
        "bool" => Kind::Bool,
        "Decimal" => Kind::Decimal,
        "Uuid" => Kind::Uuid,
        "ChronoDateTimeUtc" | "DateTimeUtc" => Kind::Datetime,
        "ChronoDateTime" | "DateTime" | "NaiveDateTime" => Kind::Timestamp,
        "ChronoDate" | "Date" | "NaiveDate" => Kind::Date,
        "ChronoTime" | "NaiveTime" | "Time" => Kind::Time,
        "Json" | "JsonValue" => Kind::Json,
        "IpNetwork" => Kind::Inet,
        "MacAddress" => Kind::Macaddr,
        "PgVector" => Kind::Vector,
        _ => {
            let column = match name {
                "i8" => "TinyInteger",
                "u8" => "TinyUnsigned",
                "u16" => "SmallUnsigned",
                "u32" => "Unsigned",
                "u64" => "BigUnsigned",
                "BigDecimal" => "Decimal(None)",
                "TextUuid" => "String(StringLen::None)",
                "ChronoDateTimeLocal"
                | "ChronoDateTimeWithTimeZone"
                | "DateTimeLocal"
                | "DateTimeWithTimeZone"
                | "OffsetDateTime"
                | "TimeDateTimeWithTimeZone" => "TimestampWithTimeZone",
                "PrimitiveDateTime" | "TimeDateTime" => "DateTime",
                "TimeDate" => "Date",
                "TimeTime" => "Time",
                "ChronoUnixTimestamp"
                | "ChronoUnixTimestampMillis"
                | "TimeUnixTimestamp"
                | "TimeUnixTimestampMillis" => "BigInteger",
                _ => return None,
            };
            let rust = match PRELUDE.contains(&name) {
                true => format!("hworks::sea_orm::entity::prelude::{name}"),
                false => name.to_owned(),
            };
            return Some(Described {
                column: Some(column.to_owned()),
                ..unknown(rust)
            });
        }
    };
    Some(plain(kind))
}

fn of_item(
    changes: &Changes,
    module: &[String],
    item: &Item,
    depth: u32,
) -> Result<Described, String> {
    let (ident, attrs) = match item {
        Item::Enum(found) => (&found.ident, &found.attrs),
        Item::Struct(found) => (&found.ident, &found.attrs),
        _ => return Ok(unknown(String::new())),
    };
    let mut path = vec!["crate".to_owned()];
    path.extend_from_slice(module);
    path.push(ident.to_string());
    let path = path.join("::");
    let own = |values: Values| Own {
        path: path.clone(),
        values,
        ready: ready(attrs),
    };
    let none = Described {
        own: Some(own(Values::Unknown)),
        ..unknown(path.clone())
    };
    let given = || text(attrs, "column_type").map(|given| squeezed(&given));
    if derives(attrs, "FromJsonQueryResult") {
        return Ok(Described {
            column: Some("Json".to_owned()),
            ..none
        });
    }
    match item {
        Item::Enum(found) if derives(attrs, "DeriveActiveEnum") => {
            let variants = found.variants.iter();
            let values = variants
                .map(|variant| format!("{path}::{}", variant.ident))
                .collect();
            Ok(Described {
                own: Some(own(Values::OneOf(values))),
                column: enum_column(found),
                ..none
            })
        }
        Item::Struct(_) if !derives(attrs, "DeriveValueType") => Ok(none),
        Item::Struct(_) if text(attrs, "value_type").is_some() => Ok(Described {
            kind: Kind::String,
            column: given().or_else(|| Kind::String.default_column()),
            ..none
        }),
        Item::Struct(newtype) => match wrapped(newtype) {
            Some(field) if depth > 0 => {
                let file = file_of(changes, module)?.unwrap_or_default();
                let inner = of_type(changes, &file, &field.ty, depth - 1)?;
                // A newtype of a newtype would need both around the value.
                let open = !matches!(field.vis, Visibility::Inherited) && inner.own.is_none();
                let values = if open {
                    Values::Around
                } else {
                    Values::Unknown
                };
                Ok(Described {
                    kind: inner.kind,
                    own: Some(own(values)),
                    column: given().or(inner.column),
                    hash: inner.hash,
                })
            }
            _ => Ok(none),
        },
        _ => Ok(none),
    }
}

fn wrapped(newtype: &ItemStruct) -> Option<&syn::Field> {
    match &newtype.fields {
        Fields::Unnamed(fields) if fields.unnamed.len() == 1 => fields.unnamed.first(),
        _ => None,
    }
}

// The column of an enum, from its `db_type`. A native one names each of its values.
fn enum_column(found: &ItemEnum) -> Option<String> {
    let given = squeezed(&text(&found.attrs, "db_type")?);
    if given != "Enum" {
        return Some(given);
    }
    let name = text(&found.attrs, "enum_name").unwrap_or_else(|| found.ident.to_string());
    let values = found
        .variants
        .iter()
        .map(|variant| text(&variant.attrs, "string_value").map(|value| format!("{value:?}")));
    let values: Option<Vec<String>> = values.collect();
    Some(format!("Enum({name:?},[{}])", values?.join(",")))
}

// Whether a type can be part of a request and of a response.
fn ready(attrs: &[Attribute]) -> bool {
    let dto = attrs.iter().any(|attr| {
        let last = attr.path().segments.last();
        last.is_some_and(|last| last.ident == "dto")
    });
    dto || ["Deserialize", "JsonSchema", "Serialize"]
        .iter()
        .all(|name| derives(attrs, name))
}

fn derives(attrs: &[Attribute], name: &str) -> bool {
    let mut found = false;
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("derive")) {
        // A list this cannot read derives nothing that matters here.
        let _ = attr.parse_nested_meta(|meta| {
            let last = meta.path.segments.last();
            found |= last.is_some_and(|last| last.ident == name);
            Ok(())
        });
    }
    found
}

// The text of a setting of `#[sea_orm(..)]`.
fn text(attrs: &[Attribute], key: &str) -> Option<String> {
    let mut found = None;
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("sea_orm")) {
        let _ = attr.parse_nested_meta(|meta| {
            if meta.input.peek(syn::Token![=]) {
                let value: Expr = meta.value()?.parse()?;
                if meta.path.is_ident(key)
                    && let Expr::Lit(literal) = value
                    && let Lit::Str(text) = literal.lit
                {
                    found = Some(text.value());
                }
            }
            Ok(())
        });
    }
    found
}

enum Leads {
    /// To an item of this module of the project.
    Own {
        module: Vec<String>,
        item: Box<Item>,
    },
    /// To a name of another crate.
    Out(Vec<String>),
    /// Nowhere that can be seen, as the names of a glob import of another crate do.
    Nowhere,
}

// Where `names`, a path written in `module`, leads.
fn find(
    changes: &Changes,
    module: &[String],
    names: &[String],
    depth: u32,
) -> Result<Leads, String> {
    let Some((first, rest)) = names.split_first() else {
        return Ok(Leads::Nowhere);
    };
    if depth == 0 {
        return Ok(Leads::Nowhere);
    }
    match first.as_str() {
        "crate" => return find(changes, &[], rest, depth - 1),
        "self" => return find(changes, module, rest, depth - 1),
        "super" => {
            let above = module.split_last().map_or(module, |(_, above)| above);
            return find(changes, above, rest, depth - 1);
        }
        _ => {}
    }
    if !rest.is_empty() {
        let mut inside = module.to_vec();
        inside.push(first.clone());
        if file_of(changes, &inside)?.is_some() {
            return find(changes, &inside, rest, depth - 1);
        }
    }
    let Some(file) = file_of(changes, module)? else {
        return Ok(Leads::Nowhere);
    };
    let (_, parsed) = changes.parse(&file)?;
    if rest.is_empty() {
        let defined = parsed.items.iter().find(|item| match item {
            Item::Enum(found) => found.ident == first,
            Item::Struct(found) => found.ident == first,
            _ => false,
        });
        if let Some(item) = defined {
            return Ok(Leads::Own {
                module: module.to_vec(),
                item: Box::new(item.clone()),
            });
        }
    }
    let mut imports = Vec::new();
    for item in &parsed.items {
        if let Item::Use(import) = item {
            leaves(&import.tree, &mut Vec::new(), &mut imports);
        }
    }
    if let Some(import) = imports.iter().find(|import| import.name == *first) {
        // `use uuid;` names a crate, not a path to follow.
        if import.path.len() > 1 {
            let mut path = import.path.clone();
            path.extend_from_slice(rest);
            return Ok(match find(changes, module, &path, depth - 1)? {
                Leads::Nowhere if !of_the_project(&path) => Leads::Out(path),
                found => found,
            });
        }
    }
    for glob in imports.iter().filter(|import| import.name == "*") {
        let mut path = glob.path.clone();
        path.extend_from_slice(names);
        if of_the_project(&path)
            && let found @ Leads::Own { .. } = find(changes, module, &path, depth - 1)?
        {
            return Ok(found);
        }
    }
    Ok(match rest {
        [] => Leads::Nowhere,
        _ => Leads::Out(names.to_vec()),
    })
}

fn of_the_project(path: &[String]) -> bool {
    path.first()
        .is_some_and(|first| ["crate", "self", "super"].contains(&first.as_str()))
}

struct Import {
    name: String,
    path: Vec<String>,
}

// Each name a `use` brings, `*` for all of a module.
fn leaves(tree: &UseTree, trail: &mut Vec<String>, found: &mut Vec<Import>) {
    let mut add = |name: String, last: Option<String>| {
        let mut path = trail.clone();
        path.extend(last);
        found.push(Import { name, path });
    };
    match tree {
        UseTree::Name(used) => {
            let name = used.ident.unraw().to_string();
            match name.as_str() {
                "self" => add(trail.last().cloned().unwrap_or_default(), None),
                _ => add(name.clone(), Some(name.clone())),
            }
        }
        UseTree::Rename(used) => {
            let name = used.ident.unraw().to_string();
            let last = (name != "self").then_some(name);
            add(used.rename.unraw().to_string(), last);
        }
        UseTree::Glob(_) => add("*".to_owned(), None),
        UseTree::Path(path) => {
            trail.push(path.ident.unraw().to_string());
            leaves(&path.tree, trail, found);
            trail.pop();
        }
        UseTree::Group(group) => {
            for tree in &group.items {
                leaves(tree, trail, found);
            }
        }
    }
}

// `src/entities/login.rs` is `entities::login`; the crate root is no name at all.
fn module_of(changes: &Changes, file: &str) -> Vec<String> {
    if file == changes.project.root {
        return Vec::new();
    }
    let path = file.strip_prefix("src/").unwrap_or(file);
    let path = path.strip_suffix(".rs").unwrap_or(path);
    let path = path.strip_suffix("/mod").unwrap_or(path);
    path.split('/').map(str::to_owned).collect()
}

fn file_of(changes: &Changes, module: &[String]) -> Result<Option<String>, String> {
    if module.is_empty() {
        return Ok(Some(changes.project.root.to_owned()));
    }
    let path = format!("src/{}", module.join("/"));
    for file in [format!("{path}.rs"), format!("{path}/mod.rs")] {
        if changes.exists(&file)? {
            return Ok(Some(file));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::scaffold::changes::tests::scratch;

    const LANGUAGE: &str = "#[dto]\n#[derive(Clone, EnumIter, DeriveActiveEnum)]\n\
         #[sea_orm(rs_type = \"String\", db_type = \"String(StringLen::N(2))\")]\n\
         pub enum Language {\n#[sea_orm(string_value = \"ar\")]\nAr,\n\
         #[sea_orm(string_value = \"en\")]\nEn,\n}\n";

    fn described(files: &[(&str, &str)], ty: &str) -> Described {
        let folder = scratch("types");
        for (file, text) in files {
            let path = folder.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let ty = syn::parse_str(ty).unwrap();
        let found = describe(&Changes::start(&folder), "src/entities/login.rs", &ty);
        fs::remove_dir_all(folder).unwrap();
        found.unwrap()
    }

    #[test]
    fn a_type_of_the_project_is_found_however_it_is_named() {
        for (import, ty) in [
            ("use crate::language::Language;", "Language"),
            ("use crate::{language::Language};", "Option<Language>"),
            ("use crate::language::Language as Spoken;", "Spoken"),
            ("use crate::language;", "language::Language"),
            ("use crate::language::*;", "Language"),
            // Through a re-export of another module.
            ("use crate::types::Language;", "Language"),
            ("", "crate::language::Language"),
            ("", "super::super::language::Language"),
        ] {
            let files = [
                ("src/main.rs", "mod language;\nmod types;\n"),
                ("src/language.rs", LANGUAGE),
                ("src/types/mod.rs", "pub use crate::language::Language;\n"),
                ("src/entities/login.rs", import),
            ];
            let ty = ty.trim_start_matches("Option<").trim_end_matches('>');

            let found = described(&files, ty);

            assert_eq!(
                found.column.as_deref(),
                Some("String(StringLen::N(2))"),
                "{import} {ty}"
            );
            let own = found.own.unwrap();
            assert_eq!(own.path, "crate::language::Language", "{import} {ty}");
            assert!(own.ready);
            let values = ["Ar", "En"].map(|value| format!("crate::language::Language::{value}"));
            assert_eq!(own.values, Values::OneOf(values.to_vec()));
        }
    }

    #[test]
    fn a_name_that_leads_nowhere_or_in_a_circle_is_not_known() {
        for (import, ty) in [
            ("", "Language"),
            ("use other::Language;", "Language"),
            ("use crate::missing::Language;", "Language"),
            // Two modules that only point to each other.
            ("use crate::a::Language;", "Language"),
        ] {
            let files = [
                ("src/main.rs", "mod a;\nmod b;\n"),
                ("src/a.rs", "pub use crate::b::Language;\n"),
                ("src/b.rs", "pub use crate::a::Language;\n"),
                ("src/entities/login.rs", import),
            ];
            let found = described(&files, ty);
            assert!(found.column.is_none() && found.own.is_none(), "{import}");
        }
    }

    #[test]
    fn each_type_sea_orm_stores_has_its_column() {
        for (import, ty, wanted) in [
            ("", "u64", Some("BigUnsigned")),
            ("", "Vec<u8>", Some("VarBinary(StringLen::None)")),
            (
                "",
                "Vec<String>",
                Some("Array(RcOrArc::new(ColumnType::String(StringLen::None)))"),
            ),
            (
                "",
                "Vec<Uuid>",
                Some("Array(RcOrArc::new(ColumnType::Uuid))"),
            ),
            ("", "DateTime", Some("DateTime")),
            ("", "chrono::DateTime<Utc>", Some("TimestampWithTimeZone")),
            ("use hworks::chrono::NaiveTime;", "NaiveTime", Some("Time")),
            ("use hworks::time::Time;", "Time", Some("Time")),
            ("", "serde_json::Value", Some("Json")),
            ("", "Value", None),
            ("", "u128", None),
            ("", "HashMap<String, String>", None),
        ] {
            let files = [("src/main.rs", ""), ("src/entities/login.rs", import)];
            let found = described(&files, ty);
            assert_eq!(found.column.as_deref(), wanted, "{ty}");
        }
        // The same name in two crates is two types.
        for (import, wanted) in [
            ("", Kind::Time),
            (
                "use hworks::time::Time;",
                Kind::Other("hworks::time::Time".to_owned()),
            ),
        ] {
            let files = [("src/main.rs", ""), ("src/entities/login.rs", import)];
            assert_eq!(described(&files, "Time").kind, wanted, "{import}");
        }
    }

    #[test]
    fn what_a_type_of_the_project_says_of_its_column_is_read() {
        let file = "use hworks::PasswordHash;\n\
             #[derive(DeriveValueType)]\npub struct LoginId(pub Uuid);\n\
             #[derive(DeriveValueType)]\n#[sea_orm(column_type = \"Text\")]\nstruct Note(String);\n\
             #[derive(DeriveValueType)]\n#[sea_orm(value_type = \"String\")]\npub struct Tag { a: i32 }\n\
             #[derive(Serialize, Deserialize, FromJsonQueryResult)]\npub struct Options { a: i32 }\n\
             #[derive(DeriveActiveEnum)]\n#[sea_orm(rs_type = \"i32\", db_type = \"Integer\")]\n\
             pub enum Level { Low = 1 }\n\
             #[derive(DeriveActiveEnum)]\n#[sea_orm(rs_type = \"String\", db_type = \"Enum\", \
             enum_name = \"mood\")]\npub enum Mood {\n#[sea_orm(string_value = \"sad\")]\nSad,\n}\n\
             pub struct Plain(pub String);\n";
        for (ty, kind, column, values) in [
            ("LoginId", Kind::Uuid, Some("Uuid"), Values::Around),
            // A field that nobody else sees cannot be written.
            ("Note", Kind::String, Some("Text"), Values::Unknown),
            (
                "Tag",
                Kind::String,
                Some("String(StringLen::None)"),
                Values::Unknown,
            ),
            (
                "Options",
                Kind::Other("crate::entities::login::Options".to_owned()),
                Some("Json"),
                Values::Unknown,
            ),
            (
                "Level",
                Kind::Other("crate::entities::login::Level".to_owned()),
                Some("Integer"),
                Values::OneOf(vec!["crate::entities::login::Level::Low".to_owned()]),
            ),
            (
                "Mood",
                Kind::Other("crate::entities::login::Mood".to_owned()),
                Some("Enum(\"mood\",[\"sad\"])"),
                Values::OneOf(vec!["crate::entities::login::Mood::Sad".to_owned()]),
            ),
            (
                "Plain",
                Kind::Other("crate::entities::login::Plain".to_owned()),
                None,
                Values::Unknown,
            ),
        ] {
            let files = [("src/main.rs", ""), ("src/entities/login.rs", file)];
            let found = described(&files, ty);
            assert_eq!(found.kind, kind, "{ty}");
            assert_eq!(found.column.as_deref(), column, "{ty}");
            assert_eq!(found.own.unwrap().values, values, "{ty}");
        }
    }

    #[test]
    fn the_hashes_of_hworks_are_columns_of_text() {
        for (import, ty) in [
            ("use hworks::PasswordHash;", "PasswordHash"),
            ("use ::hworks::{PasswordHash, Principal};", "PasswordHash"),
            ("use hworks::PasswordHash as Hash;", "Hash"),
            ("", "hworks::PasswordHash"),
            ("", "::hworks::PasswordHash"),
            ("use hworks::{RandomToken, TokenHash};", "TokenHash"),
            ("", "hworks::TokenHash"),
        ] {
            let files = [("src/main.rs", ""), ("src/entities/login.rs", import)];
            let found = described(&files, ty);
            assert!(found.hash, "{import} {ty}");
            assert_eq!(found.column.as_deref(), Some("String(StringLen::None)"));
        }
        // The name alone says nothing.
        for import in ["", "use other::PasswordHash;"] {
            let files = [("src/main.rs", ""), ("src/entities/login.rs", import)];
            let found = described(&files, "PasswordHash");
            assert!(!found.hash && found.column.is_none(), "{import}");
        }
    }
}
