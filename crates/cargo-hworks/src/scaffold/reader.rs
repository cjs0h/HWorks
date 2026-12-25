//! What an entity's file says, for the generators that build on one that exists. It takes
//! what it reads or refuses it, naming the file and the line: nothing is guessed from a name or a
//! length, and nothing is dropped.

use std::collections::{BTreeMap, HashMap};

use heck::{
    ToKebabCase, ToLowerCamelCase, ToShoutySnakeCase, ToSnakeCase, ToTitleCase, ToUpperCamelCase,
};
use quote::ToTokens;
use syn::ext::IdentExt;
use syn::{
    Attribute, Expr, Fields, GenericArgument, ImplItem, ImplItemFn, Item, ItemImpl, ItemStruct,
    Lit, PathArguments, Type, UnOp, UseTree,
};

use super::changes::Changes;
use super::fields::{Field, Kind, Stored};
use super::{entity, manifest};

pub(super) struct Entity {
    pub module: String,
    pub table: String,
    pub big_id: bool,
    pub id_column: String,
    /// The columns of `created_at` and `updated_at`.
    pub stamps: [String; 2],
    /// Without `id`, and without the timestamps the entity keeps itself.
    pub fields: Vec<Field>,
    /// Columns a row may leave out, for a `before_save` of the developer's own to fill.
    pub server: Vec<Field>,
    /// Why endpoints cannot be generated, though the table can.
    pub hooked: Option<String>,
    /// Whether the entity sets `created_at` and `updated_at` when it is written.
    pub timestamps: bool,
    /// Fields a generator cannot make a value of, as they are not of the types of the table.
    pub unknown: Vec<Unknown>,
    /// Fields the model keeps out of what it serializes.
    pub hidden: Vec<String>,
    /// The line of the entity's file that each column is on, for messages.
    pub lines: BTreeMap<String, usize>,
}

pub(super) struct Unknown {
    pub name: String,
    /// Whether a row may leave it out.
    pub optional: bool,
    /// What its column is, known for a `DeriveValueType` newtype over a type of the table, and for
    /// `hworks::PasswordHash`.
    pub column: Option<Field>,
    /// What the column is called in the table.
    pub stored_as: String,
}

impl Entity {
    pub fn stamp_columns() -> [String; 2] {
        ["created_at".to_owned(), "updated_at".to_owned()]
    }

    /// Every field whose column is known, for the table.
    pub fn columns(&self) -> impl Iterator<Item = &Field> {
        let wrapped = self
            .unknown
            .iter()
            .filter_map(|field| field.column.as_ref());
        self.fields.iter().chain(wrapped).chain(&self.server)
    }
}

pub(super) fn file(module: &str) -> String {
    format!("src/entities/{module}.rs")
}

// The settings of `#[sea_orm(..)]` on a field of `Model` that are carried over, or say nothing
// of the table.
const CARRIED: &[&str] = &[
    "auto_increment",
    "column_name",
    "column_type",
    "default_value",
    "ignore",
    "indexed",
    "nullable",
    "primary_key",
    "unique",
    "unique_key",
];
// The same on a `belongs_to` relation.
const CARRIED_RELATION: &[&str] = &[
    "belongs_to",
    "from",
    "on_delete",
    "on_update",
    "relation_enum",
    "relation_reverse",
    "self_ref",
    "skip_fk",
    "to",
];

