//! `make migration`, the `Migrator` in `src/migrations`, and the migration that creates the table
//! of a new entity.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::Args;
use quote::ToTokens;
use syn::spanned::Spanned;
use syn::{Expr, ImplItem, Item, Stmt};

use super::changes::Changes;
use super::fields::{Field, Kind, Reference};
use super::history::{self, FOLDER, History, MIGRATOR, stem};
use super::names::{is_identifier, is_snake_case, snake};
use super::reader::{self, Entity, Maker};
use super::{chain, entity, manifest, modules};

pub(super) const EXAMPLE: &str = "It adds the columns that entities have and their migrations do \
                                  not name, and the table of an entity that has none. The first \
                                  run writes a migration for the table of each entity there is, \
                                  and then none of the name given.\n\nExample: cargo hworks make migration add_summary_to_post";

const CALL: &str = ".migrations::<migrations::Migrator>()";

#[derive(Args)]
pub(super) struct NewMigration {
    #[arg(help = "What it changes, such as add_summary_to_post")]
    name: String,
    #[arg(long, help = "Write an empty migration, to fill in by hand")]
    empty: bool,
}

pub(super) fn plan(args: &NewMigration, changes: &mut Changes) -> Result<(), String> {
    let name = snake(&args.name);
    if !is_snake_case(&name) || name.len() > 64 {
        return Err(format!(
            "{:?} cannot name a migration: give a snake_case identifier of at most 64 characters",
            args.name
        ));
    }
    entity::require_database(changes, "make migration")?;
    if !in_use(changes)? {
        create_existing(changes)?;
        // Asked for `create_note`, say: it has just been made.
        let made = format!("_{name}.rs");
        if changes.files_in(FOLDER)?.iter().any(|f| f.ends_with(&made)) {
            return Ok(());
        }
        // Without an entity there is no `Migrator` yet, and the one asked for brings it.
        if !args.empty && in_use(changes)? {
            changes.note(format!(
                "no migration `{name}` was needed beyond the `create_<table>` ones: `--empty` \
                 writes a migration to fill in"
            ));
            return Ok(());
        }
    } else if !args.empty {
        return update(changes, &name);
    }
    let body = "async fn up(&self, _manager: &SchemaManager) -> Result<(), DbErr> {\n\
                // Change the schema here with `_manager`, and take that back in `down`.\n\
                Ok(())\n}\n\n\
                async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {\n\
                Ok(())\n}\n";
    add(changes, &name, &source("", body))
}

// Brings the migrations up to the entities: a table for each that has none, and one migration
// with the columns the others have gained.
fn update(changes: &mut Changes, name: &str) -> Result<(), String> {
    let mut added = Added::default();
    let mut seen = HashSet::new();
    let said = changes.notes().len();
    for module in modules_of_entities(changes)? {
        create_missing(changes, &module, &mut seen, &mut added)?;
    }
    if !added.up.is_empty() {
        added.write(changes, name)?;
    } else if changes.is_empty() && changes.notes().len() == said {
        changes.note(
            "every column of the entities is named by a migration already, so nothing was \
             written: `--empty` writes a migration to fill in",
        );
    }
    Ok(())
}

/// Whether the project has migrations in `src/migrations`.
pub(super) fn in_use(changes: &Changes) -> Result<bool, String> {
    changes.exists(MIGRATOR)
}

/// The migration that creates the table of a new entity, after one for each table it points to
/// that no migration creates, such as a table only `sync_schema` has made so far. A table that a
/// migration creates already is not created again: the columns it lacks are added.
pub(super) fn create_table(changes: &mut Changes, entity: &Entity) -> Result<(), String> {
    let mut added = Added::default();
    let mut seen = HashSet::from([entity.module.clone()]);
    if history::read(changes, &entity.table)?.created {
        targets(changes, entity, &mut seen, &mut added)?;
        extend(changes, entity, &mut added)?;
        if added.up.is_empty() {
            changes.note(format!(
                "a migration creates the table `{}` already and names each column, so none was \
                 added",
                entity.table
            ));
        }
        return added.write_named(changes);
    }
    targets(changes, entity, &mut seen, &mut added)?;
    added.write_named(changes)?;
    let content = table(changes, entity, false)?;
    add(changes, &format!("create_{}", entity.table), &content)
}

