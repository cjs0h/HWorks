//! `make entity`: the file of an entity, and the migration that creates its table where the
//! project has migrations.

use std::fmt::Write;

use clap::{Args, ValueEnum};
use quote::ToTokens;

use super::changes::Changes;
use super::fields::{self, Field, Kind};
use super::names::{self, pascal};
use super::reader::{self, Entity};
use super::{chain, manifest, migration, modules};

pub(super) const EXAMPLE: &str =
    "Example: cargo hworks make entity Post title:string body:text? author:ref:user --timestamps";

pub(super) const FIELDS: &str = "Fields as name:type, the type one of string, text, email, url, \
                                 int, bigint, float, decimal, bool, uuid, datetime, date, json or \
                                 ref:<entity>; `?` after it for optional, then `:unique` for unique";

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
    #[arg(long, value_enum, default_value = "int", help = "Type of `id`")]
    id: Id,
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
pub(super) enum Id {
    Int,
    Bigint,
}

pub(super) fn plan(args: &NewEntity, changes: &mut Changes) -> Result<(), String> {
    let name = names::name(&args.name)?;
    let fields = fields::parse(&args.fields)?;
    require_database(changes, "make entity")?;
    let entity = build(
        changes,
        &name.snake,
        fields,
        args.timestamps,
        args.id == Id::Bigint,
    )?;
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
    big_id: bool,
) -> Result<Entity, String> {
    for field in &mut fields {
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
        let column = field.column();
        if let Kind::Ref { entity, big } = &mut field.kind {
            if !changes.exists(&reader::file(entity))? {
                return Err(format!(
                    "field `{}`: there is no entity `{entity}`; make {} first",
                    field.name,
                    reader::file(entity)
                ));
            }
            *big = reader::read(changes, entity)
                .map_err(|error| format!("field `{column}`: {error}"))?
                .big_id;
        }
    }
    Ok(Entity {
        module: module.to_owned(),
        table: module.to_owned(),
        big_id,
        id_column: "id".to_owned(),
        stamps: Entity::stamp_columns(),
        fields,
        server: Vec::new(),
        hooked: None,
        timestamps,
        unknown: Vec::new(),
        lines: std::collections::BTreeMap::new(),
        hidden: Vec::new(),
    })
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

/// Whether a `before_save` is the one `--timestamps` writes, comments and layout apart.
pub(super) fn stamps(function: &syn::ImplItemFn) -> bool {
    let written = syn::parse_str::<syn::ItemImpl>(STAMPED).ok();
    written.is_some_and(|written| {
        written.items.iter().any(|item| {
            matches!(item, syn::ImplItem::Fn(ours)
                if ours.to_token_stream().to_string() == function.to_token_stream().to_string())
        })
    })
}

// MySQL's `TIMESTAMP`, which a date and time would otherwise be, drops the fraction of a second
// and ends in 2038.
pub(super) const MYSQL_DATETIME: &str = "datetime(6)";

fn datetime_attribute(unique: bool) -> String {
    let unique = if unique { ", unique" } else { "" };
    format!("#[sea_orm(column_type = \"custom(\\\"{MYSQL_DATETIME}\\\")\"{unique})]")
}

fn source(entity: &Entity, mysql: bool) -> String {
    // `f64` is not `Eq`.
    let float = entity.fields.iter().any(|field| field.kind == Kind::Float);
    let eq = if float { "" } else { " Eq," };
    let mut columns = String::new();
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
        let attribute = if mysql && field.kind == Kind::Datetime {
            Some(datetime_attribute(field.unique))
        } else {
            field.column_attribute()
        };
        if let Some(attribute) = attribute {
            let _ = writeln!(columns, "{attribute}");
        }
        let _ = writeln!(columns, "pub {}: {},", field.column(), field.rust_type());
        if let Kind::Ref { entity: target, .. } = &field.kind {
            // Two relations to one entity need names to tell them apart.
            let several = entity
                .fields
                .iter()
                .filter(|other| matches!(&other.kind, Kind::Ref { entity, .. } if entity == target))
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
                "#[sea_orm(belongs_to, {named}from = \"{}\", to = \"id\")]\npub {}: \
                 BelongsTo<{related}>,",
                field.column(),
                field.name
            );
        }
    }
    let id = if entity.big_id { "i64" } else { "i32" };
    let mut stamps = String::new();
    let behavior = if entity.timestamps {
        for column in ["created_at", "updated_at"] {
            if mysql {
                let _ = writeln!(stamps, "{}", datetime_attribute(false));
            }
            let _ = writeln!(stamps, "pub {column}: DateTimeUtc,");
        }
        STAMPED
    } else {
        "impl ActiveModelBehavior for ActiveModel {}\n"
    };
    format!(
        "use hworks::sea_orm;\nuse hworks::sea_orm::entity::prelude::*;\n\n#[sea_orm::model]\n\
         #[derive(Clone, Debug, PartialEq,{eq} DeriveEntityModel)]\n\
         #[sea_orm(table_name = \"{table}\")]\npub struct Model {{\n#[sea_orm(primary_key)]\n\
         pub id: {id},\n{columns}{stamps}}}\n\n{behavior}",
        table = entity.table
    )
}

const STAMPED: &str = "#[async_trait::async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(mut self, _: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: sea_orm::ConnectionTrait,
    {
        let now = ChronoUtc::now();
        if insert {
            self.created_at = sea_orm::Set(now);
        }
        self.updated_at = sea_orm::Set(now);
        Ok(self)
    }
}
";