pub(super) fn read(changes: &Changes, module: &str) -> Result<Entity, String> {
    let path = file(module);
    let (_, parsed) = changes.parse(&path)?;
    let model = parsed
        .items
        .iter()
        .find_map(|item| match item {
            Item::Struct(model) if model.ident == "Model" => Some(model),
            _ => None,
        })
        .ok_or_else(|| format!("{path} has no `struct Model`"))?;
    let Fields::Named(named) = &model.fields else {
        return Err(format!("the `Model` of {path} has no named fields"));
    };
    let at = |line: usize, why: String| format!("{path}:{line}: {why}");
    let line = model.ident.span().start().line;
    let top = settings(&model.attrs);
    carried(
        &top,
        &["model_ex", "rename_all", "table_iden", "table_name"],
    )
    .map_err(|why| at(line, why))?;
    if model.attrs.iter().any(|a| conditional(a, "sea_orm")) {
        let why = "a `Model` that is there only under a `cfg` cannot be read";
        return Err(at(line, why.to_owned()));
    }
    if let Some(line) = old_relation(&parsed) {
        let why = "a relation of `enum Relation` or `impl RelationTrait` cannot be carried \
                   over: write it as a `BelongsTo` field of `Model`";
        return Err(at(line, why.to_owned()));
    }
    let case = text(&top, "rename_all");
    let relations = relations(model, module).map_err(|(line, why)| at(line, why))?;
    let hook = before_save(&parsed);
    let kept = hook.is_some_and(entity::stamps);
    let newtypes = newtypes(&parsed);
    let mut entity = Entity {
        module: module.to_owned(),
        table: text(&top, "table_name").unwrap_or_else(|| module.to_owned()),
        big_id: false,
        id_column: "id".to_owned(),
        stamps: Entity::stamp_columns(),
        fields: Vec::new(),
        server: Vec::new(),
        hooked: None,
        timestamps: false,
        unknown: Vec::new(),
        hidden: Vec::new(),
        lines: BTreeMap::new(),
    };
    plain_name(&entity.table).map_err(|why| at(line, why))?;
    let mut has_id = false;
    let mut stamps = 0;
    for field in &named.named {
        let Some(ident) = &field.ident else { continue };
        let name = ident.unraw().to_string();
        let line = ident.span().start().line;
        let refused = |why: String| at(line, format!("field `{name}`: {why}"));
        if field.attrs.iter().any(|a| conditional(a, "")) {
            let why = "a field that is there only under a `cfg` cannot be carried over";
            return Err(refused(why.to_owned()));
        }
        let set = settings(&field.attrs);
        if relation_type(&field.ty) || has(&set, "ignore") {
            continue;
        }
        if field.attrs.iter().any(|a| a.path().is_ident("serde")) {
            entity.hidden.push(name.clone());
        }
        carried(&set, CARRIED).map_err(refused)?;
        let (rust, optional) = plain_type(&field.ty);
        if has(&set, "nullable") && !optional {
            return Err(refused(
                "`nullable` needs an `Option` to be carried over".to_owned(),
            ));
        }
        let renamed =
            text(&set, "column_name").unwrap_or_else(|| column_of(&name, case.as_deref()));
        plain_name(&renamed).map_err(refused)?;
        entity.lines.insert(renamed.clone(), line);
        if has(&set, "primary_key") {
            if name != "id" || has_id || optional || !["i32", "i64"].contains(&rust.as_str()) {
                let why = "the primary key has to be one `id`, an i32 or an i64";
                return Err(at(line, why.to_owned()));
            }
            if set
                .iter()
                .any(|(key, value)| key == "auto_increment" && !is_true(value))
            {
                return Err(refused(
                    "an id that does not count itself cannot be carried over".to_owned(),
                ));
            }
            (has_id, entity.big_id, entity.id_column) = (true, rust == "i64", renamed);
            continue;
        }
        let stored_as = renamed.clone();
        let mut stored = Stored {
            column: (renamed != name).then(|| renamed.clone()),
            index: has(&set, "indexed"),
            unique_key: text(&set, "unique_key"),
            default: default(&set).map_err(refused)?,
            ..Stored::default()
        };
        let column_type = text(&set, "column_type").map(|given| given.replace(' ', ""));
        let string = "String".to_owned();
        let wrapped = newtypes
            .get(&rust)
            .or_else(|| is_password_hash(&field.ty).then_some(&string));
        let rust = wrapped.unwrap_or(&rust);
        let relation = relations.get(&name);
        let mut kind = match relation {
            Some(relation) => {
                let named = name.len() > 3 && name.ends_with("_id");
                if !named || !["i32", "i64"].contains(&rust.as_str()) {
                    let why = "the column of a relation has to be `<name>_id`, an i32 or an i64";
                    return Err(refused(why.to_owned()));
                }
                stored.skip_key = relation.skip_key;
                stored.on_delete.clone_from(&relation.on_delete);
                stored.on_update.clone_from(&relation.on_update);
                Some(Kind::Ref {
                    entity: relation.target.clone(),
                    big: rust == "i64",
                })
            }
            None => kind(changes, rust, column_type.as_deref(), &mut stored).map_err(refused)?,
        };
        // Only the marker says that a string is an email or a URL.
        if let Some(marked) = marker(&field.attrs) {
            if kind != Some(Kind::String) {
                let why = "an `hworks:` marker belongs to a `String` column";
                return Err(refused(why.to_owned()));
            }
            kind = Some(marked);
        }
        let unique = has(&set, "unique");
        let keyed = unique || stored.index || stored.unique_key.is_some();
        if matches!(kind, Some(Kind::Text | Kind::Json))
            && (keyed || stored.default.is_some())
            && manifest::uses_mysql(changes)?
        {
            let why = "MySQL takes no default and no key on a `Text` or `Json` column: make it a \
                       `String` with a length";
            return Err(refused(why.to_owned()));
        }
        let stamp = ["created_at", "updated_at"]
            .iter()
            .position(|stamp| *stamp == name);
        if let Some(number) = stamp.filter(|_| kept && rust == "DateTimeUtc" && !optional) {
            entity.stamps[number] = renamed;
            stamps += 1;
            continue;
        }
        // What a `before_save` of the developer's own fills, a request must not set. Whether it
        // does cannot be read, so a row has to be able to do without.
        let filled = stamp.is_some() && hook.is_some() && !kept;
        if filled && !optional && stored.default.is_none() {
            entity.hooked.get_or_insert_with(|| {
                refused(
                    "`before_save` is not the one `--timestamps` writes, so it cannot be told \
                     whether it sets this field: make it an `Option`, or write these endpoints \
                     by hand"
                        .to_owned(),
                )
            });
        }
        let column = kind.map(|kind| {
            // A reference gets its `_id` back from `Field::column`.
            let plain = match kind {
                Kind::Ref { .. } => name.trim_end_matches("_id"),
                _ => name.as_str(),
            };
            Field {
                stored,
                ..Field::new(plain, kind, optional, unique)
            }
        });
        match column {
            Some(column) if filled && (optional || column.stored.default.is_some()) => {
                entity.server.push(column);
            }
            Some(column) if wrapped.is_none() => entity.fields.push(column),
            column => entity.unknown.push(Unknown {
                name,
                stored_as,
                optional,
                column,
            }),
        }
    }
    if !has_id {
        return Err(at(line, "there is no primary key `id`".to_owned()));
    }
    if stamps != 0 && stamps != 2 {
        let why = "`before_save` sets the timestamps, but only one of `created_at` and \
                   `updated_at` is there";
        return Err(at(line, why.to_owned()));
    }
    entity.timestamps = stamps == 2;
    Ok(entity)
}