fn targets(
    changes: &mut Changes,
    entity: &Entity,
    seen: &mut HashSet<String>,
    added: &mut Added,
) -> Result<(), String> {
    for field in entity.columns() {
        if let Some(module) = field.target() {
            create_missing(changes, module, seen, added)?;
        }
    }
    Ok(())
}

/// A migration for the table of an entity that is there, or for the columns it has gained.
pub(super) fn ensure_table(changes: &mut Changes, module: &str) -> Result<(), String> {
    let mut added = Added::default();
    create_missing(changes, module, &mut HashSet::new(), &mut added)?;
    added.write_named(changes)
}

// A migration for the table of an entity that is there, unless one creates it, and before it
// those of the tables it points to. What a created table lacks goes into `added`.
fn create_missing(
    changes: &mut Changes,
    module: &str,
    seen: &mut HashSet<String>,
    added: &mut Added,
) -> Result<(), String> {
    if !seen.insert(module.to_owned()) {
        return Ok(());
    }
    let target = match reader::read(changes, module) {
        Ok(target) => target,
        Err(why) => {
            changes.next_step(format!(
                "src/entities/{module}.rs was not read, so write its migrations by hand: {why}"
            ));
            return Ok(());
        }
    };
    if history::read(changes, &target.table)?.created {
        targets(changes, &target, seen, added)?;
        return extend(changes, &target, added);
    }
    let mysql = manifest::uses_mysql(changes)?;
    let untold: Vec<&Field> = target
        .columns()
        .filter(|field| field.column_type(mysql).is_none())
        .collect();
    if !untold.is_empty() {
        for field in untold {
            changes.next_step(tell(&target, field));
        }
        changes.next_step(format!(
            "then run this again: until then no migration creates the table `{}`",
            target.table
        ));
        return Ok(());
    }
    targets(changes, &target, seen, added)?;
    let content = table(changes, &target, true)?;
    add(changes, &format!("create_{}", target.table), &content)
}

// What to write where the type of a field does not say what its column is.
fn tell(entity: &Entity, field: &Field) -> String {
    format!(
        "{}: the column of `{}: {}` is not known: say it with `#[sea_orm(column_type = \"..\")]`, \
         such as \"Text\" or \"custom(\\\"citext\\\")\"",
        entity.place(&field.table_column()),
        field.column(),
        field.rust_type()
    )
}

// The modules of `src/entities` that hold a `Model`.
fn modules_of_entities(changes: &Changes) -> Result<Vec<String>, String> {
    let mut found = Vec::new();
    for file in changes.files_in("src/entities")? {
        let module = file
            .strip_prefix("src/entities/")
            .and_then(|file| file.strip_suffix(".rs"));
        let Some(module) = module.filter(|name| *name != "mod" && is_identifier(name)) else {
            continue;
        };
        // Not every file there is an entity.
        let (_, parsed) = changes.parse(&file)?;
        let model = |item: &Item| matches!(item, Item::Struct(found) if found.ident == "Model");
        if parsed.items.iter().any(model) {
            found.push(module.to_owned());
        }
    }
    Ok(found)
}

// Migrations for the entities a project has when it gets its first ones: their tables were made
// by `sync_schema`, or are still to be made.
fn create_existing(changes: &mut Changes) -> Result<(), String> {
    // No table has a migration yet, so nothing is added to one.
    let mut added = Added::default();
    let mut seen = HashSet::new();
    for module in modules_of_entities(changes)? {
        create_missing(changes, &module, &mut seen, &mut added)?;
    }
    Ok(())
}

// Columns that tables with a migration have gained.
#[derive(Default)]
struct Added {
    up: Vec<String>,
    // What takes each table back, in the order of `up`.
    down: Vec<String>,
    tables: Vec<(String, Vec<String>)>,
    // Whether a column has a foreign key, which SQLite takes with the column only.
    keys: bool,
}

