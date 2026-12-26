//! What the migrations the `Migrator` lists say of one table. They are read as tokens: the
//! statements the generators write, the same ones written with `DeriveIden` names, and SQL.

use std::collections::{BTreeMap, BTreeSet};

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::ToTokens;
use syn::{Item, ItemEnum};

use super::changes::Changes;
use super::columns;
use super::names::snake;

pub(super) const FOLDER: &str = "src/migrations";
pub(super) const MIGRATOR: &str = "src/migrations/mod.rs";

/// The name of the module of a file in the folder of the migrations.
pub(super) fn stem(file: &str) -> Option<&str> {
    let stem = file.strip_prefix(FOLDER)?.strip_prefix('/')?;
    stem.strip_suffix(".rs").filter(|stem| *stem != "mod")
}

/// A column as `sea_orm_migration::schema` puts it, such as `string_len_null("code", 12)`.
#[derive(PartialEq, Eq)]
pub(super) struct Definition {
    /// The function and what follows the name, without what says nullable or unique.
    pub kind: String,
    pub nullable: bool,
    pub unique: bool,
}

/// The column an expression defines, when it is written as the generators write it.
pub(super) fn definition(expression: &str) -> Option<(String, Definition)> {
    let mut code: String = expression.split_whitespace().collect();
    // The commas of an expression that takes more than one line.
    code = code.replace(",)", ")").trim_end_matches(',').to_owned();
    // What SQLite is given with the column is no part of it, and is written last.
    if let Some(start) = code.find(".extra(") {
        code.truncate(start);
    }
    let unique_key = code.contains(".unique_key()");
    // Whether it is the primary key is not compared, only what it holds.
    for said in [
        ".unique_key()",
        ".auto_increment()",
        ".primary_key()",
        ".take()",
    ] {
        code = code.replace(said, "");
    }
    let (function, rest) = code.split_once("(\"")?;
    let (column, rest) = rest.split_once('"')?;
    // Written with the type, it is what the function for that type would make.
    let typed = "ColumnDef::new_with_type";
    if function == typed {
        let nullable = !rest.contains(".not_null()");
        let rest = rest.replace(".not_null()", "").replace(".null()", "");
        let column_type = columns::between(&rest, ",ColumnType::", ")");
        if let Some(column_type) = column_type
            && let (made, _) = columns::made(column_type, column, nullable, false)
            && !made.starts_with(typed)
        {
            let (_, mut definition) = definition(&made)?;
            definition.unique = unique_key;
            return Some((column.to_owned(), definition));
        }
        let definition = Definition {
            kind: format!("{typed}{rest}"),
            nullable,
            unique: unique_key,
        };
        return Some((column.to_owned(), definition));
    }
    let (function, nullable, uniq) = match (
        function.strip_suffix("_null"),
        function.strip_suffix("_uniq"),
    ) {
        (Some(function), _) => (function, true, false),
        (_, Some(function)) => (function, false, true),
        _ => (function, false, false),
    };
    let function = match function {
        "pk_auto" => "integer",
        "big_pk_auto" => "big_integer",
        "pk_uuid" => "uuid",
        other => other,
    };
    if !columns::is_function(function) {
        return None;
    }
    // The two ways of saying one type.
    let kind = format!("{function}{rest}")
        .replace("custom,\"datetime(6)\")", "timestamp_with_time_zone)")
        .replace("string_len,255)", "string)");
    let definition = Definition {
        kind,
        nullable,
        unique: uniq || unique_key,
    };
    Some((column.to_owned(), definition))
}

#[derive(Default)]
pub(super) struct History {
    /// Whether a migration creates the table.
    pub created: bool,
    /// Every column a migration names.
    pub named: BTreeSet<String>,
    /// The columns defined as the generators do it, and the file that does.
    pub defined: BTreeMap<String, Vec<(Definition, String)>>,
    /// Columns a migration drops, renames, changes or names in SQL: a hand has been at them,
    /// and what they are now is not known.
    pub by_hand: BTreeSet<String>,
    /// The indexes and whether each is unique, by name.
    pub indexes: BTreeMap<String, (Vec<String>, bool)>,
    /// The columns that have a foreign key, and the table it points to.
    pub keys: BTreeMap<String, String>,
    /// The migration that defines columns of the table in a way that does not say which.
    pub unread: Option<String>,
}