// The kind of a field of the type `rust`, `None` for a type the generators do not know. What
// its `column_type` says of a length or of digits goes into `stored`.
fn kind(
    changes: &Changes,
    rust: &str,
    column_type: Option<&str>,
    stored: &mut Stored,
) -> Result<Option<Kind>, String> {
    let cannot = |given: &str| {
        Err(format!(
            "`column_type = {given:?}` cannot be carried over for a `{rust}`"
        ))
    };
    let (kind, usual) = match rust {
        "String" => {
            let Some(given) = column_type else {
                return Ok(Some(Kind::String));
            };
            if given == "Text" {
                return Ok(Some(Kind::Text));
            }
            if given == "String(StringLen::None)" {
                return Ok(Some(Kind::String));
            }
            let length = given
                .strip_prefix("String(StringLen::N(")
                .and_then(|rest| rest.strip_suffix("))"))
                .and_then(|length| length.parse().ok())
                .filter(|&length| length > 0);
            let Some(length) = length else {
                return cannot(given);
            };
            stored.length = Some(length);
            return Ok(Some(Kind::String));
        }
        "Decimal" => {
            let digits = column_type
                .and_then(|given| given.strip_prefix("Decimal(Some(("))
                .and_then(|rest| rest.strip_suffix(")))"))
                .and_then(|digits| digits.split_once(','))
                .and_then(|(p, s)| Some((p.parse::<u32>().ok()?, s.parse::<u32>().ok()?)))
                // SQLite takes no more, and keeps 15 digits.
                .filter(|&(precision, scale)| {
                    precision > 0 && precision <= 16 && scale <= precision && scale <= 15
                });
            let Some(digits) = digits else {
                return Err("a `Decimal` needs its digits, at most 16: give it \
                     column_type = \"Decimal(Some((16, 4)))\""
                    .to_owned());
            };
            stored.digits = Some(digits);
            return Ok(Some(Kind::Decimal));
        }
        "DateTimeUtc" => {
            let exact = column_type == Some("custom(\"datetime(6)\")");
            if !exact && manifest::uses_mysql(changes)? {
                return Err(
                    "on MySQL a date and time without it drops fractions and ends in 2038: give it \
                     column_type = \"custom(\\\"datetime(6)\\\")\""
                        .to_owned(),
                );
            }
            if exact {
                return Ok(Some(Kind::Datetime));
            }
            (Kind::Datetime, "TimestampWithTimeZone")
        }
        "i32" => (Kind::Int, "Integer"),
        "i64" => (Kind::Bigint, "BigInteger"),
        "f64" => (Kind::Float, "Double"),
        "bool" => (Kind::Bool, "Boolean"),
        "Uuid" => (Kind::Uuid, "Uuid"),
        "Date" => (Kind::Date, "Date"),
        "Json" => (Kind::Json, "Json"),
        _ => return Ok(None),
    };
    match column_type {
        Some(given) if given != usual => cannot(given),
        _ => Ok(Some(kind)),
    }
}

// The name of the column of a field without `column_name`, as `DeriveEntityModel` gives it.
fn column_of(field: &str, rename_all: Option<&str>) -> String {
    let variant = field.to_upper_camel_case();
    match rename_all {
        Some("camel_case" | "PascalCase") => variant.to_upper_camel_case(),
        Some("camelCase" | "mixed_case") => variant.to_lower_camel_case(),
        Some("snake_case" | "snek_case") => variant.to_snake_case(),
        Some("kebab_case" | "kebab-case") => variant.to_kebab_case(),
        Some("SCREAMING-KEBAB-CASE") => variant.to_kebab_case().to_uppercase(),
        Some("shouty_snake_case" | "shouty_snek_case" | "SCREAMING_SNAKE_CASE") => {
            variant.to_shouty_snake_case()
        }
        Some("title_case") => variant.to_title_case(),
        Some("lowercase") => variant.to_lowercase(),
        Some("UPPERCASE") => variant.to_uppercase(),
        // What sea_orm takes for no other word does not compile.
        _ => field.to_snake_case(),
    }
}

fn carried(settings: &[Setting], known: &[&str]) -> Result<(), String> {
    match settings
        .iter()
        .find(|(key, _)| !known.contains(&key.as_str()))
    {
        Some((key, _)) => Err(format!("`{key}` cannot be carried over")),
        None => Ok(()),
    }
}