impl Added {
    fn write_named(&self, changes: &mut Changes) -> Result<(), String> {
        let Some((table, columns)) = self.tables.first() else {
            return Ok(());
        };
        let tables = self.tables.len();
        let mut name = format!("add_{}_to_{table}", columns.join("_and_").to_lowercase());
        if tables > 1 || name.len() > 64 {
            name = format!("add_columns_to_{table}");
        }
        self.write(changes, &name)
    }

    fn write(&self, changes: &mut Changes, name: &str) -> Result<(), String> {
        let sqlite = if self.keys {
            "let sqlite = manager.get_database_backend() == sea_orm::DbBackend::Sqlite;\n"
        } else {
            ""
        };
        let orm = if self.keys {
            "use hworks::sea_orm;\n"
        } else {
            ""
        };
        let down: String = self.down.iter().rev().map(String::as_str).collect();
        let body = format!(
            "async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {{\n{sqlite}{}\
             Ok(())\n}}\n\n\
             async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {{\n{sqlite}{down}\
             Ok(())\n}}\n",
            self.up.concat()
        );
        let imports = format!("{orm}use hworks::sea_orm_migration::schema::*;\n");
        add(changes, name, &source(&imports, &body))?;
        for (table, columns) in &self.tables {
            changes.note(format!(
                "added to the table `{table}`: {}",
                columns.join(", ")
            ));
        }
        Ok(())
    }
}

// What the table lacks of the entity goes into `added`. What was removed or changed is for the
// developer: a migration that guessed would lose data.
fn extend(changes: &mut Changes, entity: &Entity, added: &mut Added) -> Result<(), String> {
    let history = history::read(changes, &entity.table)?;
    let mysql = manifest::uses_mysql(changes)?;
    let table = &entity.table;
    let by_hand = |column: &str, why: &str| {
        Err(format!(
            "{}: {why}: write that migration by hand (`cargo hworks make migration \
             change_{table} --empty`)",
            entity.place(column)
        ))
    };

    let stamps = stamp_fields(entity);
    let columns: Vec<&Field> = entity.columns().chain(&stamps).collect();
    let mut missing = Vec::new();
    for &field in &columns {
        let name = field.table_column();
        let is_key = entity.key.iter().any(|key| key.table_column() == name);
        if !history.named.contains(&name) {
            // What the migrations do not say of a key is not taken for a new one.
            if !is_key {
                missing.push(field);
            } else if history.unread.is_none() && !history.named.is_empty() {
                let why = format!("no migration makes `{name}`, a column of the primary key");
                return by_hand(&name, &why);
            }
            continue;
        }
        if history.by_hand.contains(&name) {
            continue;
        }
        let alone = |columns: &[String]| columns.len() == 1 && columns[0] == name;
        let single = field.stored.unique_key.as_ref().is_some_and(|key| {
            let keyed = |other: &&&Field| other.stored.unique_key.as_ref() == Some(key);
            columns.iter().filter(keyed).count() == 1
        });
        if let Some((found, made_by)) = history.defined.get(&name).and_then(|all| all.last())
            && let Some(wanted) = field.migration_column(mysql)
            && let Some((_, wanted)) = history::definition(&wanted)
        {
            let unique = found.unique
                || history
                    .indexes
                    .values()
                    .any(|(columns, unique)| *unique && alone(columns));
            if found.kind != wanted.kind
                || found.nullable != wanted.nullable
                || unique != (wanted.unique || single)
            {
                let why = format!("the column `{name}` is not as {made_by} made it");
                return by_hand(&name, &why);
            }
        }
        let target = keyed(field).map(|reference| target_of(changes, entity, reference).0);
        let key = history.keys.get(&name);
        if target.is_some_and(|target| key != Some(&target)) {
            let why = format!("the migrations give `{name}` no foreign key to its table");
            return by_hand(&name, &why);
        }
        let first = |columns: &[String]| columns.first() == Some(&name);
        let indexed = history.indexes.values().any(|(columns, _)| first(columns));
        if field.stored.index && !field.unique && !indexed {
            let why = format!("no migration makes the index of `{name}`");
            return by_hand(&name, &why);
        }
    }

    let kept = |name: &String| columns.iter().any(|field| field.table_column() == *name);
    if let Some((name, all)) = history
        .defined
        .iter()
        .find(|(name, _)| !kept(name) && !history.by_hand.contains(*name))
    {
        let made_by = all.last().map_or("a migration", |(_, file)| file.as_str());
        let why = format!("`Model` no longer has the column `{name}` that {made_by} made");
        return by_hand(name, &why);
    }
    missing.retain(|field| {
        let told = field.column_type(mysql).is_some();
        if !told {
            changes.next_step(tell(entity, field));
        }
        told
    });
    if missing.is_empty() {
        return Ok(());
    }
    if let Some(unread) = &history.unread {
        let name = missing[0].table_column();
        let why = format!(
            "`{name}` looks new, but {unread} makes columns in a way that does not say which"
        );
        return by_hand(&name, &why);
    }
    add_columns(changes, entity, &history, &missing, added)
}

