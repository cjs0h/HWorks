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
    Attribute, Expr, Fields, ImplItem, ImplItemFn, Item, ItemImpl, ItemStruct, Lit, Type, UnOp,
};

use super::changes::Changes;
use super::columns::{self, Engine, Use, between, squeezed};
use super::fields::{Field, Kind, Reference, Stored};
use super::types::{self, parts};
use super::{entity, manifest};

pub(super) struct Entity {
    pub module: String,
    pub table: String,
    /// The columns of the primary key.
    pub key: Vec<Field>,
    pub maker: Maker,
    /// The columns of `created_at` and `updated_at`.
    pub stamps: [String; 2],
    /// Without the primary key, and without the timestamps the entity keeps itself.
    pub fields: Vec<Field>,
    /// Columns a row may leave out, for a `before_save` of the developer's own to fill.
    pub server: Vec<Field>,
    /// Why endpoints cannot be generated, though the table can.
    pub hooked: Option<String>,
    /// Whether the entity sets `created_at` and `updated_at` when it is written.
    pub timestamps: bool,
    /// Fields that are not for every caller: the model keeps them out of what it serializes, or
    /// they hold a hash.
    pub hidden: Vec<String>,
    /// The line of the entity's file that each column is on, for messages.
    pub lines: BTreeMap<String, usize>,
}

/// Who gives a new row its primary key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Maker {
    Database,
    /// The `before_save` that `--id uuid` writes.
    Entity,
    Caller,
}

impl Entity {
    /// A new one, of the module's name.
    pub fn new(module: &str, key: Field, maker: Maker) -> Self {
        Self {
            module: module.to_owned(),
            table: module.to_owned(),
            key: vec![key],
            maker,
            stamps: ["created_at".to_owned(), "updated_at".to_owned()],
            fields: Vec::new(),
            server: Vec::new(),
            hooked: None,
            timestamps: false,
            hidden: Vec::new(),
            lines: BTreeMap::new(),
        }
    }

    /// Every field but the timestamps the entity keeps itself.
    pub fn columns(&self) -> impl Iterator<Item = &Field> {
        self.key.iter().chain(&self.fields).chain(&self.server)
    }

    /// The primary key, when it is one column.
    pub fn id(&self) -> Option<&Field> {
        match self.key.as_slice() {
            [id] => Some(id),
            _ => None,
        }
    }

