//! `make entity`: the file of an entity, and the migration that creates its table where the
//! project has migrations.

use std::fmt::Write;

use clap::{Args, ValueEnum};
use quote::ToTokens;

use super::changes::Changes;
use super::columns::{self, Engine, Use};
use super::fields::{self, Field, Kind, UNIQUE_URL};
use super::names::{self, pascal};
use super::reader::{self, Entity, Maker};
use super::{chain, manifest, migration, modules};

pub(super) const EXAMPLE: &str =
    "Example: cargo hworks make entity Post title:string body:text? author:ref:user --timestamps";

pub(super) const FIELDS: &str = "Fields as name:type, the type one of string, text, email, url, \
                                 smallint, int, bigint, real, float, decimal, bool, uuid, \
                                 datetime, timestamp, date, time, json, jsonb, bytes, inet, \
                                 macaddr, vector, array:<type> or ref:<entity>; string:12, \
                                 decimal:20,4 and vector:3 give a size; `?` after it for \
                                 optional, then `:unique` for unique";

pub(super) const ID: &str = "Type of `id`: int, bigint and smallint are counted by the database, \
                             uuid is made by the entity, string is given with each new row";

#[derive(Args)]
pub(super) struct NewEntity {
    #[arg(help = "Name of the entity, such as Post or blog_post")]
    name: String,
    #[arg(help = FIELDS)]
    fields: Vec<String>,
    #[arg(
        long,
        help = "Add created_at and updated_at, set in UTC when a row is written"
    )]
    timestamps: bool,
    #[arg(long, value_enum, default_value = "int", help = ID)]
    id: Id,
}

#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
#[value(rename_all = "lower")]
pub(super) enum Id {
    Int,
    Bigint,
    Smallint,
    Uuid,
    String,
}

impl Id {
    fn field(self) -> Field {
        let kind = match self {
            Self::Int => Kind::Int,
            Self::Bigint => Kind::Bigint,
            Self::Smallint => Kind::Smallint,
            Self::Uuid => Kind::Uuid,
            Self::String => Kind::String,
        };
        Field::new("id", kind, false, false)
    }

    fn maker(self) -> Maker {
        match self {
            Self::Int | Self::Bigint | Self::Smallint => Maker::Database,
            Self::Uuid => Maker::Entity,
            Self::String => Maker::Caller,
        }
    }
}

pub(super) fn plan(args: &NewEntity, changes: &mut Changes) -> Result<(), String> {
    let name = names::name(&args.name)?;
    let fields = fields::parse(&args.fields)?;
    require_database(changes, "make entity")?;
    let entity = build(changes, &name.snake, fields, args.timestamps, args.id)?;
    write(changes, &entity)
}

pub(super) fn require_database(changes: &Changes, command: &str) -> Result<(), String> {
    if manifest::has_database(changes)? {
        Ok(())
    } else {
        Err(format!(
            "{command} needs hworks with a database: give it the feature sqlite, postgres or mysql \
             in Cargo.toml"
        ))
    }
}

/// An entity that is still to be written, its references looked up.
pub(super) fn build(
    changes: &Changes,
    module: &str,
    mut fields: Vec<Field>,
    timestamps: bool,
    id: Id,
) -> Result<Entity, String> {
    let on_sqlite = manifest::engines(changes)?.contains(&Engine::Sqlite);
    for field in &mut fields {
        field.stored.on_sqlite = on_sqlite;
        if field.name == "id" || field.column() == "id" {
            return Err("field `id`: every entity has its `id` already".to_owned());
        }
        if field.name == "err" {
            return Err(
                "field `err`: the columns of an entity have an `Err` of their own, so choose \
                 another name"
                    .to_owned(),
            );
        }
        let stamp = |name: &str| ["created_at", "updated_at"].contains(&name);
        if timestamps && (stamp(&field.name) || stamp(&field.column())) {
            return Err(format!(
                "field `{}`: --timestamps adds that itself",
                field.name
            ));
        }
        point(changes, field)?;
        let used = Use {
            keyed: field.is_keyed(),
            ..Use::default()
        };
        allowed(changes, field, used).map_err(|why| format!("field `{}`: {why}", field.name))?;
    }
    let (key, maker) = (id.field(), id.maker());
    let used = Use {
        keyed: true,
        counted: maker == Maker::Database,
        ..Use::default()
    };
    allowed(changes, &key, used).map_err(|why| format!("--id: {why}"))?;
    Ok(Entity {
        fields,
        timestamps,
        ..Entity::new(module, key, maker)
    })
}