// The columns of `created_at` and `updated_at`, when the entity keeps them itself.
fn stamp_fields(entity: &Entity) -> Vec<Field> {
    let stamps = entity.stamps.iter().filter(|_| entity.timestamps);
    stamps.map(|name| entity::stamp(name)).collect()
}

// The reference of a field that has a foreign key.
fn keyed(field: &Field) -> Option<&Reference> {
    match &field.kind {
        Kind::Ref(reference) if !field.stored.skip_key => Some(reference),
        _ => None,
    }
}

// The table and the column that a reference points to.
fn target_of(changes: &Changes, entity: &Entity, reference: &Reference) -> (String, String) {
    let of = |target: &Entity| {
        let mut columns = target.columns();
        let column = columns.find(|field| field.column() == reference.to);
        let column = column.map_or_else(|| reference.to.clone(), Field::table_column);
        (target.table.clone(), column)
    };
    if reference.entity == entity.module {
        return of(entity);
    }
    match reader::read(changes, &reference.entity) {
        Ok(target) => of(&target),
        Err(_) => (reference.entity.clone(), reference.to.clone()),
    }
}

// One `alter_table` each, which is all SQLite takes; a unique or other index after its columns.
// Each step is left out where the table has it: a start may have synced it from the entity
// before the migration was made. There the key of a reference came with its column, but not on
// SQLite, which takes one only with the column: that is added again while it holds nothing.
fn add_columns(
    changes: &Changes,
    entity: &Entity,
    history: &History,
    missing: &[&Field],
    added: &mut Added,
) -> Result<(), String> {
    let mysql = manifest::uses_mysql(changes)?;
    let table = &entity.table;
    let mut up = String::new();
    let mut down = String::new();
    let mut names = Vec::new();
    let mut wanted = indexes(entity);
    let alone = missing.iter().filter(|field| field.unique).map(|field| {
        let name = field.table_column();
        (format!("idx-{table}-{name}"), vec![name], true)
    });
    wanted.extend(alone);
    for &field in missing {
        let name = field.table_column();
        let reference = keyed(field);
        let why = if !field.optional && field.stored.default.is_none() {
            Some(
                "rows that are there would have no value: give it a `default_value`, or make it \
                 an `Option`",
            )
        } else if reference.is_some() && (!field.optional || field.stored.default.is_some()) {
            Some("a reference that is added has to be an `Option` without a default")
        } else if field.stored.default.is_some()
            && (field.unique || field.stored.unique_key.is_some())
        {
            Some("rows that are there would all get one value, which cannot be unique")
        } else if reference.is_some() && field.stored.extra.is_some() {
            Some("a reference that is added cannot have an `extra`")
        } else {
            None
        };
        if let Some(why) = why {
            return Err(format!(
                "{}: no migration adds the column `{name}`: {why}",
                entity.place(&name)
            ));
        }
        // The unique key is an index of its own, which every engine takes afterwards.
        let plain = Field {
            unique: false,
            ..field.clone()
        };
        let mut definition = plain.migration_column(mysql).unwrap_or_default();
        let drop = format!(
            "manager\n.alter_table(Table::alter().table(\"{table}\").drop_column(\"{name}\")\
             .to_owned())\n.await?;\n"
        );
        let mut again = String::new();
        let mut key = String::new();
        if let Some(reference) = reference {
            let mut unindex = String::new();
            for (index, columns, _) in &wanted {
                if columns.contains(&name) {
                    let _ = write!(
                        unindex,
                        "if manager.has_index(\"{table}\", \"{index}\").await? {{\n\
                         manager\n.drop_index(Index::drop().name(\"{index}\").table(\"{table}\")\
                         .to_owned())\n.await?;\n}}\n"
                    );
                }
            }
            let _ = write!(
                again,
                "if sqlite && manager.has_column(\"{table}\", \"{name}\").await? {{\n\
                 let keyless = \"SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM \\\n\
                 pragma_foreign_key_list('{table}') WHERE \\\"from\\\" = '{name}') \\\n\
                 AND NOT EXISTS (SELECT 1 FROM \\\"{table}\\\" WHERE \\\"{name}\\\" IS NOT NULL)\";\n\
                 let keyless = sea_orm::Statement::from_string(manager.get_database_backend(), keyless);\n\
                 if manager.get_connection().query_one_raw(keyless).await?.is_some() {{\n\
                 {unindex}{drop}}}\n}}\n"
            );
            let (target, id) = target_of(changes, entity, reference);
            let mut sql = format!("REFERENCES \\\"{target}\\\" (\\\"{id}\\\")");
            let mut actions = String::new();
            for (method, clause, action) in [
                ("on_delete", "ON DELETE", &field.stored.on_delete),
                ("on_update", "ON UPDATE", &field.stored.on_update),
            ] {
                if let Some(action) = action {
                    let _ = write!(
                        sql,
                        " {clause} {}",
                        snake(action).replace('_', " ").to_uppercase()
                    );
                    let _ = write!(actions, ".{method}(ForeignKeyAction::{action})");
                }
            }
            definition = definition.trim_end_matches(".take()").to_owned();
            let _ = write!(
                definition,
                ".extra(if sqlite {{ \"{sql}\" }} else {{ \"\" }})"
            );
            let foreign = format!("fk-{table}-{name}");
            let _ = write!(
                key,
                "if !sqlite {{\nmanager\n.create_foreign_key(\nForeignKey::create()\n\
                 .name(\"{foreign}\")\n.from(\"{table}\", \"{name}\")\n\
                 .to(\"{target}\", \"{id}\"){actions}\n.to_owned(),\n)\n.await?;\n}}\n"
            );
            added.keys = true;
        }
        let _ = write!(
            up,
            "{again}if !manager.has_column(\"{table}\", \"{name}\").await? {{\n\
             manager\n.alter_table(Table::alter().table(\"{table}\").add_column({definition})\
             .to_owned())\n.await?;\n{key}}}\n"
        );
        down.insert_str(0, &drop);
        if reference.is_some() {
            let foreign = format!("fk-{table}-{name}");
            down.insert_str(
                0,
                &format!(
                    "if !sqlite {{\nmanager\n.drop_foreign_key(ForeignKey::drop().name(\"{foreign}\")\
                     .table(\"{table}\").to_owned())\n.await?;\n}}\n"
                ),
            );
        }
        names.push(name);
    }

    let new = |column: &String| names.contains(column);
    wanted.retain(|(_, columns, _)| columns.iter().any(new));
    let mut unindex = String::new();
    for (index, columns, unique) in wanted {
        if history.indexes.contains_key(&index) {
            return Err(format!(
                "src/entities/{}.rs: the index `{index}` is there with fewer columns: write the \
                 migration that remakes it by hand",
                entity.module
            ));
        }
        let columns: String = columns.iter().map(|c| format!(".col(\"{c}\")")).collect();
        let unique = if unique { ".unique()" } else { "" };
        let _ = write!(
            up,
            "if !manager.has_index(\"{table}\", \"{index}\").await? {{\n\
             manager\n.create_index(Index::create().name(\"{index}\").table(\"{table}\"){columns}\
             {unique}.to_owned())\n.await?;\n}}\n"
        );
        let _ = write!(
            unindex,
            "manager\n.drop_index(Index::drop().name(\"{index}\").table(\"{table}\").to_owned())\n\
             .await?;\n"
        );
    }
    // A foreign key goes before the index MySQL may use for it.
    let at = down.find("manager\n.alter_table").unwrap_or(0);
    down.insert_str(at, &unindex);
    added.up.push(up);
    added.down.push(down);
    added.tables.push((table.clone(), names));
    Ok(())
}