pub(super) fn read(changes: &Changes, table: &str) -> Result<History, String> {
    let migrator = changes.read(MIGRATOR)?.unwrap_or_default();
    // In the order of their names, which is the order of their making.
    let mut listed = changes.files_in(FOLDER)?;
    listed.retain(|file| stem(file).is_some_and(|stem| migrator.contains(&format!("{stem}::"))));
    let mut history = History::default();
    for file in listed {
        let (text, parsed) = changes.parse(&file)?;
        let tokens: TokenStream = text
            .trim_start_matches('\u{feff}')
            .parse()
            .map_err(|error| format!("cannot read {file}: {error}"))?;
        let mut walk = Walk {
            table,
            file: &file,
            idens: idens(&parsed),
            history: &mut history,
            loose: false,
        };
        walk.tokens(tokens);
        let loose = walk.loose;
        let quoted = format!("\"{table}\"");
        if loose && text.contains(&quoted) {
            history.unread = Some(file);
        }
    }
    Ok(history)
}

// The `DeriveIden` enums of a file: what each variant is called in the database.
type Idens = BTreeMap<String, BTreeMap<String, String>>;

fn idens(file: &syn::File) -> Idens {
    let derives = |found: &ItemEnum| {
        found.attrs.iter().any(|attr| {
            attr.path().is_ident("derive") && {
                let list = attr.meta.to_token_stream().to_string();
                list.contains("Iden")
            }
        })
    };
    // `#[iden = ".."]` or `#[sea_orm(iden = "..")]`.
    let given = |attrs: &[syn::Attribute]| {
        attrs.iter().find_map(|attr| {
            let code = attr.meta.to_token_stream().to_string();
            let (before, rest) = code.split_once('"')?;
            let value = rest.split_once('"')?.0;
            before.contains("iden").then(|| value.to_owned())
        })
    };
    file.items
        .iter()
        .filter_map(|item| match item {
            Item::Enum(found) if derives(found) => Some(found),
            _ => None,
        })
        .map(|found| {
            let own = found.ident.to_string();
            let variants = found.variants.iter().map(|variant| {
                let name = variant.ident.to_string();
                let called = given(&variant.attrs).unwrap_or_else(|| match name.as_str() {
                    "Table" => given(&found.attrs).unwrap_or_else(|| snake(&own)),
                    _ => snake(&name),
                });
                (name, called)
            });
            let variants = variants.collect();
            (own, variants)
        })
        .collect()
}

// One statement such as `Table::create().table("post").col(..)`, as far as it has been read.
#[derive(Default)]
struct Statement {
    // `Table`, `Index` or `ForeignKey`, and `create`, `alter` and so on.
    of: String,
    does: String,
    table: Option<String>,
    target: Option<String>,
    name: Option<String>,
    unique: bool,
    columns: Vec<String>,
    defines: Vec<TokenStream>,
    by_hand: Vec<String>,
}

struct Walk<'a> {
    table: &'a str,
    file: &'a str,
    idens: Idens,
    history: &'a mut History,
    // Columns are defined somewhere without saying of which table.
    loose: bool,
}