/// Gives a reference the type of what it points to, which only that entity's file can tell.
pub(super) fn point(changes: &Changes, field: &mut Field) -> Result<(), String> {
    let (name, column) = (field.name.clone(), field.column());
    let Kind::Ref(reference) = &mut field.kind else {
        return Ok(());
    };
    let (target, file) = (&reference.entity, reader::file(&reference.entity));
    if !changes.exists(&file)? {
        return Err(format!(
            "field `{name}`: there is no entity `{target}`; make {file} first"
        ));
    }
    let found =
        reader::read(changes, target).map_err(|error| format!("field `{column}`: {error}"))?;
    let id = found.id().ok_or_else(|| {
        format!(
            "field `{name}`: the primary key of `{target}` has several columns, so one column \
             cannot point to it: add these fields and the relation by hand"
        )
    })?;
    reference.to = id.column();
    reference.id = Field {
        unique: false,
        ..id.clone()
    };
    Ok(())
}

/// The feature of hworks that the type of a field needs.
pub(super) fn require_feature(changes: &Changes, field: &Field) -> Result<(), String> {
    match field.kind.feature() {
        Some(feature) if !manifest::hworks_has(changes, feature)? => Err(format!(
            "its type needs the feature `{feature}` of hworks: add it in Cargo.toml"
        )),
        _ => Ok(()),
    }
}

// The most characters of four bytes that a `varchar` of MySQL is declared with.
const MYSQL_STRING: u32 = 16_383;

// Refuses a column that a database of the project does not have, before anything is written.
fn allowed(changes: &Changes, field: &Field, used: Use) -> Result<(), String> {
    require_feature(changes, field)?;
    let mysql = manifest::uses_mysql(changes)?;
    let Some(column_type) = field.column_type(mysql) else {
        return Ok(());
    };
    for engine in manifest::engines(changes)? {
        if let Some(why) = columns::refused(engine, &column_type, used) {
            return Err(why);
        }
        let length = field.stored.length.unwrap_or_default();
        if engine == Engine::Mysql && field.unique && length > UNIQUE_URL {
            return Err(format!(
                "MySQL takes no key on more than {UNIQUE_URL} characters"
            ));
        }
        if engine == Engine::Mysql && length > MYSQL_STRING {
            return Err(format!(
                "MySQL holds no more than {MYSQL_STRING} characters in a `string`: make it a `text`"
            ));
        }
        if engine == Engine::Sqlite && field.kind == Kind::Decimal && field.digits().0 > 16 {
            return Err(
                "SQLite keeps 15 digits of a decimal: give at most 16 in all, such as \
                 decimal:16,4"
                    .to_owned(),
            );
        }
    }
    if chain::tests_use_sqlite(changes)?
        && let Some(why) = columns::refused(Engine::Sqlite, &column_type, used)
    {
        return Err(format!(
            "{why}, and the tests of this project run on SQLite: let `test_app()` start with \
             `.test_database(Env(\"TEST_DATABASE_URL\"))` in place of its `.database(..)`, and \
             they run on the database of the project"
        ));
    }
    Ok(())
}

/// Whether the entity's file is there as `write` would write it.
pub(super) fn written(changes: &Changes, entity: &Entity) -> Result<bool, String> {
    let content = source(entity, manifest::uses_mysql(changes)?);
    changes.holds(&reader::file(&entity.module), &content)
}