// A migration that creates the table. One for a table that may be there already, made by
// `sync_schema`, says so and takes nothing back: its rows were never this migration's.
fn table(changes: &Changes, entity: &Entity, maybe_there: bool) -> Result<String, String> {
    let mysql = manifest::uses_mysql(changes)?;
    let table = &entity.table;
    let mut columns = String::new();
    let stamps = stamp_fields(entity);
    let single = entity.key.len() == 1;
    for (number, field) in entity.columns().chain(&stamps).enumerate() {
        let made = field.migration_column(mysql).unwrap_or_default();
        let made = if number == 0 && single {
            primary(field, made, entity.maker)
        } else {
            made
        };
        let _ = writeln!(columns, ".col({made})");
    }
    if !single {
        let key: String = entity
            .key
            .iter()
            .map(|field| format!(".col(\"{}\")", field.table_column()))
            .collect();
        let _ = writeln!(columns, ".primary_key(Index::create(){key})");
    }
    for field in entity.columns() {
        let Some(reference) = keyed(field) else {
            continue;
        };
        let (target, id) = target_of(changes, entity, reference);
        let mut actions = String::new();
        for (method, action) in [
            ("on_delete", &field.stored.on_delete),
            ("on_update", &field.stored.on_update),
        ] {
            if let Some(action) = action {
                let _ = write!(actions, ".{method}(ForeignKeyAction::{action})");
            }
        }
        let _ = writeln!(
            columns,
            ".foreign_key(ForeignKey::create().from(\"{table}\", \"{}\").to(\"{target}\", \
             \"{id}\"){actions})",
            field.table_column()
        );
    }
    let if_not_exists = if maybe_there {
        ".if_not_exists()\n"
    } else {
        ""
    };
    let create = format!(
        "manager\n.create_table(\nTable::create()\n.table(\"{table}\")\n{if_not_exists}{columns}\
         .to_owned(),\n)\n.await"
    );
    let indexes = indexes(entity);
    let up = if indexes.is_empty() {
        create
    } else {
        let mut up = format!("{create}?;\n");
        for (name, columns, unique) in indexes {
            let columns: String = columns.iter().map(|c| format!(".col(\"{c}\")")).collect();
            let unique = if unique { ".unique()" } else { "" };
            let index = format!(
                "manager\n.create_index(Index::create().name(\"{name}\").table(\"{table}\"){columns}\
                 {unique}.to_owned())\n.await?;\n"
            );
            if maybe_there {
                let _ = write!(
                    up,
                    "if !manager.has_index(\"{table}\", \"{name}\").await? {{\n{index}}}\n"
                );
            } else {
                up.push_str(&index);
            }
        }
        up.push_str("Ok(())");
        up
    };
    let down = if maybe_there {
        "async fn down(&self, _: &SchemaManager) -> Result<(), DbErr> {\nOk(())\n}\n".to_owned()
    } else {
        format!(
            "async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {{\nmanager\n\
             .drop_table(Table::drop().table(\"{table}\").to_owned())\n.await\n}}\n"
        )
    };
    let body = format!(
        "async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {{\n{up}\n}}\n\n{down}"
    );
    Ok(source("use hworks::sea_orm_migration::schema::*;\n", &body))
}