// `default_value` as code, when it is a literal.
fn default(settings: &[Setting]) -> Result<Option<String>, String> {
    let Some((_, value)) = settings.iter().find(|(key, _)| key == "default_value") else {
        return Ok(None);
    };
    let literal = match value {
        Some(Expr::Lit(_)) => true,
        Some(Expr::Unary(negated)) => {
            matches!(negated.op, UnOp::Neg(_)) && matches!(*negated.expr, Expr::Lit(_))
        }
        _ => false,
    };
    match value {
        Some(value) if literal => Ok(Some(value.to_token_stream().to_string())),
        _ => Err("`default_value` that is not a literal cannot be carried over".to_owned()),
    }
}

// A table or a column becomes part of generated code and of file names.
fn plain_name(name: &str) -> Result<(), String> {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '_';
    if !name.is_empty() && name.len() <= 64 && name.chars().all(plain) {
        return Ok(());
    }
    Err(format!(
        "the name {name:?} in the database cannot be carried over: give ASCII letters, digits \
         and `_`, at most 64"
    ))
}

// The line of a relation the old way: a `belongs_to` of `enum Relation`, or a `RelationTrait`
// written by hand, which can say anything. An enum without variants says nothing.
fn old_relation(file: &syn::File) -> Option<usize> {
    let mut empty = false;
    for item in &file.items {
        if let Item::Enum(relation) = item
            && relation.ident == "Relation"
        {
            let keyed = |v: &&syn::Variant| has(&settings(&v.attrs), "belongs_to");
            if let Some(variant) = relation.variants.iter().find(keyed) {
                return Some(variant.ident.span().start().line);
            }
            empty = relation.variants.is_empty();
        }
    }
    file.items
        .iter()
        .find_map(|item| match item {
            Item::Impl(written) if implements(written, "RelationTrait") => {
                Some(written.impl_token.span.start().line)
            }
            _ => None,
        })
        .filter(|_| !empty)
}

fn implements(block: &ItemImpl, name: &str) -> bool {
    block
        .trait_
        .as_ref()
        .is_some_and(|(path, _)| path.segments.last().is_some_and(|last| last.ident == name))
}

// Whether an attribute is there only under a condition: a `cfg`, or a `cfg_attr` that names
// `what`.
fn conditional(attr: &Attribute, what: &str) -> bool {
    attr.path().is_ident("cfg")
        || attr.path().is_ident("cfg_attr") && attr.to_token_stream().to_string().contains(what)
}

// The kind the generator's marker on a field says it has: `/// hworks:email`.
fn marker(attrs: &[Attribute]) -> Option<Kind> {
    attrs.iter().find_map(|attr| {
        let syn::Meta::NameValue(doc) = &attr.meta else {
            return None;
        };
        let Expr::Lit(literal) = &doc.value else {
            return None;
        };
        let Lit::Str(text) = &literal.lit else {
            return None;
        };
        match text.value().trim() {
            _ if !doc.path.is_ident("doc") => None,
            entity::EMAIL_MARKER => Some(Kind::Email),
            entity::URL_MARKER => Some(Kind::Url),
            _ => None,
        }
    })
}

// The `struct Name(Type);` newtypes of the file that sea_orm stores as their type, by name, and
// the names it imports `hworks::PasswordHash` under.
fn newtypes(file: &syn::File) -> HashMap<String, String> {
    let derived = |attr: &Attribute| {
        let mut found = false;
        if attr.path().is_ident("derive") {
            // A list this cannot read derives nothing that matters here.
            let _ = attr.parse_nested_meta(|meta| {
                let last = meta.path.segments.last();
                found |= last.is_some_and(|last| last.ident == "DeriveValueType");
                Ok(())
            });
        }
        found
    };
    let imported = file.items.iter().flat_map(|item| match item {
        Item::Use(import) => password_hashes(&import.tree),
        _ => Vec::new(),
    });
    file.items
        .iter()
        .filter_map(|item| {
            let Item::Struct(newtype) = item else {
                return None;
            };
            let Fields::Unnamed(fields) = &newtype.fields else {
                return None;
            };
            if fields.unnamed.len() != 1 || !newtype.attrs.iter().any(derived) {
                return None;
            }
            let (inner, optional) = plain_type(&fields.unnamed.first()?.ty);
            (!optional).then(|| (newtype.ident.to_string(), inner))
        })
        .chain(imported.map(|name| (name, "String".to_owned())))
        .collect()
}

// The names `use hworks::..` gives to `PasswordHash`.
fn password_hashes(import: &UseTree) -> Vec<String> {
    let UseTree::Path(path) = import else {
        return Vec::new();
    };
    if path.ident != "hworks" {
        return Vec::new();
    }
    let items = match path.tree.as_ref() {
        UseTree::Group(group) => group.items.iter().collect(),
        one => vec![one],
    };
    items
        .into_iter()
        .filter_map(|item| match item {
            UseTree::Name(used) if used.ident == "PasswordHash" => Some(used.ident.to_string()),
            UseTree::Rename(used) if used.ident == "PasswordHash" => Some(used.rename.to_string()),
            _ => None,
        })
        .collect()
}