    /// The place of a column in the entity's file.
    pub fn place(&self, column: &str) -> String {
        let id = self.key.first().map(Field::table_column);
        let line = self
            .lines
            .get(column)
            .or_else(|| self.lines.get(&id.unwrap_or_default()));
        format!("{}:{}", file(&self.module), line.copied().unwrap_or(1))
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
    "comment",
    "default_expr",
    "default_value",
    "enum_name",
    "extra",
    "ignore",
    "indexed",
    "nullable",
    "primary_key",
    "renamed_from",
    "save_as",
    "select_as",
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
    let does = hook.map(entity::hook);
    let kept = does.flatten().is_some_and(|does| does.stamps);
    // One of the developer's own, which may set anything.
    let own_hook = does == Some(None);
    let mysql = manifest::uses_mysql(changes)?;
    let engines = manifest::engines(changes)?;
    let on_sqlite = engines.contains(&Engine::Sqlite);
    let mut entity = Entity {
        table: text(&top, "table_name").unwrap_or_else(|| module.to_owned()),
        key: Vec::new(),
        ..Entity::new(
            module,
            Field::new("id", Kind::Int, false, false),
            Maker::Caller,
        )
    };
    plain_name(&entity.table).map_err(|why| at(line, why))?;
    let mut counted = false;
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
        let (ty, optional) = required(&field.ty);
        if has(&set, "nullable") && !optional {
            return Err(refused(
                "`nullable` needs an `Option` to be carried over".to_owned(),
            ));
        }
        let variant = text(&set, "enum_name");
        let named_by = variant.as_ref().filter(|_| case.is_none()).unwrap_or(&name);
        let renamed =
            text(&set, "column_name").unwrap_or_else(|| column_of(named_by, case.as_deref()));
        plain_name(&renamed).map_err(refused)?;
        entity.lines.insert(renamed.clone(), line);

        let described = types::describe(changes, &path, ty)?;
        if described.hash {
            entity.hidden.push(name.clone());
        }
        let given = text(&set, "column_type").map(|given| squeezed(&given));
        if let Some(column) = described.column.as_deref().filter(|_| given.is_none())
            && mysql
        {
            exact_on_mysql(column).map_err(refused)?;
        }
        let stored = Stored {
            column: (renamed != name).then(|| renamed.clone()),
            variant,
            index: has(&set, "indexed"),
            unique_key: text(&set, "unique_key"),
            default: default(&set).map_err(refused)?,
            comment: literal(&set, "comment"),
            extra: literal(&set, "extra"),
            ..Stored::default()
        };
        let is_stamp = described.kind == Kind::Datetime && described.own.is_none() && !optional;
        let mut value = Field {
            own: described.own,
            ..Field::new(&name, described.kind, false, false)
        };
        // Only the marker says that a string is an email or a URL.
        if let Some(marked) = marker(&field.attrs) {
            let text = given.as_deref() == Some("Text");
            if value.kind != Kind::String || value.own.is_some() || text {
                let why = "an `hworks:` marker belongs to a `String` column";
                return Err(refused(why.to_owned()));
            }
            value.kind = marked;
        }
        settle(&mut value, given.or(described.column), mysql);
        let mut column = match relations.get(&name) {
            None => value,
            Some(relation) => {
                let plain = name.strip_suffix("_id").filter(|plain| !plain.is_empty());
                let mut column = Field::new(plain.unwrap_or(&name), Kind::Int, false, false);
                column.stored.skip_key = relation.skip_key;
                column.stored.on_delete.clone_from(&relation.on_delete);
                column.stored.on_update.clone_from(&relation.on_update);
                column.kind = Kind::Ref(Box::new(Reference {
                    entity: relation.target.clone(),
                    column: name.clone(),
                    to: relation.to.clone(),
                    id: value,
                }));
                column
            }
        };
        (column.optional, column.unique) = (optional, has(&set, "unique"));
        column.stored = Stored {
            column_type: column.stored.column_type,
            length: column.stored.length,
            digits: column.stored.digits,
            on_sqlite,
            skip_key: column.stored.skip_key,
            on_delete: column.stored.on_delete,
            on_update: column.stored.on_update,
            ..stored
        };

        let is_key = has(&set, "primary_key");
        let counts = match set.iter().find(|(key, _)| key == "auto_increment") {
            Some((_, value)) => is_true(value),
            // As `DeriveEntityModel` has it.
            None => !["String", "Uuid"]
                .iter()
                .any(|kind| parts(ty).is_some_and(|(name, _)| name.ends_with(kind))),
        };
        if let Some(column_type) = column.column_type(mysql) {
            let used = Use {
                keyed: is_key || column.is_keyed() || column.stored.index,
                default: column.stored.default.is_some(),
                counted: is_key && counts,
            };
            for &engine in &engines {
                if let Some(why) = columns::refused(engine, &column_type, used) {
                    return Err(refused(why));
                }
            }
        }
        if is_key {
            if optional {
                return Err(refused("a primary key cannot be an `Option`".to_owned()));
            }
            counted = counts;
            entity.key.push(column);
            continue;
        }
        let stamp = ["created_at", "updated_at"]
            .iter()
            .position(|stamp| *stamp == name);
        if let Some(number) = stamp.filter(|_| kept && is_stamp) {
            entity.stamps[number] = renamed;
            stamps += 1;
            continue;
        }
        // What a `before_save` of the developer's own fills, a request must not set. Whether it
        // does cannot be read, so a row has to be able to do without.
        if stamp.is_none() || !own_hook {
            entity.fields.push(column);
        } else if optional || column.stored.default.is_some() {
            entity.server.push(column);
        } else {
            entity.hooked.get_or_insert_with(|| {
                refused(
                    "`before_save` is not the one `--timestamps` writes, so it cannot be told \
                     whether it sets this field: make it an `Option`, or write these endpoints \
                     by hand"
                        .to_owned(),
                )
            });
            entity.fields.push(column);
        }
    }
    if entity.key.is_empty() {
        return Err(at(
            line,
            "no field of `Model` is the `primary_key`".to_owned(),
        ));
    }
    if stamps != 0 && stamps != 2 {
        let why = "`before_save` sets the timestamps, but only one of `created_at` and \
                   `updated_at` is there";
        return Err(at(line, why.to_owned()));
    }
    entity.timestamps = stamps == 2;
    // Of several columns the database counts none.
    entity.maker = match does.flatten() {
        _ if entity.key.len() == 1 && counted => Maker::Database,
        Some(does) if does.id => Maker::Entity,
        _ => Maker::Caller,
    };
    Ok(entity)
}

// MySQL would keep less of some types than they hold, without a word, so there the entity has to
// say which column it wants.
fn exact_on_mysql(column: &str) -> Result<(), String> {
    let (what, column) = match column {
        "Decimal(None)" => (
            "a decimal without its digits drops what follows the point",
            "Decimal(Some((16, 4)))",
        ),
        "TimestampWithTimeZone" => (
            "a date and time without it drops fractions and ends in 2038",
            "custom(\\\"datetime(6)\\\")",
        ),
        "DateTime" => (
            "a date and time without it drops fractions",
            "custom(\\\"datetime(6)\\\")",
        ),
        "Time" => (
            "a time without it drops fractions",
            "custom(\\\"time(6)\\\")",
        ),
        _ => return Ok(()),
    };
    Err(format!(
        "on MySQL {what}: give it column_type = \"{column}\""
    ))
}