// The indexes of the table, named as `.sync_schema(..)` names them: the name, the columns and
// whether the values are unique.
fn indexes(entity: &Entity) -> Vec<(String, Vec<String>, bool)> {
    let table = &entity.table;
    let mut indexes = Vec::new();
    let mut keys: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for field in entity.columns() {
        let column = field.table_column();
        if field.stored.index && !field.unique {
            indexes.push((format!("idx-{table}-{column}"), vec![column.clone()], false));
        }
        if let Some(key) = &field.stored.unique_key {
            keys.entry(key).or_default().push(column);
        }
    }
    let unique = keys
        .into_iter()
        .map(|(key, columns)| (format!("idx-{table}-{key}"), columns, true));
    indexes.extend(unique);
    indexes
}

// The primary key of one column, `made` as any other column.
fn primary(field: &Field, made: String, maker: Maker) -> String {
    let name = field.table_column();
    let counted = maker == Maker::Database;
    for (plain, key, counts) in [
        ("integer", "pk_auto", true),
        ("big_integer", "big_pk_auto", true),
        ("uuid", "pk_uuid", false),
    ] {
        if counts == counted && made == format!("{plain}(\"{name}\")") {
            return format!("{key}(\"{name}\")");
        }
    }
    let made = made.trim_end_matches(".take()");
    let counts = if counted { ".auto_increment()" } else { "" };
    format!("{made}{counts}.primary_key().take()")
}