// Written out, as `hworks::PasswordHash` or in an `Option`.
fn is_password_hash(ty: &Type) -> bool {
    match parts(ty) {
        Some((name, Some(inner))) if name == "Option" => is_password_hash(inner),
        _ => matches!(ty, Type::Path(written) if written
            .path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .eq(["hworks", "PasswordHash"])),
    }
}

// A setting of `#[sea_orm(..)]`: its key, and its value when it has one.
type Setting = (String, Option<Expr>);

fn settings(attrs: &[Attribute]) -> Vec<Setting> {
    let mut found = Vec::new();
    for attr in attrs.iter().filter(|a| a.path().is_ident("sea_orm")) {
        // What follows something this cannot read is lost, which no attribute of sea_orm does.
        let _ = attr.parse_nested_meta(|meta| {
            let key = meta.path.get_ident().map(ToString::to_string);
            let value = if meta.input.peek(syn::Token![=]) {
                Some(meta.value()?.parse()?)
            } else if meta.input.peek(syn::token::Paren) {
                meta.parse_nested_meta(|_| Ok(()))?;
                None
            } else {
                None
            };
            found.extend(key.map(|key| (key, value)));
            Ok(())
        });
    }
    found
}

fn has(settings: &[Setting], key: &str) -> bool {
    settings.iter().any(|(name, _)| name == key)
}

// The value of `key` when it is a string.
fn text(settings: &[Setting], key: &str) -> Option<String> {
    let (_, value) = settings.iter().find(|(name, _)| name == key)?;
    match value {
        Some(Expr::Lit(literal)) => match &literal.lit {
            Lit::Str(text) => Some(text.value()),
            _ => None,
        },
        _ => None,
    }
}

// Whether a setting that stands alone, or says `true`.
fn is_true(value: &Option<Expr>) -> bool {
    match value {
        None => true,
        Some(value) => value.to_token_stream().to_string() == "true",
    }
}