/// Writes the entity's file, and the migration for its table when the project has migrations.
pub(super) fn write(changes: &mut Changes, entity: &Entity) -> Result<(), String> {
    let content = source(entity, manifest::uses_mysql(changes)?);
    modules::add(changes, &["entities", &entity.module], content)?;
    if entity.fields.iter().any(|field| field.kind == Kind::Vector) {
        changes.next_step(
            "`vector` is an extension of PostgreSQL: run `CREATE EXTENSION vector` in each \
             database that gets this table, and in `template1` for the tests, whose databases are \
             copies of it",
        );
    }
    if migration::in_use(changes)? {
        return migration::create_table(changes, entity);
    }
    hint(changes, entity)
}

/// The same for the table of an entity that was there already: the migration where the project
/// has migrations and none creates the table.
pub(super) fn table_of(changes: &mut Changes, entity: &Entity) -> Result<(), String> {
    if migration::in_use(changes)? {
        return migration::ensure_table(changes, &entity.module);
    }
    hint(changes, entity)
}

fn hint(changes: &mut Changes, entity: &Entity) -> Result<(), String> {
    if chain::app_calls(changes)?.is_none_or(|calls| !calls.contains("sync_schema")) {
        changes.next_step(format!(
            "nothing creates the table `{}`: add `.sync_schema(..)` to `app()`, or run \
             `cargo hworks make migration`",
            entity.table
        ));
    }
    Ok(())
}

pub(super) const EMAIL_MARKER: &str = "hworks:email";
pub(super) const URL_MARKER: &str = "hworks:url";

/// What a `before_save` of the generators does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Hook {
    pub id: bool,
    pub stamps: bool,
}

// The version of the ids: the second one is for the developer to choose.
const UUID: &str = "Uuid::now_v7()";
const RANDOM_UUID: &str = "Uuid::new_v4()";

/// Which `before_save` of the generators this one is, comments and layout apart, or `None` for
/// one of the developer's own.
pub(super) fn hook(function: &syn::ImplItemFn) -> Option<Hook> {
    let given = function.to_token_stream().to_string();
    let same = |code: &str| {
        let written = syn::parse_str::<syn::ItemImpl>(code).ok();
        written.is_some_and(|written| {
            written.items.iter().any(|item| {
                matches!(item, syn::ImplItem::Fn(ours)
                    if ours.to_token_stream().to_string() == given)
            })
        })
    };
    [(true, false), (false, true), (true, true)]
        .into_iter()
        .map(|(id, stamps)| Hook { id, stamps })
        .find(|hook| {
            let code = behavior(*hook);
            same(&code) || same(&code.replace(UUID, RANDOM_UUID))
        })
}

// The behavior of the entity, with a `before_save` where it has something to do.
fn behavior(hook: Hook) -> String {
    let id = format!("if insert && self.id.is_not_set() {{\nself.id = sea_orm::Set({UUID});\n}}\n");
    let stamps = "let now = ChronoUtc::now();\n\
                  if insert {\nself.created_at = sea_orm::Set(now);\n}\n\
                  self.updated_at = sea_orm::Set(now);\n";
    let body = match hook {
        Hook {
            id: false,
            stamps: false,
        } => return "impl ActiveModelBehavior for ActiveModel {}\n".to_owned(),
        Hook {
            id: true,
            stamps: false,
        } => id,
        Hook {
            id: false,
            stamps: true,
        } => stamps.to_owned(),
        Hook {
            id: true,
            stamps: true,
        } => id + stamps,
    };
    format!(
        "#[async_trait::async_trait]\nimpl ActiveModelBehavior for ActiveModel {{\n\
         async fn before_save<C>(mut self, _: &C, insert: bool) -> Result<Self, DbErr>\nwhere\n\
         C: sea_orm::ConnectionTrait,\n{{\n{body}Ok(self)\n}}\n}}\n"
    )
}