fn source(imports: &str, body: &str) -> String {
    format!(
        "use hworks::sea_orm_migration;\nuse hworks::sea_orm_migration::prelude::*;\n{imports}\n\
         #[derive(DeriveMigrationName)]\npub struct Migration;\n\n#[async_trait::async_trait]\n\
         impl MigrationTrait for Migration {{\n{body}}}\n"
    )
}

// Writes the migration and lists it in the `Migrator`, which the first one brings along. A file
// that holds just this migration, left by a killed run or asked for before, is the one used.
fn add(changes: &mut Changes, name: &str, content: &str) -> Result<(), String> {
    let stem = match made(changes, name, content)? {
        Some(stem) => stem,
        None => format!("m{}_{name}", stamp(now())),
    };
    let first = !in_use(changes)?;
    if first {
        if changes.exists("src/migrations.rs")?
            || chain::app_calls(changes)?.is_some_and(|calls| calls.contains("migrations"))
        {
            return Err(format!(
                "this project keeps its migrations somewhere other than {MIGRATOR}: add it there"
            ));
        }
        modules::add_folder(changes, &["migrations"], migrator(&stem))?;
        modules::add(changes, &["migrations", &stem], content.to_owned())?;
    } else {
        modules::add(changes, &["migrations", &stem], content.to_owned())?;
        register(changes, &stem)?;
    }
    // Also when a killed run made the `Migrator` and did not get as far as `app()`.
    let calls = chain::app_calls(changes)?;
    if calls
        .as_ref()
        .map_or(first, |calls| !calls.contains("migrations"))
    {
        chain::add_call(changes, CALL)?;
        if calls.is_none_or(|calls| !calls.contains("database")) {
            changes.next_step("give the application a database with `.database(..)`");
        }
    }
    let applied =
        "next: `cargo hworks migrate` applies it, or add `.migrate_on_start()` to `app()`";
    changes.note_once(applied);
    Ok(())
}

// The migration of this name that holds `content`: `m20261224_153000_<name>`.
fn made(changes: &Changes, name: &str, content: &str) -> Result<Option<String>, String> {
    for file in changes.files_in(FOLDER)? {
        let found = stem(&file).filter(|stem| {
            stem.starts_with('m') && stem.get(17..).is_some_and(|rest| rest == name)
        });
        if let Some(stem) = found
            && changes.holds(&file, content)?
        {
            return Ok(Some(stem.to_owned()));
        }
    }
    Ok(None)
}