// Gives a field its column: the kind where it says more than the type of Rust, with the length
// or the digits, and the column itself where it is not the usual one of the kind.
fn settle(field: &mut Field, column: Option<String>, mysql: bool) {
    let Some(column) = column else { return };
    let length = between(&column, "String(StringLen::N(", "))");
    match &field.kind {
        Kind::String if column == "Text" => field.kind = Kind::Text,
        Kind::Json if column == "JsonBinary" => field.kind = Kind::Jsonb,
        Kind::String | Kind::Email | Kind::Url => {
            field.stored.length = length.and_then(|length| length.parse().ok());
        }
        Kind::Decimal => {
            field.stored.digits = between(&column, "Decimal(Some((", ")))")
                .and_then(|digits| digits.split_once(','))
                .and_then(|(all, after)| Some((all.parse().ok()?, after.parse().ok()?)));
        }
        _ => {}
    }
    let usual = field.column_type(mysql).map(|usual| squeezed(&usual));
    if usual.as_ref() != Some(&column) {
        field.stored.column_type = Some(column);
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

// `default_value` as code, when it is a literal, or the expression of `default_expr`.
fn default(settings: &[Setting]) -> Result<Option<String>, String> {
    if let Some(expression) = text(settings, "default_expr") {
        return Ok(Some(expression));
    }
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

// The text of a setting as the entity writes it, quotes and all.
fn literal(settings: &[Setting], key: &str) -> Option<String> {
    let (_, value) = settings.iter().find(|(name, _)| name == key)?;
    Some(value.as_ref()?.to_token_stream().to_string())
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

// The type without an `Option` around it, and whether there is one.
fn required(ty: &Type) -> (&Type, bool) {
    match parts(ty) {
        Some((name, Some(inner))) if name == "Option" => (inner, true),
        _ => (ty, false),
    }
}

fn relation_type(ty: &Type) -> bool {
    parts(ty).is_some_and(|(name, _)| ["BelongsTo", "HasOne", "HasMany"].contains(&name.as_str()))
}

struct Relation {
    target: String,
    // The field it points to.
    to: String,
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
        let to = text(&set, "to")
            .filter(|to| !to.contains([',', '(']))
            .ok_or_else(|| cannot("a `to` that is not one column"))?;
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
            to: to.to_snake_case(),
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

        assert_eq!(
            made(&entity),
            [
                "text_null(\"code\").unique_key().take()",
                "big_integer(\"count\")",
                // Its column is not to be told, and the others do not stop at that.
                "",
                "ColumnDef::new_with_type(\"odd\", ColumnType::VarBinary(StringLen::None))\
                 .not_null()",
            ]
        );
        assert_eq!(entity.place("plain"), "src/entities/item.rs:15");
        fs::remove_dir_all(folder).unwrap();
    }

    // The columns of a migration, without the primary key.
    fn made(entity: &Entity) -> Vec<String> {
        let fields = entity.fields.iter().chain(&entity.server);
        fields
            .map(|field| field.migration_column(false).unwrap_or_default())
            .collect()
    }

    const HWORKS: &str = "[package]\nname = \"p\"\n\n[dependencies]\nhworks = \"0.1\"\n";

    #[test]
    fn a_hash_of_hworks_is_a_column_no_caller_sees() {
        let body = "use hworks::PasswordHash;\n".to_owned()
            + &model("", "pub password_hash: Option<PasswordHash>,\n");
        let read = entity(&body, false).unwrap();
        assert_eq!(made(&read), ["string_null(\"password_hash\")"]);
        assert_eq!(read.hidden, ["password_hash"]);
    }

    #[test]
    fn the_primary_key_is_whatever_the_entity_says() {
        let hook = "#[async_trait::async_trait]\nimpl ActiveModelBehavior for ActiveModel {\n\
                    async fn before_save<C>(mut self, _: &C, insert: bool) -> \
                    Result<Self, DbErr>\nwhere\nC: sea_orm::ConnectionTrait,\n{\n\
                    if insert && self.id.is_not_set() {\n\
                    self.id = sea_orm::Set(Uuid::new_v4());\n}\nOk(self)\n}\n}\n";
        for (key, more, kinds, maker) in [
            (
                "#[sea_orm(primary_key)]\npub id: i64,\n",
                "",
                &[Kind::Bigint][..],
                Maker::Database,
            ),
            (
                "#[sea_orm(primary_key, auto_increment = false)]\npub id: i32,\n",
                "",
                &[Kind::Int],
                Maker::Caller,
            ),
            (
                "#[sea_orm(primary_key)]\npub id: Uuid,\n",
                "",
                &[Kind::Uuid],
                Maker::Caller,
            ),
            (
                "#[sea_orm(primary_key, auto_increment = false)]\npub id: Uuid,\n",
                hook,
                &[Kind::Uuid],
                Maker::Entity,
            ),
            (
                "#[sea_orm(primary_key)]\npub code: String,\n",
                "",
                &[Kind::String],
                Maker::Caller,
            ),
            // The database counts none of several.
            (
                "#[sea_orm(primary_key)]\npub a: i32,\n#[sea_orm(primary_key)]\npub b: Date,\n",
                "",
                &[Kind::Int, Kind::Date],
                Maker::Caller,
            ),
        ] {
            let body = format!("{PLAIN}\npub struct Model {{\n{key}pub size: i32,\n}}\n{more}");
            let read = entity(&body, false).unwrap();
            let found: Vec<Kind> = read.key.iter().map(|field| field.kind.clone()).collect();
            assert_eq!(found, kinds, "{key}");
            assert_eq!(read.maker, maker, "{key}");
            assert_eq!(read.fields.len(), 1, "{key}");
        }
        let none = format!("{PLAIN}\npub struct Model {{\npub size: i32,\n}}\n");
        assert!(
            entity(&none, false)
                .err()
                .unwrap()
                .contains("`primary_key`")
        );
    }

    #[test]
    fn a_column_is_what_the_entity_writes_and_not_only_what_a_command_would_write() {
        let fields = "#[sea_orm(column_type = \"TinyInteger\")]\npub a: i32,\n\
                      #[sea_orm(column_type = \"custom(\\\"citext\\\")\", unique)]\npub b: String,\n\
                      #[sea_orm(column_type = \"Decimal(Some((30, 10)))\")]\npub c: Decimal,\n\
                      pub d: Decimal,\npub e: u64,\npub f: Vec<u8>,\n\
                      #[sea_orm(column_type = \"JsonBinary\")]\npub g: Json,\n\
                      #[sea_orm(default_expr = \"Expr::current_timestamp()\")]\npub h: DateTimeUtc,\n\
                      #[sea_orm(comment = \"what it is\", extra = \"CHECK (i > 0)\")]\npub i: i32,\n\
                      #[sea_orm(enum_name = \"Second\")]\npub j: i32,\n";

        let read = entity(&model(PLAIN, fields), false).unwrap();

        assert_eq!(
            made(&read),
            [
                "tiny_integer(\"a\")",
                "custom(\"b\", \"citext\").unique_key().take()",
                "decimal_len(\"c\", 30, 10)",
                "decimal(\"d\")",
                "big_unsigned(\"e\")",
                "ColumnDef::new_with_type(\"f\", ColumnType::VarBinary(StringLen::None)).not_null()",
                "json_binary(\"g\")",
                "timestamp_with_time_zone(\"h\").default(Expr::current_timestamp()).take()",
                "integer(\"i\").comment(\"what it is\").extra(\"CHECK (i > 0)\").take()",
                "integer(\"second\")",
            ]
        );
        assert_eq!(read.fields[9].variant(), "Second");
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
        assert_eq!(
            made(&entity),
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
            ("pub a: Decimal,\n", true, "Decimal(Some((16, 4)))"),
            ("pub a: DateTimeUtc,\n", true, "datetime(6)"),
            ("pub a: DateTime,\n", true, "datetime(6)"),
            ("pub a: Option<Time>,\n", true, "time(6)"),
            ("pub a: BigDecimal,\n", true, "Decimal(Some((16, 4)))"),
            ("pub a: TimeDateTime,\n", true, "datetime(6)"),
            ("pub a: Vec<i32>,\n", true, "`Array`"),
            (
                "pub a_id: i32,\n#[sea_orm(belongs_to, from = \"a_id\", to = \"(a, b)\")]\n\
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
        // Said, it is what the developer wants.
        for column in ["DateTime", "custom(\\\"datetime(3)\\\")"] {
            let field = format!("#[sea_orm(column_type = \"{column}\")]\npub a: DateTimeUtc,\n");
            assert!(entity(&model(plain, &field), true).is_ok(), "{column}");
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
        assert_eq!(read.fields.len(), 2);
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
        assert_eq!(
            made(&read),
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
        for (from, to, wanted) in [
            ("user_id", "id", "id"),
            ("UserId", "Id", "id"),
            // Any column of the other table that a key can point to.
            ("user_id", "short_code", "short_code"),
        ] {
            let read = entity(&model(PLAIN, &related(from, to)), false).unwrap();
            assert_eq!(read.fields[0].column(), "user_id", "{from}");
            let Kind::Ref(reference) = &read.fields[0].kind else {
                panic!("{from} is no reference");
            };
            assert_eq!(reference.to, wanted, "{from}");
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