// The last segment of a type's path, and the first of its type arguments.
fn parts(ty: &Type) -> Option<(String, Option<&Type>)> {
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

fn plain_type(ty: &Type) -> (String, bool) {
    match parts(ty) {
        Some((name, Some(inner))) if name == "Option" => match parts(inner) {
            Some((inner, None)) => (inner, true),
            _ => (String::new(), true),
        },
        Some((name, None)) => (name, false),
        _ => (String::new(), false),
    }
}

fn relation_type(ty: &Type) -> bool {
    parts(ty).is_some_and(|(name, _)| ["BelongsTo", "HasOne", "HasMany"].contains(&name.as_str()))
}

struct Relation {
    target: String,
    skip_key: bool,
    on_delete: Option<String>,
    on_update: Option<String>,
}

// The column of each `belongs_to` relation, and what it says; or the line that cannot be read.
fn relations(
    model: &ItemStruct,
    module: &str,
) -> Result<HashMap<String, Relation>, (usize, String)> {
    let mut relations = HashMap::new();
    let Fields::Named(named) = &model.fields else {
        return Ok(relations);
    };
    let names: Vec<String> = named
        .named
        .iter()
        .filter(|field| !relation_type(&field.ty))
        .filter_map(|field| field.ident.as_ref())
        .map(|name| name.unraw().to_string())
        .collect();
    for field in &named.named {
        let Some(ident) = &field.ident else { continue };
        let set = settings(&field.attrs);
        let belongs = parts(&field.ty).is_some_and(|(name, _)| name == "BelongsTo");
        if !has(&set, "belongs_to") && !belongs {
            continue;
        }
        let line = ident.span().start().line;
        let why = |why: String| (line, format!("relation `{ident}`: {why}"));
        let cannot = |what: &str| why(format!("{what} cannot be carried over"));
        if !has(&set, "belongs_to") || field.attrs.iter().any(|a| conditional(a, "")) {
            return Err(cannot("a relation without `belongs_to`, or under a `cfg`,"));
        }
        carried(&set, CARRIED_RELATION).map_err(why)?;
        let from = text(&set, "from")
            .filter(|from| !from.contains([',', '(']))
            .ok_or_else(|| cannot("a `from` that is not one column"))?;
        // By the name of the field, or by its variant of `Column`.
        let from = names
            .iter()
            .find(|name| **name == from || name.to_upper_camel_case() == from)
            .ok_or_else(|| why(format!("`from = \"{from}\"` names no field of `Model`")))?;
        if !matches!(text(&set, "to").as_deref(), Some("id" | "Id")) {
            return Err(cannot("a `to` that is not `id`"));
        }
        let action = |key: &str| match text(&set, key) {
            Some(action)
                if ["Cascade", "NoAction", "Restrict", "SetDefault", "SetNull"]
                    .contains(&action.as_str()) =>
            {
                Ok(Some(action))
            }
            _ if has(&set, key) => Err(cannot(&format!("this `{key}`"))),
            _ => Ok(None),
        };
        let target = target(&field.ty, module).ok_or_else(|| cannot("its type"))?;
        let relation = Relation {
            target,
            skip_key: has(&set, "skip_fk"),
            on_delete: action("on_delete")?,
            on_update: action("on_update")?,
        };
        if relations.insert(from.clone(), relation).is_some() {
            return Err(cannot("a second relation from one column"));
        }
    }
    Ok(relations)
}

// The module of the entity of a `BelongsTo<..>`.
fn target(ty: &Type, module: &str) -> Option<String> {
    let (_, mut target) = parts(ty)?;
    if let Some((name, Some(inner))) = parts(target?)
        && name == "Option"
    {
        target = Some(inner);
    }
    let Type::Path(path) = target? else {
        return None;
    };
    let mut segments = path.path.segments.iter().rev().map(|s| s.ident.to_string());
    if segments.next()? != "Entity" {
        return None;
    }
    // `Entity` alone is the entity itself.
    Some(segments.next().unwrap_or_else(|| module.to_owned()))
}

// The `before_save` of the entity, when it has one.
fn before_save(file: &syn::File) -> Option<&ImplItemFn> {
    file.items.iter().find_map(|item| match item {
        Item::Impl(behavior) if implements(behavior, "ActiveModelBehavior") => {
            behavior.items.iter().find_map(|item| match item {
                ImplItem::Fn(function) if function.sig.ident == "before_save" => Some(function),
                _ => None,
            })
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::scaffold::changes::tests::scratch;

    #[test]
    fn a_newtype_is_read_as_the_column_it_is() {
        let folder = scratch("newtype");
        fs::create_dir_all(folder.join("src/entities")).unwrap();
        let entity = "#[derive(Clone, DeriveValueType)]\npub struct Code(pub String);\n\
                      #[derive(sea_orm::DeriveValueType)]\nstruct Count(i64);\n\
                      #[derive(Clone)]\npub struct Plain(pub String);\n\
                      #[derive(DeriveValueType)]\npub struct Odd(Vec<u8>);\n\
                      pub struct Model {\n    #[sea_orm(primary_key)]\n    pub id: i32,\n    \
                      #[sea_orm(column_type = \"Text\", unique)]\n    pub code: Option<Code>,\n    \
                      pub count: Count,\n    pub plain: Plain,\n    pub odd: Odd,\n}\n";
        fs::write(folder.join(file("item")), entity).unwrap();
        fs::write(folder.join("Cargo.toml"), HWORKS).unwrap();

        let entity = read(&Changes::start(&folder), "item").unwrap();

        assert!(entity.fields.is_empty());
        let columns: Vec<String> = entity.columns().map(Field::migration_column).collect();
        assert_eq!(
            columns,
            [
                "text_null(\"code\").unique_key().take()",
                "big_integer(\"count\")"
            ]
        );
        let names: Vec<&str> = entity.unknown.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["code", "count", "plain", "odd"]);
        fs::remove_dir_all(folder).unwrap();
    }

    const HWORKS: &str = "[package]\nname = \"p\"\n\n[dependencies]\nhworks = \"0.1\"\n";

    #[test]
    fn the_password_hash_of_hworks_is_a_column_of_text() {
        for (import, written) in [
            ("use hworks::PasswordHash;\n", "PasswordHash"),
            ("use ::hworks::{PasswordHash, Principal};\n", "PasswordHash"),
            ("use hworks::PasswordHash as Hash;\n", "Hash"),
            ("", "hworks::PasswordHash"),
            ("", "::hworks::PasswordHash"),
        ] {
            let fields = format!("pub password_hash: Option<{written}>,\n");
            let body = format!("{import}{}", model("", &fields));

            let read = entity(&body, false).unwrap();

            let columns: Vec<String> = read.columns().map(Field::migration_column).collect();
            assert_eq!(columns, ["string_null(\"password_hash\")"], "{written}");
            // No generator can make a value of one.
            assert!(read.fields.is_empty(), "{written}");
        }
        // The name alone says nothing.
        for import in ["", "use other::PasswordHash;\n"] {
            let body = format!(
                "{import}{}",
                model("", "pub password_hash: PasswordHash,\n")
            );
            let read = entity(&body, false).unwrap();
            assert_eq!(read.columns().count(), 0, "{import}");
        }
    }

    fn entity(body: &str, mysql: bool) -> Result<Entity, String> {
        let folder = scratch("reader");
        fs::create_dir_all(folder.join("src/entities")).unwrap();
        let manifest = if mysql {
            HWORKS.replace("\"0.1\"", "{ version = \"0.1\", features = [\"mysql\"] }")
        } else {
            HWORKS.to_owned()
        };
        fs::write(folder.join("Cargo.toml"), manifest).unwrap();
        fs::write(folder.join(file("item")), body).unwrap();
        let read = read(&Changes::start(&folder), "item");
        fs::remove_dir_all(folder).unwrap();
        read
    }

    fn model(attributes: &str, fields: &str) -> String {
        format!(
            "{attributes}\npub struct Model {{\n#[sea_orm(primary_key)]\npub id: i32,\n{fields}}}\n"
        )
    }

    #[test]
    fn what_a_hand_written_entity_says_of_its_columns_is_read() {
        let body = model(
            "#[sea_orm(table_name = \"items\", rename_all = \"camelCase\")]",
            "pub home_url: String,\npub contact_email: String,\n\
             #[sea_orm(column_name = \"Code\", column_type = \"String(StringLen::N(12))\", \
             unique_key = \"k\", default_value = \"a\")]\npub code: String,\n\
             #[sea_orm(column_type = \"Decimal(Some((10, 2)))\", unique_key = \"k\", \
             default_value = -1)]\npub paid_up: Decimal,\n#[sea_orm(indexed)]\npub size: i32,\n\
             pub owner_id: i32,\n#[sea_orm(belongs_to, from = \"owner_id\", to = \"id\", \
             on_delete = \"Cascade\")]\npub owner: BelongsTo<super::user::Entity>,\n",
        );

        let entity = entity(&body, false).unwrap();

        assert_eq!(entity.table, "items");
        let columns: Vec<String> = entity.columns().map(Field::migration_column).collect();
        assert_eq!(
            columns,
            [
                // Nothing is made of a name.
                "string(\"homeUrl\")",
                "string(\"contactEmail\")",
                "string_len(\"Code\", 12).default(\"a\").take()",
                "decimal_len(\"paidUp\", 10, 2).default(- 1).take()",
                "integer(\"size\")",
                "integer(\"ownerId\")",
            ]
        );
        assert_eq!(entity.fields[0].longest(), 255);
        assert_eq!(entity.fields[2].stored.unique_key.as_deref(), Some("k"));
        assert_eq!(entity.fields[3].stored.unique_key.as_deref(), Some("k"));
        assert!(entity.fields[4].stored.index);
        assert_eq!(
            entity.fields[5].stored.on_delete.as_deref(),
            Some("Cascade")
        );
    }

    #[test]
    fn what_cannot_be_carried_over_is_named() {
        let plain = "#[sea_orm(table_name = \"item\")]";
        for (field, mysql, names) in [
            (
                "#[sea_orm(comment = \"x\")]\npub a: i32,\n",
                false,
                "comment",
            ),
            (
                "#[sea_orm(default_expr = \"x\")]\npub a: i32,\n",
                false,
                "default_expr",
            ),
            (
                "#[sea_orm(enum_name = \"B\")]\npub a: i32,\n",
                false,
                "enum_name",
            ),
            (
                "#[sea_orm(default_value = X)]\npub a: i32,\n",
                false,
                "default_value",
            ),
            ("#[sea_orm(nullable)]\npub a: i32,\n", false, "nullable"),
            (
                "#[sea_orm(column_name = \"a b\")]\npub a: i32,\n",
                false,
                "\"a b\"",
            ),
            (
                "#[sea_orm(column_type = \"TinyInteger\")]\npub a: i32,\n",
                false,
                "TinyInteger",
            ),
            ("pub a: Decimal,\n", false, "Decimal(Some((16, 4)))"),
            (
                "#[sea_orm(column_type = \"Decimal(Some((30, 10)))\")]\npub a: Decimal,\n",
                false,
                "16",
            ),
            ("pub a: DateTimeUtc,\n", true, "datetime(6)"),
            (
                "pub a_id: i32,\n#[sea_orm(belongs_to, from = \"a_id\", to = \"code\")]\n\
                 pub a: BelongsTo<super::user::Entity>,\n",
                false,
                "`to`",
            ),
        ] {
            let error = entity(&model(plain, field), mysql).err().unwrap();
            assert!(error.contains(names), "{field}: {error}");
            assert!(error.contains("src/entities/item.rs"), "{error}");
        }
        for (attributes, more, names) in [
            (
                "#[sea_orm(table_name = \"item\", schema_name = \"x\")]",
                "",
                "schema_name",
            ),
            (
                plain,
                "enum Relation {\n#[sea_orm(belongs_to = \"x\")]\nA,\n}\n",
                "BelongsTo",
            ),
        ] {
            let body = model(attributes, "pub a: i32,\n") + more;
            let error = entity(&body, false).err().unwrap();
            assert!(error.contains(names), "{error}");
        }
        assert!(entity(&model(plain, "pub a: DateTimeUtc,\n"), false).is_ok());
    }

    const PLAIN: &str = "#[sea_orm(table_name = \"item\")]";

    #[test]
    fn only_the_generators_before_save_keeps_the_timestamps() {
        let stamps = "pub created_at: DateTimeUtc,\npub updated_at: DateTimeUtc,\n";
        let behavior = |body: &str| {
            format!(
                "#[async_trait::async_trait]\nimpl ActiveModelBehavior for ActiveModel {{\n\
                 async fn before_save<C>(mut self, _: &C, insert: bool) -> Result<Self, DbErr>\n\
                 where\nC: sea_orm::ConnectionTrait,\n{{\n{body}\nOk(self)\n}}\n}}\n"
            )
        };
        let ours = behavior(
            "// When.\nlet now = ChronoUtc::now();\nif insert {\n\
             self.created_at = sea_orm::Set(now);\n}\nself.updated_at = sea_orm::Set(now);",
        );
        let read = entity(&(model(PLAIN, stamps) + &ours), false).unwrap();
        assert!(read.timestamps && read.fields.is_empty() && read.hooked.is_none());

        // Another one may set nothing: required stamps it is not known to set stop the
        // endpoints, not the table.
        let own = behavior("let _ = insert;");
        let read = entity(&(model(PLAIN, stamps) + &own), false).unwrap();
        assert!(!read.timestamps);
        assert_eq!(read.columns().count(), 2);
        let why = read.hooked.unwrap();
        assert!(
            why.starts_with("src/entities/item.rs:5: field `created_at`"),
            "{why}"
        );

        // Ones a row can do without are left to it: shown, and no request sets them.
        let spare = "pub created_at: Option<DateTimeUtc>,\n\
                     pub updated_at: Option<DateTimeUtc>,\n";
        let read = entity(&(model(PLAIN, spare) + &own), false).unwrap();
        assert!(!read.timestamps && read.fields.is_empty() && read.hooked.is_none());
        assert_eq!(read.server.len(), 2);
        // Without a `before_save` they are fields like any other.
        let empty = "impl ActiveModelBehavior for ActiveModel {}\n";
        let read = entity(&(model(PLAIN, spare) + empty), false).unwrap();
        assert_eq!(read.fields.len(), 2);
    }

    #[test]
    fn a_type_is_read_from_a_marker_and_never_from_a_length() {
        let sized = |name: &str, length: u32| {
            format!(
                "#[sea_orm(column_type = \"String(StringLen::N({length}))\")]\npub {name}: String,\n"
            )
        };
        let fields = [sized("a", 254), sized("b", 768), sized("c", 2048)].concat()
            + "/// hworks:email\n"
            + &sized("d", 100)
            + "/// hworks:url\n"
            + &sized("e", 300);

        let read = entity(&model(PLAIN, &fields), false).unwrap();

        let kinds: Vec<Kind> = read.fields.iter().map(|field| field.kind.clone()).collect();
        assert_eq!(
            kinds,
            [
                Kind::String,
                Kind::String,
                Kind::String,
                Kind::Email,
                Kind::Url
            ]
        );
        let columns: Vec<String> = read.columns().map(Field::migration_column).collect();
        assert_eq!(
            columns,
            [
                "string_len(\"a\", 254)",
                "string_len(\"b\", 768)",
                "string_len(\"c\", 2048)",
                "string_len(\"d\", 100)",
                "string_len(\"e\", 300)",
            ]
        );
        let rules: Vec<String> = read.fields.iter().filter_map(Field::validation).collect();
        assert_eq!(
            rules[2..],
            [
                "#[validate(length(min = 1, max = 2048))]",
                "#[validate(email, length(max = 100))]",
                "#[validate(url, length(max = 300))]",
            ]
        );
    }

    #[test]
    fn a_relation_keeps_its_key_or_is_refused_with_its_line() {
        let related = |from: &str, to: &str| {
            format!(
                "pub user_id: i32,\n#[sea_orm(belongs_to, from = \"{from}\", to = \"{to}\")]\n\
                 pub user: BelongsTo<super::user::Entity>,\n"
            )
        };
        for (from, to) in [("user_id", "id"), ("UserId", "Id")] {
            let read = entity(&model(PLAIN, &related(from, to)), false).unwrap();
            assert_eq!(read.fields[0].column(), "user_id", "{from}");
            assert!(matches!(read.fields[0].kind, Kind::Ref { .. }), "{from}");
        }
        let error = entity(&model(PLAIN, &related("Owner", "id")), false)
            .err()
            .unwrap();
        assert!(
            error.starts_with("src/entities/item.rs:7: relation `user`"),
            "{error}"
        );

        let written = model(PLAIN, "pub user_id: i32,\n")
            + "pub enum Relation {\nUser,\n}\nimpl RelationTrait for Relation {\n}\n";
        let error = entity(&written, false).err().unwrap();
        assert!(
            error.contains("item.rs:10:") && error.contains("RelationTrait"),
            "{error}"
        );
        let empty = model(PLAIN, "pub user_id: i32,\n")
            + "pub enum Relation {}\nimpl RelationTrait for Relation {\n}\n";
        assert!(entity(&empty, false).is_ok());
    }

    #[test]
    fn what_hangs_on_a_cfg_or_mysql_refuses_is_refused_with_its_line() {
        for (field, mysql, names) in [
            ("#[cfg(feature = \"x\")]\npub a: i32,\n", false, "`cfg`"),
            (
                "#[cfg_attr(test, sea_orm(column_name = \"b\"))]\npub a: i32,\n",
                false,
                "`cfg`",
            ),
            (
                "#[sea_orm(column_type = \"Text\", default_value = \"x\")]\npub a: String,\n",
                true,
                "`String` with a length",
            ),
            (
                "#[sea_orm(column_type = \"Text\", unique)]\npub a: Option<String>,\n",
                true,
                "`String` with a length",
            ),
        ] {
            let error = entity(&model(PLAIN, field), mysql).err().unwrap();
            assert!(error.contains(names), "{error}");
            assert!(
                error.starts_with("src/entities/item.rs:6: field `a`"),
                "{error}"
            );
            if mysql {
                assert!(entity(&model(PLAIN, field), false).is_ok(), "{field}");
            }
        }
    }
}