impl Walk<'_> {
    fn tokens(&mut self, tokens: TokenStream) {
        let tokens: Vec<TokenTree> = tokens.into_iter().collect();
        let mut statement = Statement::default();
        let mut back = false;
        for (number, token) in tokens.iter().enumerate() {
            match token {
                // What `down` takes back is not what the table is.
                TokenTree::Ident(word) if word == "fn" => {
                    back =
                        matches!(tokens.get(number + 1), Some(TokenTree::Ident(n)) if n == "down");
                }
                TokenTree::Group(group) if back && group.delimiter() == Delimiter::Brace => {
                    back = false;
                }
                TokenTree::Ident(word)
                    if ["Table", "Index", "ForeignKey"].iter().any(|of| word == of) =>
                {
                    if let Some(TokenTree::Ident(does)) = tokens.get(number + 3) {
                        self.close(std::mem::take(&mut statement));
                        statement.of = word.to_string();
                        statement.does = does.to_string();
                    }
                }
                TokenTree::Ident(method) => {
                    let dot = number > 0
                        && matches!(&tokens[number - 1], TokenTree::Punct(p) if p.as_char() == '.');
                    if dot
                        && let Some(TokenTree::Group(given)) = tokens.get(number + 1)
                        && given.delimiter() == Delimiter::Parenthesis
                    {
                        self.call(&mut statement, &method.to_string(), given.stream());
                    }
                }
                TokenTree::Punct(end) if end.as_char() == ';' => {
                    self.close(std::mem::take(&mut statement));
                }
                TokenTree::Group(group) => self.tokens(group.stream()),
                TokenTree::Literal(literal) => self.sql(&literal.to_string()),
                TokenTree::Punct(_) => {}
            }
        }
        self.close(statement);
    }

    fn call(&self, statement: &mut Statement, method: &str, given: TokenStream) {
        match method {
            "table" => statement.table = self.names(given).into_iter().next(),
            "from" => {
                let mut names = self.names(given).into_iter();
                statement.table = names.next();
                statement.columns.extend(names);
            }
            "to" => statement.target = self.names(given).into_iter().next(),
            "name" => statement.name = self.names(given).into_iter().next(),
            "unique" | "primary" => statement.unique = true,
            "col" if statement.of == "Index" => {
                statement
                    .columns
                    .extend(self.names(given).into_iter().take(1));
            }
            "col" | "add_column" | "add_column_if_not_exists" => statement.defines.push(given),
            "drop_column" | "drop_column_if_exists" | "rename_column" | "modify_column" => {
                statement.by_hand.extend(self.names(given));
            }
            _ => {}
        }
    }

    // The names in an expression: its strings and its `DeriveIden` variants.
    fn names(&self, tokens: TokenStream) -> Vec<String> {
        let tokens: Vec<TokenTree> = tokens.into_iter().collect();
        let mut names = Vec::new();
        for (number, token) in tokens.iter().enumerate() {
            match token {
                TokenTree::Literal(literal) => {
                    let text = literal.to_string();
                    if let Some(text) = text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
                        names.push(text.to_owned());
                    }
                }
                TokenTree::Ident(own) => {
                    if let Some(variants) = self.idens.get(&own.to_string())
                        && let Some(TokenTree::Ident(variant)) = tokens.get(number + 3)
                    {
                        names.extend(variants.get(&variant.to_string()).cloned());
                    }
                }
                TokenTree::Group(group) => names.extend(self.names(group.stream())),
                TokenTree::Punct(_) => {}
            }
        }
        names
    }

    fn close(&mut self, statement: Statement) {
        self.loose |= statement.table.is_none() && !statement.defines.is_empty();
        if statement.table.as_deref() != Some(self.table) {
            return;
        }
        match (statement.of.as_str(), statement.does.as_str()) {
            ("Index", "create") => {
                self.history.named.extend(statement.columns.iter().cloned());
                if let Some(name) = statement.name {
                    let index = (statement.columns, statement.unique);
                    self.history.indexes.insert(name, index);
                }
            }
            ("Index", "drop") => {
                if let Some(name) = statement.name {
                    self.history.indexes.remove(&name);
                }
            }
            ("ForeignKey", "create") => {
                let target = statement.target.unwrap_or_default();
                for column in statement.columns {
                    self.history.named.insert(column.clone());
                    self.history.keys.insert(column, target.clone());
                }
            }
            ("Table", "drop") => *self.history = History::default(),
            ("Table", "create" | "alter") => {
                self.history.created |= statement.does == "create";
                for defines in statement.defines {
                    self.define(defines);
                }
                self.history.named.extend(statement.by_hand.iter().cloned());
                self.history.by_hand.extend(statement.by_hand);
            }
            _ => {}
        }
    }

    // One column of a `create_table` or an `alter_table`.
    fn define(&mut self, tokens: TokenStream) {
        let written = tokens.to_string();
        let column = if let Some((column, definition)) = definition(&written) {
            // Dropped or changed before, it is now what this says.
            self.history.by_hand.remove(&column);
            let found = (definition, self.file.to_owned());
            let defined = self.history.defined.entry(column.clone());
            defined.or_default().push(found);
            Some(column)
        } else {
            self.names(tokens).into_iter().next()
        };
        let Some(column) = column else {
            self.history.unread = Some(self.file.to_owned());
            return;
        };
        // The key SQLite is given with the column.
        if let Some((_, rest)) = written.split_once("REFERENCES") {
            let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
            let target = rest.split(|c| !word(c)).find(|part| !part.is_empty());
            let target = target.unwrap_or_default().to_owned();
            self.history.keys.insert(column.clone(), target);
        }
        self.history.named.insert(column);
    }

    // A statement in SQL that works on the table.
    fn sql(&mut self, literal: &str) {
        let words: Vec<String> = literal
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .filter(|word| !word.is_empty())
            .map(str::to_owned)
            .collect();
        let verb = |verb: &str| words.iter().any(|word| word.eq_ignore_ascii_case(verb));
        let changes_it = verb("table") || verb("index");
        if !literal.contains(' ') || !words.iter().any(|word| word == self.table) || !changes_it {
            return;
        }
        self.history.created |= verb("create") && verb("table");
        self.history.named.extend(words.iter().cloned());
        self.history.by_hand.extend(words);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::scaffold::changes::tests::scratch;

    #[test]
    fn a_column_reads_the_same_when_it_is_too_long_for_one_line() {
        for column in [
            "string_len_null(\"site\", 2048).unique_key().take()",
            "array_null(\"names\", ColumnType::String(StringLen::None)).unique_key().take()",
            "ColumnDef::new_with_type(\"bits\", ColumnType::Bit(None)).not_null().take()",
        ] {
            let broken = format!("\n    {},\n", column.replace(").", ")\n        ."));
            let (one, other) = (definition(column).unwrap(), definition(&broken).unwrap());
            assert_eq!(one.0, other.0);
            assert_eq!(one.1.kind, other.1.kind, "{column}");
            assert_eq!(one.1.nullable, other.1.nullable, "{column}");
            assert_eq!(one.1.unique, other.1.unique, "{column}");
        }
    }

    #[test]
    fn what_migrations_say_of_a_table_is_read() {
        let folder = scratch("history");
        fs::create_dir_all(folder.join(FOLDER)).unwrap();
        fs::write(
            folder.join(MIGRATOR),
            "vec![m1::Migration, m2::Migration]\n",
        )
        .unwrap();
        fs::write(
            folder.join("src/migrations/m1.rs"),
            "fn up() {\n    manager.create_table(Table::create().table(\"post\")\n        \
             .col(pk_auto(\"id\"))\n        .col(string_len_null(\n            \"code\",\n            \
             12,\n        ).unique_key().take())\n        \
             .foreign_key(ForeignKey::create().from(\"post\", \"owner_id\").to(\"user\", \"id\"))\n        \
             .to_owned()).await?;\n    manager.create_table(Table::create().table(\"other\")\n        \
             .col(string(\"elsewhere\")).to_owned()).await\n}\n",
        )
        .unwrap();
        fs::write(
            folder.join("src/migrations/m2.rs"),
            "#[derive(DeriveIden)]\nenum Post {\n    Table,\n    ViewCount,\n}\nfn up() {\n    \
             manager.alter_table(Table::alter().table(Post::Table)\n        \
             .add_column(ColumnDef::new(Post::ViewCount).integer()).to_owned()).await?;\n    \
             manager.create_index(Index::create().name(\"i\").table(Post::Table)\n        \
             .col(Post::ViewCount).unique().to_owned()).await?;\n    \
             db.execute_unprepared(\"ALTER TABLE post ADD extra int\").await\n}\n",
        )
        .unwrap();
        // Not listed, so never applied.
        fs::write(
            folder.join("src/migrations/m3.rs"),
            "fn up() { Table::alter().table(\"post\").add_column(string(\"unlisted\")); }\n",
        )
        .unwrap();

        let history = read(&Changes::start(&folder), "post").unwrap();

        assert!(history.created);
        for column in ["id", "code", "owner_id", "view_count", "extra"] {
            assert!(history.named.contains(column), "{column}");
        }
        for column in ["elsewhere", "unlisted"] {
            assert!(!history.named.contains(column), "{column}");
        }
        let code = &history.defined["code"][0].0;
        assert!(code.kind == "string_len,12)" && code.nullable && code.unique);
        assert!(!history.defined.contains_key("view_count"));
        assert_eq!(history.indexes["i"], (vec!["view_count".to_owned()], true));
        assert_eq!(history.keys["owner_id"], "user");
        assert!(history.by_hand.contains("extra"));
        fs::remove_dir_all(folder).unwrap();
    }
}