/// The field for one of the timestamps the entity keeps.
pub(super) fn stamp(name: &str) -> Field {
    Field::new(name, Kind::Datetime, false, false)
}

fn source(entity: &Entity, mysql: bool) -> String {
    // `f64` is not `Eq`.
    let eq = match entity.columns().all(|field| field.kind.is_eq()) {
        true => " Eq,",
        false => "",
    };
    let mut columns = String::new();
    for id in &entity.key {
        let key = match entity.maker {
            Maker::Database => "primary_key",
            Maker::Entity | Maker::Caller => "primary_key, auto_increment = false",
        };
        let _ = writeln!(
            columns,
            "#[sea_orm({key})]\npub {}: {},",
            id.column(),
            id.rust_type()
        );
    }
    for field in &entity.fields {
        // What a later command reads the type from: a column says only that it holds a string.
        let marker = match field.kind {
            Kind::Email => Some(EMAIL_MARKER),
            Kind::Url => Some(URL_MARKER),
            _ => None,
        };
        if let Some(marker) = marker {
            let _ = writeln!(columns, "/// {marker}");
        }
        if let Some(attribute) = field.column_attribute(mysql) {
            let _ = writeln!(columns, "{attribute}");
        }
        let _ = writeln!(columns, "pub {}: {},", field.column(), field.rust_type());
        if let Kind::Ref(reference) = &field.kind {
            let target = &reference.entity;
            // Two relations to one entity need names to tell them apart.
            let several = entity
                .fields
                .iter()
                .filter(|other| other.target() == Some(target))
                .count()
                > 1;
            let named = if several {
                format!("relation_enum = \"{}\", ", pascal(&field.name))
            } else {
                String::new()
            };
            let related = if field.optional {
                format!("Option<super::{target}::Entity>")
            } else {
                format!("super::{target}::Entity")
            };
            let _ = writeln!(
                columns,
                "#[sea_orm(belongs_to, {named}from = \"{}\", to = \"{}\")]\npub {}: \
                 BelongsTo<{related}>,",
                field.column(),
                reference.to,
                field.name
            );
        }
    }
    if entity.timestamps {
        for column in &entity.stamps {
            let stamp = stamp(column);
            if let Some(attribute) = stamp.column_attribute(mysql) {
                let _ = writeln!(columns, "{attribute}");
            }
            let _ = writeln!(columns, "pub {column}: {},", stamp.rust_type());
        }
    }
    let behavior = behavior(Hook {
        id: entity.maker == Maker::Entity,
        stamps: entity.timestamps,
    });
    format!(
        "use hworks::sea_orm;\nuse hworks::sea_orm::entity::prelude::*;\n\n#[sea_orm::model]\n\
         #[derive(Clone, Debug, PartialEq,{eq} DeriveEntityModel)]\n\
         #[sea_orm(table_name = \"{table}\")]\npub struct Model {{\n{columns}}}\n\n{behavior}",
        table = entity.table
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hook_of_the_generators_is_told_from_one_of_the_developer() {
        let read = |code: &str| {
            let block: syn::ItemImpl = syn::parse_str(code).unwrap();
            block.items.iter().find_map(|item| match item {
                syn::ImplItem::Fn(function) => Some(hook(function)),
                _ => None,
            })
        };
        for (id, stamps) in [(true, false), (false, true), (true, true)] {
            let written = behavior(Hook { id, stamps });
            assert_eq!(read(&written), Some(Some(Hook { id, stamps })));
            // Random ids in place of ones that follow the time.
            let random = written.replace("Uuid::now_v7()", "Uuid::new_v4()");
            assert_eq!(read(&random), Some(Some(Hook { id, stamps })));
            let more = written.replace("Ok(self)", "self.name = sea_orm::Set(1);\nOk(self)");
            assert_eq!(read(&more), Some(None));
        }
        assert_eq!(
            read(&behavior(Hook {
                id: false,
                stamps: false
            })),
            None
        );
    }
}