// The comment keeps the list on several lines, so that a migration only ever adds one.
fn migrator(first: &str) -> String {
    format!(
        "pub mod {first};\n\nuse hworks::sea_orm_migration::prelude::*;\n\n\
         pub struct Migrator;\n\nimpl MigratorTrait for Migrator {{\n\
         fn migrations() -> Vec<Box<dyn MigrationTrait>> {{\nvec![\n\
         // Applied in this order: the oldest first.\n\
         Box::new({first}::Migration),\n]\n}}\n}}\n"
    )
}

fn register(changes: &mut Changes, stem: &str) -> Result<(), String> {
    let (text, file) = changes.parse(MIGRATOR)?;
    if text.contains(&format!("{stem}::")) {
        return Ok(());
    }
    let entry = format!("Box::new({stem}::Migration),");
    match with_entry(&text, &file, &entry) {
        Some(new) => changes.edit(MIGRATOR, new)?,
        None => changes.next_step(format!(
            "add `{entry}` at the end of the list that `Migrator::migrations` returns in {MIGRATOR}"
        )),
    }
    Ok(())
}

// The entry on a line of its own before the `]` of the `vec!` that `migrations` returns.
fn with_entry(text: &str, file: &syn::File, entry: &str) -> Option<String> {
    let list = file.items.iter().find_map(|item| match item {
        Item::Impl(migrator) => migrator.items.iter().find_map(|item| match item {
            ImplItem::Fn(function) if function.sig.ident == "migrations" => {
                match function.block.stmts.as_slice() {
                    [Stmt::Expr(Expr::Macro(list), None)] => Some(&list.mac),
                    [Stmt::Macro(list)] => Some(&list.mac),
                    _ => None,
                }
            }
            _ => None,
        }),
        _ => None,
    })?;
    if !list.path.is_ident("vec") {
        return None;
    }
    let last = list.tokens.to_token_stream().into_iter().last();
    if last.is_some_and(|token| token.to_string() != ",") {
        return None;
    }
    let end = list.span().end();
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let closing = lines.get(end.line - 1)?;
    if !closing.trim_start().starts_with(']') {
        return None;
    }
    let indent = &closing[..closing.len() - closing.trim_start().len()];
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let at: usize = lines.iter().take(end.line - 1).map(|line| line.len()).sum();
    let (head, tail) = text.split_at(at);
    Some(format!("{head}{indent}    {entry}{newline}{tail}"))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

// `20261224_153000` in UTC, from seconds since 1970. The calendar arithmetic is Howard Hinnant's.
fn stamp(seconds: u64) -> String {
    let (days, time) = (seconds / 86_400, seconds % 86_400);
    let days = days + 719_468;
    let (era, day) = (days / 146_097, days % 146_097);
    let year = (day - day / 1_460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let shifted = (5 * day + 2) / 153;
    let day = day - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = year + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}_{:02}{:02}{:02}",
        time / 3_600,
        time / 60 % 60,
        time % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_is_written_in_utc() {
        for (seconds, written) in [
            (0, "19700101_000000"),
            (951_782_399, "20000228_235959"),
            (951_782_400, "20000229_000000"),
            (1_798_125_010, "20261224_151010"),
            (4_107_542_400, "21000301_000000"),
        ] {
            assert_eq!(stamp(seconds), written);
        }
    }

    #[test]
    fn a_migration_is_listed_on_a_line_of_its_own() {
        let listed = |text: &str| {
            let file = syn::parse_file(text).unwrap();
            with_entry(text, &file, "Box::new(b::Migration),")
        };
        let first = migrator("a");
        assert_eq!(
            listed(&first).unwrap(),
            first.replace(
                "Box::new(a::Migration),\n",
                "Box::new(a::Migration),\n    Box::new(b::Migration),\n"
            )
        );
        for migrations in [
            "vec![]",
            "vec![Box::new(a::Migration)]",
            "vec![\n            Box::new(a::Migration)\n        ]",
            "list()",
        ] {
            let text = format!(
                "impl MigratorTrait for Migrator {{\n    fn migrations() -> Vec<M> {{\n        \
                 {migrations}\n    }}\n}}\n"
            );
            assert_eq!(listed(&text), None, "{migrations}");
        }
    }
}
