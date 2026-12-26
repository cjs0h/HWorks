//! `make resource`: the entity, and endpoints that create, read, list, update and delete it, each
//! with its tests.

use std::fmt::Write;

use clap::{Args, ValueEnum};

use super::changes::Changes;
use super::columns::Engine;
use super::entity::{self, FIELDS, Id};
use super::fields::{self, Field, Kind, Reference};
use super::names::{self, kebab, pascal, plural};
use super::reader::{self, Entity, Maker};
use super::{FOR_OPEN, chain, manifest, modules, open_to_all};

pub(super) const EXAMPLE: &str = "Example: cargo hworks make resource Post title:string body:text? author:ref:user --public-read";

// What the files of a resource define or hold as modules: an entity of one of these names could
// not be imported next to it.
const RESERVED: &[&str] = &[
    "again",
    "create",
    "delete",
    "finite",
    "gave_way",
    "get",
    "in_a_path",
    "in_calendar",
    "list",
    "refused",
    "said",
    "storable_clock",
    "storable_json",
    "storable_naive",
    "storable_time",
    "test_rows",
    "update",
];

fn reserved(module: &str) -> bool {
    let families = ["each_", "fits_decimal_", "fits_text_"];
    RESERVED.contains(&module) || families.iter().any(|family| module.starts_with(family))
}

#[derive(Args)]
pub(super) struct NewResource {
    #[arg(help = "Name of one row, such as Post or blog_post")]
    name: String,
    #[arg(help = FIELDS)]
    fields: Vec<String>,
    #[arg(long, help = "Open all the endpoints to anonymous users")]
    anonymous: bool,
    #[arg(long, help = "Open get and list to anonymous users")]
    public_read: bool,
    #[arg(
        long,
        help = "Add created_at and updated_at, set in UTC when a row is written"
    )]
    timestamps: bool,
    #[arg(long, value_enum, help = ID)]
    id: Option<Id>,
    #[arg(
        long,
        value_enum,
        value_delimiter = ',',
        help = "Make only these endpoints, such as get,list"
    )]
    only: Vec<Op>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
enum Op {
    Create,
    Get,
    List,
    Update,
    Delete,
}

// The help of `make entity` lists the default itself.
const ID: &str = "Type of `id`: int, bigint and smallint are counted by the database, uuid is made \
                  by the entity, string is given by the client on create [default: int]";

impl Op {
    const ALL: [Self; 5] = [
        Self::Create,
        Self::Get,
        Self::List,
        Self::Update,
        Self::Delete,
    ];

    fn module(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Get => "get",
            Self::List => "list",
            Self::Update => "update",
            Self::Delete => "delete",
        }
    }
}

pub(super) fn plan(args: &NewResource, changes: &mut Changes) -> Result<(), String> {
    let name = names::name(&args.name)?;
    if reserved(&name.snake) {
        return Err(format!(
            "{:?} cannot name a resource: its files use that name for something else",
            args.name
        ));
    }
    entity::require_database(changes, "make resource")?;
    let calls = chain::app_calls(changes)?
        .filter(|calls| calls.contains("database"))
        .ok_or_else(|| {
            format!(
                "make resource needs `fn app() -> App` with a `.database(..)` in {}",
                changes.project.root
            )
        })?;
    // The one path the application takes by itself that a name can also give.
    if calls.contains("openapi") && kebab(&plural(&name.snake)) == "docs" {
        return Err(format!(
            "{:?} cannot name a resource: its endpoints would be at /docs, where the \
             documentation of the API is",
            args.name
        ));
    }
    let mut ops = if args.only.is_empty() {
        Op::ALL.to_vec()
    } else {
        args.only.clone()
    };
    ops.sort();
    ops.dedup();

    let entity = entity_of(args, &name.snake, changes)?;
    for field in &entity.fields {
        if let Some(target) = field.target()
            && reserved(target)
        {
            return Err(format!(
                "field `{}`: the files of a resource use the name `{target}` for something else",
                field.column()
            ));
        }
    }
    let folder = plural(&name.snake);
    let resource = Resource {
        route: format!("/{}", kebab(&folder)),
        plural: pascal(&folder),
        pascal: name.pascal,
        anonymous: args.anonymous,
        public_read: args.public_read,
        ops,
        parents: parents_of(changes, &entity)?,
        entity,
    };

    // Before the tests are written, which give the application a secret when it asks for one.
    let closed = resource.closed();
    if closed {
        chain::require_sign_in(changes)?;
    }
    let path = ["features", &folder];
    let module = resource.module(changes)?;
    modules::add_folder(changes, &path, module)?;
    for &op in &resource.ops {
        let content = resource.endpoint(op);
        modules::add(changes, &["features", &folder, op.module()], content)?;
    }

    resource.left_to_do(changes);
    if closed {
        changes.note(
            "the endpoints that need a signed-in user let every such user at every row: narrow \
             them in `configure`, for example with `c.roles([\"admin\"])`",
        );
    }
    Ok(())
}

// The entity that is there, or a new one from the fields, which is written. Either way its table
// is seen to.
fn entity_of(args: &NewResource, module: &str, changes: &mut Changes) -> Result<Entity, String> {
    let file = reader::file(module);
    let there = changes.exists(&file)?;
    let given = !args.fields.is_empty() || args.timestamps || args.id.is_some();
    if !there && args.fields.is_empty() {
        return Err(format!(
            "give the fields as name:type: there is no {file} yet"
        ));
    }
    let entity = if given {
        let fields = fields::parse(&args.fields)?;
        let entity = entity::build(
            changes,
            module,
            fields,
            args.timestamps,
            args.id.unwrap_or(Id::Int),
        )?;
        // The file of a killed run, or of the same command, is what the fields ask for.
        if there && !entity::written(changes, &entity)? {
            return Err(format!(
                "{file} exists and says what a row holds: give no fields, no --timestamps and no --id"
            ));
        }
        entity
    } else {
        let entity = reader::read(changes, module)?;
        if let Some(why) = &entity.hooked {
            return Err(why.clone());
        }
        entity
    };
    let secret = entity
        .fields
        .iter()
        .map(Field::column)
        .chain(entity.hidden.iter().cloned())
        .find(|name| secret(name) || entity.hidden.contains(name));
    if let Some(field) = secret {
        return Err(format!(
            "field `{field}` is not for every caller, and a resource would send it to them: write \
             these endpoints by hand"
        ));
    }
    // A name alone, which no other file of the project can be told how to import.
    if let Some(field) = entity.columns().find(|field| !field.is_nameable()) {
        return Err(format!(
            "field `{}` of {file} has a type the generator does not know",
            field.column()
        ));
    }
    named_by_id(&entity)?;
    for engine in manifest::engines(changes)? {
        for field in entity.columns() {
            let unread = field.unread(engine);
            // Without digits a decimal takes any number, of which SQLite keeps 15.
            let rounded = engine == Engine::Sqlite
                && field.kind == Kind::Decimal
                && field.own.is_none()
                && field.exact_digits().is_none();
            let rounded = rounded.then(|| {
                "SQLite keeps 15 digits of a decimal, so say how many it has, with column_type = \
                 \"Decimal(Some((16, 4)))\""
                    .to_owned()
            });
            if let Some(why) = unread.or(rounded) {
                return Err(format!(
                    "{}: field `{}`: {why}",
                    entity.place(&field.table_column()),
                    field.column()
                ));
            }
        }
    }
    if entity.fields.is_empty() {
        return Err(format!("{file} has no field to create or change"));
    }
    if given {
        entity::write(changes, &entity)?;
    } else {
        entity::table_of(changes, &entity)?;
    }
    Ok(entity)
}

fn secret(name: &str) -> bool {
    ["password", "passwd", "secret", "token"]
        .iter()
        .any(|word| name.contains(word))
        || name == "hash"
        || name.ends_with("_hash")
}

// The endpoints name a row by its `id`, which is part of their path.
fn named_by_id(entity: &Entity) -> Result<(), String> {
    let why = match entity.id() {
        None => "its primary key has several columns".to_owned(),
        Some(id) if id.column() != "id" => {
            format!("its primary key is called `{}`, not `id`", id.column())
        }
        Some(id) if !id.fits_a_path() => {
            format!("its `id` is a `{}`", id.rust_type())
        }
        Some(_) => return Ok(()),
    };
    Err(format!(
        "{} has a table, but {why}, for which no endpoints are generated: write them by hand",
        reader::file(&entity.module)
    ))
}

// An entity whose rows the tests need before they can insert theirs.
struct Parent {
    entity: Entity,
    rows: u32,
}

fn parents_of(changes: &Changes, entity: &Entity) -> Result<Vec<Parent>, String> {
    let mut parents = Vec::new();
    // Three rows of the resource are enough for any test.
    gather(
        changes,
        entity,
        3,
        &mut parents,
        &mut vec![entity.module.clone()],
    )?;
    Ok(parents)
}

// Adds what `rows` rows of `entity` point to, what that points to first.
fn gather(
    changes: &Changes,
    entity: &Entity,
    rows: u32,
    parents: &mut Vec<Parent>,
    trail: &mut Vec<String>,
) -> Result<(), String> {
    for field in entity.key.iter().chain(&entity.fields) {
        let Kind::Ref(reference) = &field.kind else {
            continue;
        };
        let module = &reference.entity;
        // An optional reference is left empty, unless each row needs a value of its own.
        if field.optional && !field.unique {
            continue;
        }
        let cannot = |why: &str| {
            Err(format!(
                "cannot write tests for the reference `{}`: {why}",
                field.column()
            ))
        };
        if trail.contains(module) {
            if field.optional {
                continue;
            }
            return cannot("it is required and leads back to itself");
        }
        let needed = if differs(entity, field) { rows } else { 1 };
        if parents
            .iter()
            .any(|p| p.entity.module == *module && p.rows >= needed)
        {
            continue;
        }
        let target = reader::read(changes, module)?;
        if !points_to_key(reference, &target) {
            return cannot(&format!("`{module}.{}` is no primary key", reference.to));
        }
        if let Some(field) = target.columns().find(|field| !field.is_nameable()) {
            return cannot(&format!(
                "the field `{}` of `{module}` has a type the generator does not know",
                field.column()
            ));
        }
        trail.push(module.clone());
        gather(changes, &target, needed, parents, trail)?;
        trail.pop();
        match parents.iter_mut().find(|p| p.entity.module == *module) {
            Some(parent) => parent.rows = parent.rows.max(needed),
            None => parents.push(Parent {
                entity: target,
                rows: needed,
            }),
        }
    }
    Ok(())
}

fn points_to_key(reference: &Reference, target: &Entity) -> bool {
    target.id().is_some_and(|id| id.column() == reference.to)
}

// Whether rows must differ in the field, alone or with others.
fn differs(entity: &Entity, field: &Field) -> bool {
    let is_key = |key: &Field| key.column() == field.column();
    field.is_keyed() || entity.key.iter().any(is_key)
}

// The function of `test_rows` that gives a value nothing here can make up.
fn by_hand(entity: &Entity, field: &Field) -> String {
    format!("value_of_{}_{}", entity.module, field.column())
}

// Where a test names such a function from.
const HERE: &str = "";
const ELSEWHERE: &str = "test_rows::";

// The value of a field in row `n`, or `None` where the row leaves it empty.
fn value(entity: &Entity, field: &Field, n: u32, from: &str) -> Option<String> {
    let itself = field.target() == Some(&entity.module);
    let n = match &field.kind {
        Kind::Ref(_) if field.optional && (!field.unique || itself) => return None,
        Kind::Ref(_) if !differs(entity, field) => 1,
        _ => n,
    };
    let is_id = entity.key.iter().any(|key| key.column() == field.column());
    let made = if is_id {
        field.id_sample(n)
    } else {
        field.sample(n)
    };
    match made {
        None if field.optional && !field.unique => None,
        None => Some(format!("{from}{}({n})", by_hand(entity, field))),
        made => made,
    }
}

// The fields of a row that need such a function.
fn unmade(entity: &Entity) -> impl Iterator<Item = &Field> {
    let called = |field: &Field| {
        value(entity, field, 1, HERE).is_some_and(|value| value.starts_with("value_of_"))
    };
    set(entity).filter(move |field| called(field))
}

// The fields a row is inserted with: the key too, unless the database makes it.
fn set(entity: &Entity) -> impl Iterator<Item = &Field> {
    let key = match entity.maker {
        Maker::Database => &[],
        Maker::Entity | Maker::Caller => entity.key.as_slice(),
    };
    key.iter().chain(&entity.fields)
}

// As a field of an `Option<T>` or a `T` holds it.
fn held(field: &Field, value: Option<String>) -> String {
    match value {
        Some(value) if field.optional => format!("Some({value})"),
        Some(value) => value,
        None => "None".to_owned(),
    }
}

// The rest of an `ActiveModel` that sets `set` and the fields, when there is one.
fn rest(entity: &Entity, id: bool) -> &'static str {
    match id && !entity.timestamps && entity.server.is_empty() {
        true => "",
        false => "..Default::default()\n",
    }
}

fn row(entity: &Entity, n: u32) -> String {
    let mut lines = String::new();
    for field in set(entity) {
        let value = held(field, value(entity, field, n, HERE));
        let _ = writeln!(lines, "{}: Set({value}),", field.column());
    }
    format!(
        "{}::ActiveModel {{\n{lines}{}}}",
        entity.module,
        rest(entity, entity.maker != Maker::Database)
    )
}

fn imports<'a>(fields: impl IntoIterator<Item = &'a Field>, timestamps: bool) -> String {
    let mut types: Vec<&str> = fields.into_iter().filter_map(Field::import).collect();
    if timestamps {
        types.push("DateTimeUtc");
    }
    types.sort_unstable();
    types.dedup();
    if types.is_empty() {
        String::new()
    } else {
        format!(
            "use hworks::sea_orm::entity::prelude::{{{}}};\n",
            types.join(", ")
        )
    }
}

// The rule for what a database would not give back as it was sent, or would refuse with an error
// of its own: the function of the module, and what it says of a value it refuses.
fn rule(field: &Field) -> Option<(String, &'static str)> {
    if field.own.is_some() {
        return None;
    }
    if let Some(longest) = field.longest_item() {
        return Some((
            format!("fits_text_{longest}"),
            "holds an empty or a too long text, or is too large",
        ));
    }
    if let Kind::Array(item) = &field.kind {
        let (function, message) = rule_of(item)?;
        return Some((format!("each_{function}"), message));
    }
    if field.kind == Kind::Decimal {
        let (whole, scale) = field.exact_digits()?;
        return Some((format!("fits_decimal_{whole}_{scale}"), "too many digits"));
    }
    rule_of(&field.kind).map(|(function, message)| (function.to_owned(), message))
}

fn rule_of(kind: &Kind) -> Option<(&'static str, &'static str)> {
    Some(match kind {
        Kind::Real => ("finite", "too large"),
        Kind::Date => ("in_calendar", "year out of range"),
        Kind::Datetime => (
            "storable_time",
            "must be from 1970 to 2106, to the microsecond",
        ),
        Kind::Timestamp => (
            "storable_naive",
            "must be in the years 1 to 9999, to the microsecond",
        ),
        Kind::Time => ("storable_clock", "must be to the microsecond"),
        Kind::Json | Kind::Jsonb => ("storable_json", "holds a NUL, or is too deep or too large"),
        _ => return None,
    })
}

fn column_rule(field: &Field) -> Option<String> {
    rule(field).map(|(function, message)| {
        format!("#[validate(custom(function = super::{function}, message = \"{message}\"))]")
    })
}

// A value the rule of `rule` refuses.
fn too_much(field: &Field) -> Option<String> {
    rule(field)?;
    if field.longest_item().is_some() {
        return Some("vec![String::new()]".to_owned());
    }
    match &field.kind {
        Kind::Array(item) => Some(format!("vec![{}]", beyond(item)?)),
        Kind::Decimal => {
            let (_, scale) = field.exact_digits()?;
            let value = format!("0.{}1", "0".repeat(scale as usize));
            Some(format!("\"{value}\".parse().unwrap()"))
        }
        kind => beyond(kind),
    }
}

fn beyond(kind: &Kind) -> Option<String> {
    let value = match kind {
        Kind::Date => "+10000-01-01",
        Kind::Datetime => "1969-12-31T23:59:59Z",
        Kind::Timestamp => "+10000-01-01T00:00:00",
        Kind::Time => "03:04:05.1234567",
        Kind::Json | Kind::Jsonb => {
            return Some("hworks::serde_json::json!([\"\\0\"])".to_owned());
        }
        // JSON has no number that is too large, only one that is read as such.
        _ => return None,
    };
    Some(format!("\"{value}\".parse().unwrap()"))
}

// The functions of the rules of the fields, each once.
fn rules(fields: &[Field]) -> String {
    let mut code = String::new();
    let mut written: Vec<String> = Vec::new();
    for field in fields {
        let Some((function, _)) = rule(field) else {
            continue;
        };
        if written.contains(&function) {
            continue;
        }
        if let Some(longest) = field.longest_item() {
            let _ = write!(
                code,
                "\n// A list reads many rows at once, so all the texts of one are bounded \
                 together.\nfn {function}(values: &[String]) -> Result<(), ValidationError> {{\n\
                 let fits = |value: &String| (1..={longest}).contains(&value.chars().count());\n\
                 if values.iter().all(fits) && values.iter().map(String::len).sum::<usize>() <= \
                 65_535 {{\nOk(())\n}} else {{\nErr(ValidationError::new(\"text\"))\n}}\n}}\n"
            );
            written.push(function);
            continue;
        }
        let kind = match &field.kind {
            Kind::Array(item) => {
                let each = function.trim_start_matches("each_");
                let _ = write!(
                    code,
                    "\nfn {function}(values: &[{}]) -> Result<(), ValidationError> {{\n\
                     values.iter(){copied}.try_for_each({each})\n}}\n",
                    item.rust(),
                    // A rule takes a number itself.
                    copied = match **item {
                        Kind::Real => ".copied()",
                        _ => "",
                    },
                );
                written.push(function.clone());
                if written.iter().any(|written| written == each) {
                    continue;
                }
                written.push(each.to_owned());
                item
            }
            kind => {
                written.push(function.clone());
                kind
            }
        };
        match kind {
            Kind::Decimal => {
                let Some((whole, scale)) = field.exact_digits() else {
                    continue;
                };
                let why = match field.digits().0 {
                    ..=16 => "SQLite gives 15 digits back as they were",
                    _ => "The digits of the column",
                };
                let ten = if whole > 18 { "10_i128" } else { "10_i64" };
                let _ = write!(
                    code,
                    "\n// {why}: {whole} before the point here.\n\
                     fn {function}(value: &Decimal) -> Result<(), ValidationError> {{\n\
                     let limit = Decimal::from({ten}.pow({whole}));\n\
                     if value.round_dp({scale}) == *value && *value > -limit && *value < limit {{\n\
                     Ok(())\n}} else {{\nErr(ValidationError::new(\"decimal\"))\n}}\n}}\n"
                );
            }
            Kind::Real => code.push_str(FINITE),
            Kind::Date => code.push_str(IN_CALENDAR),
            Kind::Datetime => code.push_str(STORABLE_TIME),
            Kind::Timestamp => code.push_str(STORABLE_NAIVE),
            Kind::Time => code.push_str(STORABLE_CLOCK),
            Kind::Json | Kind::Jsonb => {
                code.push('\n');
                code.push_str(STORABLE_JSON);
            }
            // No other field has a rule.
            _ => {}
        }
    }
    code
}

const IN_A_PATH: &str = "
// Characters that a path holds as they are, and not dots alone, which lead to another path.
fn in_a_path(id: &str) -> Result<(), ValidationError> {
    let plain = |c: char| c.is_ascii_alphanumeric() || \"-_.~\".contains(c);
    if id.chars().all(plain) && id.contains(|c: char| c != '.') {
        Ok(())
    } else {
        Err(ValidationError::new(\"path\"))
    }
}
";

const FINITE: &str = "
// A number of JSON may be one an `f32` holds only as infinity.
fn finite(value: f32) -> Result<(), ValidationError> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(ValidationError::new(\"number\"))
    }
}
";

const IN_CALENDAR: &str = "
fn in_calendar(value: &Date) -> Result<(), ValidationError> {
    if (1..=9999).contains(&value.year()) {
        Ok(())
    } else {
        Err(ValidationError::new(\"year\"))
    }
}
";

const STORABLE_TIME: &str = "
// What every database gives back as it was: MariaDB takes no time before 1970 or after the
// seconds an u32 counts, and no database keeps a leap second or more than six digits.
fn storable_time(value: &DateTimeUtc) -> Result<(), ValidationError> {
    let nanos = value.timestamp_subsec_nanos();
    if u32::try_from(value.timestamp()).is_ok()
        && nanos < 1_000_000_000
        && nanos.is_multiple_of(1_000)
    {
        Ok(())
    } else {
        Err(ValidationError::new(\"time\"))
    }
}
";

const STORABLE_NAIVE: &str = "
// What every database gives back as it was: none keeps a leap second or more than six digits.
fn storable_naive(value: &DateTime) -> Result<(), ValidationError> {
    let nanos = value.nanosecond();
    if (1..=9999).contains(&value.year()) && nanos < 1_000_000_000 && nanos.is_multiple_of(1_000) {
        Ok(())
    } else {
        Err(ValidationError::new(\"time\"))
    }
}
";

const STORABLE_CLOCK: &str = "
// No database keeps a leap second or more than six digits.
fn storable_clock(value: &Time) -> Result<(), ValidationError> {
    let nanos = value.nanosecond();
    if nanos < 1_000_000_000 && nanos.is_multiple_of(1_000) {
        Ok(())
    } else {
        Err(ValidationError::new(\"time\"))
    }
}
";

const STORABLE_JSON: &str = include_str!("templates/storable_json.tmpl");

// What a write that failed goes through, the same for each resource.
const AFTER_A_WRITE: &str = "
// The database's own code and message.
fn said(error: &DbErr) -> (String, String) {
    let (DbErr::Exec(RuntimeErr::SqlxError(error)) | DbErr::Query(RuntimeErr::SqlxError(error))) =
        error
    else {
        return Default::default();
    };
    error.as_database_error().map_or_else(Default::default, |error| {
        let code = error.code().unwrap_or_default().into_owned();
        (code, error.message().to_owned())
    })
}

// Whether another request was in the way: a deadlock, a serialization failure or a busy database.
fn gave_way(error: &DbErr) -> bool {
    let (code, message) = said(error);
    let codes = [\"40001\", \"40P01\", \"55P03\", \"5\", \"6\", \"261\", \"262\", \"517\", \"773\"];
    codes.contains(&code.as_str())
        || message.starts_with(\"Lock wait timeout\")
        || message.starts_with(\"Record has changed\")
}

// Whether to try a write once more, after the wait that takes.
pub(super) async fn again(error: &DbErr, tries: &mut u32) -> bool {
    *tries += 1;
    let again = *tries < 6 && gave_way(error);
    if again {
        tokio::time::sleep(Duration::from_millis(5 << *tries)).await;
    }
    again
}
";

struct Resource {
    entity: Entity,
    pascal: String,
    plural: String,
    route: String,
    anonymous: bool,
    public_read: bool,
    ops: Vec<Op>,
    parents: Vec<Parent>,
}

impl Resource {
    fn has(&self, op: Op) -> bool {
        self.ops.contains(&op)
    }

    fn open(&self, op: Op) -> bool {
        self.anonymous || (self.public_read && matches!(op, Op::Get | Op::List))
    }

    fn responds(&self) -> bool {
        self.ops.iter().any(|&op| op != Op::Delete)
    }

    fn writes(&self) -> bool {
        self.has(Op::Create) || self.has(Op::Update) || self.has(Op::Delete)
    }

    // The primary key; `named_by_id` has seen that there is one.
    fn id(&self) -> &Field {
        &self.entity.key[0]
    }

    // Whether the client gives a new row its id.
    fn given_id(&self) -> bool {
        self.entity.maker == Maker::Caller && self.id().kind != Kind::Uuid
    }

    // Whether a request holds an id that is text.
    fn text_id(&self) -> bool {
        let named = |&op: &Op| op != Op::List && (op != Op::Create || self.given_id());
        self.id().kind == Kind::String && self.ops.iter().any(named)
    }

    // `pub id: ..,` in a request, with its rules.
    fn id_field(&self) -> String {
        let id = self.id();
        let mut lines = String::new();
        if let Some(rule) = id.validation() {
            let _ = writeln!(lines, "{rule}");
        }
        if id.kind == Kind::String {
            lines.push_str(
                "#[validate(custom(function = super::in_a_path, message = \"may hold only \
                 letters, digits and `-_.~`\"))]\n",
            );
        }
        let _ = writeln!(lines, "pub id: {},", id.rust_type());
        lines
    }

    // The id `n` in a test.
    fn id_value(&self, n: u32) -> String {
        self.id().id_sample(n).unwrap_or_default()
    }

    // An id no row of a test has.
    fn no_id(id: &Field) -> Option<String> {
        let small = matches!(&id.kind, Kind::Other(rust) if ["i8", "u8"].contains(&rust.as_str()));
        id.id_sample(if small { 99 } else { 999 })
    }

    // The id of a row that the test uses again.
    fn kept_id(&self, row: &str) -> String {
        match self.id().is_copy() {
            true => format!("{row}.id"),
            false => format!("{row}.id.clone()"),
        }
    }

    // The unique field a test can collide on: one that each row fills.
    fn unique(&self) -> Option<&Field> {
        self.entity
            .fields
            .iter()
            .find(|field| field.unique && value(&self.entity, field, 1, HERE).is_some())
    }

    // A reference a test can break, with the id of a row that is not there.
    fn reference(&self) -> Option<(&Field, String)> {
        self.entity
            .fields
            .iter()
            .find_map(|field| match &field.kind {
                Kind::Ref(reference) => Some((field, Self::no_id(&reference.id)?)),
                _ => None,
            })
    }

    // What only the developer can add before the project compiles and its tests pass.
    fn left_to_do(&self, changes: &mut Changes) {
        let mut types: Vec<&str> = self
            .entity
            .fields
            .iter()
            .chain(&self.entity.server)
            .filter_map(|field| field.own.as_ref())
            .filter(|own| !own.ready)
            .map(|own| own.path.as_str())
            .collect();
        types.sort_unstable();
        types.dedup();
        for path in types {
            changes.next_step(format!(
                "add `#[dto]` to `{path}`: a request and a response hold it"
            ));
        }
        for entity in self.rows_of() {
            for field in unmade(entity) {
                changes.next_step(format!(
                    "fill in `{}` in src/features/{}/mod.rs: the tests need values of `{}`, which \
                     cannot be told from the type",
                    by_hand(entity, field),
                    plural(&self.entity.module),
                    field.rust_type()
                ));
            }
        }
    }

    // The entities the tests insert rows of.
    fn rows_of(&self) -> impl Iterator<Item = &Entity> {
        let parents = self.parents.iter().map(|parent| &parent.entity);
        parents.chain([&self.entity])
    }

    fn closed(&self) -> bool {
        self.ops.iter().any(|&op| !self.open(op))
    }

    // `src/features/<plural>/mod.rs`.
    fn module(&self, changes: &mut Changes) -> Result<String, String> {
        let entity = &self.entity;
        let module = &entity.module;
        let response = format!("{}Response", self.pascal);
        let mut top = String::new();
        if self.responds() || self.writes() {
            let _ = writeln!(
                top,
                "use hworks::prelude::*;\nuse crate::entities::{module};"
            );
        }
        if self.responds() {
            top.push_str(&imports(entity.columns(), entity.timestamps));
        }
        if self.writes() {
            top.push_str(
                "use hworks::http::StatusCode;\nuse hworks::sea_orm::{DbErr, RuntimeErr};\n\
                 use std::time::Duration;\n",
            );
            let mut targets: Vec<&str> = entity
                .fields
                .iter()
                .filter_map(Field::target)
                .filter(|target| target != module)
                .collect();
            targets.sort_unstable();
            targets.dedup();
            for target in targets {
                let _ = writeln!(top, "use crate::entities::{target};");
            }
        }
        // Only a request has rules.
        let checked = self.has(Op::Create) || self.has(Op::Update);
        let ruled = |functions: &[&str]| {
            let named = |(function, _): (String, _)| {
                functions.contains(&function.trim_start_matches("each_"))
            };
            checked && entity.fields.iter().filter_map(rule).any(named)
        };
        if self.text_id() || checked && entity.fields.iter().any(|field| rule(field).is_some()) {
            top.push_str("use hworks::ValidationError;\n");
        }
        let traits: Vec<&str> = [
            ("Datelike", ruled(&["in_calendar", "storable_naive"])),
            ("Timelike", ruled(&["storable_naive", "storable_clock"])),
        ]
        .into_iter()
        .filter_map(|(name, used)| used.then_some(name))
        .collect();
        if !traits.is_empty() {
            let _ = writeln!(top, "use hworks::chrono::{{{}}};", traits.join(", "));
        }
        let mut code = top;
        code.push('\n');
        for op in &self.ops {
            let _ = writeln!(code, "pub mod {};", op.module());
        }
        if self.responds() {
            let _ = write!(code, "\n#[response]\npub struct {response} {{\n");
            let mut names = Vec::new();
            for field in entity.columns() {
                if let Some(schema) = field.schema() {
                    let _ = writeln!(code, "{schema}");
                }
                let _ = writeln!(code, "pub {}: {},", field.column(), field.rust_type());
                names.push(field.column());
            }
            if entity.timestamps {
                for name in ["created_at", "updated_at"] {
                    let _ = writeln!(code, "pub {name}: DateTimeUtc,");
                    names.push(name.to_owned());
                }
            }
            let _ = write!(
                code,
                "}}\n\nimpl From<{module}::Model> for {response} {{\n\
                 fn from(model: {module}::Model) -> Self {{\nSelf {{\n"
            );
            for name in &names {
                let _ = writeln!(code, "{name}: model.{name},");
            }
            code.push_str("}\n}\n}\n");
        }
        if self.text_id() {
            code.push_str(IN_A_PATH);
        }
        if checked {
            code.push_str(&rules(&entity.fields));
        }
        if self.writes() {
            code.push_str(AFTER_A_WRITE);
            code.push_str(&self.refused());
        }
        code.push_str(&self.rows(changes)?);
        Ok(code)
    }

    // Says why a write failed, asked only after it did, so the database stays the one that
    // decides and the same code serves every engine.
    fn refused(&self) -> String {
        let module = &self.entity.module;
        let mut code = format!(
            "\n// What a write of `row` that failed answers. 404 is a row that is gone; 409 is \
             one another\n// request was changing or a value that is taken; 422 is a row that is \
             not there; 400 is a value\n// the column cannot hold. Anything else is `error`, an \
             internal one.\n\
             pub(super) async fn refused(\ndb: &Db,\nrow: {module}::ActiveModel,\n\
             error: DbErr,\n) -> Result<ApiError> {{\n\
             let lost = matches!(error, DbErr::RecordNotUpdated | DbErr::RecordNotFound(_));\n\
             if lost || gave_way(&error) {{\n\
             if let Unchanged(id) = &row.id\n\
             && {module}::Entity::find_by_id({id}).count(db).await? == 0\n{{\n\
             return Ok(ApiError::not_found());\n}}\n\
             return Ok(ApiError::conflict(\"another request was in the way: try again\"));\n}}\n\
             if error.sql_err().is_some() {{\n",
            id = self.id().owned("id"),
        );
        let checks = self.has(Op::Create) || self.has(Op::Update);
        let fields = if checks {
            self.entity.fields.as_slice()
        } else {
            &[]
        };
        let given_id = self.has(Op::Create) && self.given_id();
        let named = |field: &Field| field.unique || field.target().is_some();
        if given_id || fields.iter().any(named) {
            code.push_str(
                "let on_field = |status, field: &str, message: &str| {\n\
                 let mut errors = FieldErrors::new();\nerrors.add(field, message);\n\
                 ApiError::new(status, message).with_errors(errors)\n};\n",
            );
        }
        if given_id {
            let _ = write!(
                code,
                "if let Set(id) = &row.id\n\
                 && {module}::Entity::find_by_id({id}).count(db).await? > 0\n{{\n\
                 return Ok(on_field(StatusCode::CONFLICT, \"id\", \"is taken\"));\n}}\n",
                id = self.id().owned("id"),
            );
        }
        if fields.iter().any(|field| field.unique) {
            let _ = write!(
                code,
                "let others = || {{\nlet rows = {module}::Entity::find();\n\
                 match &row.id {{\n\
                 Unchanged(id) => rows.filter({module}::Column::{variant}.ne({id})),\n\
                 _ => rows,\n}}\n}};\n",
                variant = self.id().variant(),
                id = self.id().owned("id"),
            );
        }
        for field in fields {
            let column = field.column();
            let bound = if field.optional {
                "Some(Some(value))"
            } else {
                "Some(value)"
            };
            let compared = field.owned("value");
            if field.unique {
                let variant = field.variant();
                let _ = write!(
                    code,
                    "if let {bound} = row.{column}.try_as_ref()\n\
                     && others().filter({module}::Column::{variant}.eq({compared})).count(db)\
                     .await? > 0\n{{\n\
                     return Ok(on_field(StatusCode::CONFLICT, \"{column}\", \"is taken\"));\n}}\n"
                );
            }
            if let Some(target) = field.target() {
                let _ = write!(
                    code,
                    "if let {bound} = row.{column}.try_as_ref()\n\
                     && {target}::Entity::find_by_id({compared}).count(db).await? == 0\n{{\n\
                     return Ok(on_field(\nStatusCode::UNPROCESSABLE_ENTITY,\n\"{column}\",\n\
                     \"does not exist\",\n));\n}}\n"
                );
            }
        }
        code.push_str(
            "return Ok(ApiError::conflict(\"other rows do not allow this\"));\n}\n\
             let (code, message) = said(&error);\n\
             // Data a column cannot hold: SQL class 22, SQLite's \"too big\", a text MySQL cannot\n\
             // keep and a check of the column.\n\
             if code.len() == 5 && code.starts_with(\"22\")\n\
             || [\"18\", \"275\", \"23514\"].contains(&code.as_str())\n\
             || [\"Incorrect \", \"CONSTRAINT \", \"Check constraint \"]\n\
             .iter()\n.any(|start| message.starts_with(start))\n{\n\
             return Ok(ApiError::new(\nStatusCode::BAD_REQUEST,\n\"a value cannot be stored\",\n));\n\
             }\nOk(error.into())\n}\n",
        );
        code
    }

    // The rows the tests of the endpoints share. Only what they use is written.
    fn rows(&self, changes: &mut Changes) -> Result<String, String> {
        let entity = &self.entity;
        let module = &entity.module;
        let first = self.has(Op::Get)
            || self.has(Op::List)
            || self.has(Op::Update)
            || self.has(Op::Delete)
            || self.unique().is_some();
        let second = self.has(Op::List) || (self.has(Op::Update) && self.unique().is_some());

        let mut used: Vec<&str> = self
            .parents
            .iter()
            .map(|parent| parent.entity.module.as_str())
            .collect();
        if first {
            used.push(module);
        }
        used.sort_unstable();
        used.dedup();
        let mut code = String::from("\n#[cfg(test)]\nmod test_rows {\nuse hworks::prelude::*;\n");
        if !used.is_empty() {
            let _ = writeln!(code, "use crate::entities::{{{}}};", used.join(", "));
        }
        let app = chain::test_app(changes, &[], self.closed())?;
        let _ = write!(code, "\n// The application over an empty database");
        if !self.parents.is_empty() {
            code.push_str(" that holds what the rows point to");
        }
        code.push_str(".\npub(super) async fn app() -> TestApp {\n");
        if self.parents.is_empty() {
            // Nothing to insert: the statement is the whole body.
            let made = app.trim_start().trim_start_matches("let app = ");
            let _ = write!(code, "{}\n}}\n", made.trim_end_matches(';'));
        } else {
            let _ = writeln!(code, "{app}\nlet db = app.services().get::<Db>().unwrap();");
        }
        for parent in &self.parents {
            for n in 1..=parent.rows {
                let entity = &parent.entity;
                let row = match set(entity).next() {
                    None => format!("{}::ActiveModel::default()", entity.module),
                    Some(_) => row(entity, n),
                };
                let _ = writeln!(code, "{row}\n.insert(&db)\n.await\n.unwrap();");
            }
        }
        if !self.parents.is_empty() {
            code.push_str("app\n}\n");
        }
        if first {
            let _ = write!(
                code,
                "\npub(super) async fn insert(app: &TestApp, row: {module}::ActiveModel) -> \
                 {module}::Model {{\n\
                 row.insert(&app.services().get::<Db>().unwrap())\n.await\n.unwrap()\n}}\n\n\
                 pub(super) fn first() -> {module}::ActiveModel {{\n{}\n}}\n",
                row(entity, 1)
            );
        }
        if second {
            let _ = write!(
                code,
                "\npub(super) fn second() -> {module}::ActiveModel {{\n{}\n}}\n",
                row(entity, 2)
            );
        }
        for entity in self.rows_of() {
            for field in unmade(entity) {
                let (name, column) = (by_hand(entity, field), field.column());
                let plain = Field {
                    optional: false,
                    ..field.clone()
                };
                let _ = write!(
                    code,
                    "\n// Give each `n` a value of its own.\n\
                     pub(super) fn {name}(n: u32) -> {} {{\n\
                     panic!(\"the tests need a value for `{column}` in row {{n}}: write it here\")\n\
                     }}\n",
                    plain.rust_type()
                );
            }
        }
        code.push_str("}\n");
        Ok(code)
    }

    fn endpoint(&self, op: Op) -> String {
        let code = match op {
            Op::Create => self.create(),
            Op::Get => self.get(),
            Op::List => self.list(),
            Op::Update => self.update(),
            Op::Delete => self.delete(),
        };
        match self.open(op) {
            true => format!("{FOR_OPEN}{code}"),
            false => code,
        }
    }

    fn configure(&self, op: Op, method: &str, path: &str) -> String {
        let access = if self.open(op) {
            open_to_all(method)
        } else {
            String::new()
        };
        format!("fn configure(c: &mut Config<Self>) {{\nc.{method}(\"{path}\"){access};\n}}\n")
    }

    // The application of a test, signed in where the endpoint asks for it.
    fn signed(&self, op: Op) -> &'static str {
        if self.open(op) {
            "test_rows::app().await"
        } else {
            "test_rows::app()\n.await\n.as_user(Principal::new(\"u1\"))"
        }
    }

    fn id_path(&self) -> String {
        format!("{}/{{id}}", self.route)
    }

    // What a test reads back of row `n`: a field that is easily compared, else the id.
    fn read_back(&self, n: u32, id: impl FnOnce() -> String) -> String {
        let numbers = [Kind::Smallint, Kind::Int, Kind::Bigint];
        let texts = [Kind::String, Kind::Text, Kind::Email, Kind::Url];
        let found = self.entity.fields.iter().find_map(|field| {
            let number = numbers.contains(&field.kind);
            let plain = field.own.is_none() && (number || texts.contains(&field.kind));
            Some((field, number, field.sample(n).filter(|_| plain)?))
        });
        let Some((field, number, sample)) = found else {
            return id();
        };
        let column = field.column();
        let plain = sample.strip_suffix(".to_owned()").unwrap_or(&sample);
        match (field.optional, number) {
            (false, _) => format!("assert_eq!(res.body().{column}, {plain});"),
            (true, true) => format!("assert_eq!(res.body().{column}, Some({plain}));"),
            (true, false) => {
                format!("assert_eq!(res.body().{column}.as_deref(), Some({plain}));")
            }
        }
    }

    // What a test reads back of the id 1, however it was made.
    fn read_id(&self, made_there: bool) -> String {
        let id = self.id_value(1);
        match self.id().kind {
            Kind::Uuid if made_there => "assert!(!res.body().id.is_nil());".to_owned(),
            Kind::Uuid => {
                let id = id.replace(".parse()", ".parse::<Uuid>()");
                format!("assert_eq!(res.body().id, {id});")
            }
            _ => {
                let id = id.strip_suffix(".to_owned()").unwrap_or(&id);
                format!("assert_eq!(res.body().id, {id});")
            }
        }
    }

    // `name: value,` for the fields of a request that holds row `n`.
    fn values(&self, n: u32, taken: Option<&Field>) -> String {
        let mut lines = String::new();
        for field in &self.entity.fields {
            // `taken` gets the value of the second row, the others that of row `n`.
            let n = if taken.is_some_and(|t| t.column() == field.column()) {
                2
            } else {
                n
            };
            let value = held(field, value(&self.entity, field, n, ELSEWHERE));
            let _ = writeln!(lines, "{}: {value},", field.column());
        }
        lines
    }

    fn request_fields(&self) -> String {
        let mut lines = String::new();
        for field in &self.entity.fields {
            for rule in [field.validation(), column_rule(field), field.schema()]
                .into_iter()
                .flatten()
            {
                let _ = writeln!(lines, "{rule}");
            }
            let _ = writeln!(lines, "pub {}: {},", field.column(), field.rust_type());
        }
        lines
    }

    fn row_settings(&self) -> String {
        let mut lines = String::new();
        match self.entity.maker {
            Maker::Caller if self.given_id() => lines.push_str("id: Set(req.id),\n"),
            Maker::Caller => lines.push_str("id: Set(Uuid::now_v7()),\n"),
            Maker::Database | Maker::Entity => {}
        }
        for field in &self.entity.fields {
            let column = field.column();
            let _ = writeln!(lines, "{column}: Set(req.{column}),");
        }
        lines
    }

    // `let model = ..` for a row that is inserted or updated.
    fn written(call: &str) -> String {
        format!(
            "let mut tries = 0;\nlet model = loop {{\n\
             match row.clone().{call}(&self.db).await {{\nOk(model) => break model,\n\
             Err(error) if again(&error, &mut tries).await => {{}}\n\
             Err(error) => return Err(refused(&self.db, row, error).await?),\n}}\n}};\n"
        )
    }

    // The test of the first rule a request can break, `call` sending `bad`.
    fn broken_rule(&self, request: &str, app: &str, call: &str) -> String {
        let found =
            self.entity.fields.iter().find_map(|field| {
                Some((field, field.invalid_sample().or_else(|| too_much(field))?))
            });
        let Some((field, bad)) = found else {
            return String::new();
        };
        let column = field.column();
        let bad = held(field, Some(bad));
        format!(
            "\n#[tokio::test]\nasync fn refuses_a_broken_rule() {{\nlet app = {app};\n\
             let mut bad = {request};\nbad.{column} = {bad};\n\n\
             let res = app.call::<{call}>(bad).await;\n\n\
             assert_eq!(res.status(), 400);\n\
             assert!(res.problem().errors.contains_key(\"{column}\"));\n}}\n"
        )
    }

    fn unauthorized(&self, op: Op, call: &str, request: &str) -> String {
        if self.open(op) {
            return String::new();
        }
        format!(
            "\n#[tokio::test]\nasync fn needs_a_signed_in_user() {{\n\
             let app = test_rows::app().await;\n\nlet res = app.call::<{call}>({request}).await;\n\n\
             assert_eq!(res.status(), 401);\n}}\n"
        )
    }

    fn create(&self) -> String {
        let Self { pascal, route, .. } = self;
        let module = &self.entity.module;
        let response = format!("{pascal}Response");
        let endpoint = format!("Create{pascal}");
        let request = format!("{endpoint}Request");
        let answer = if self.has(Op::Get) {
            format!("Created::at(format!(\"{route}/{{}}\", model.id), model.into())")
        } else {
            "Created(model.into())".to_owned()
        };
        let given_id = self.given_id();
        // A `Uuid` that the entity does not make is made here.
        let made = self.entity.maker == Maker::Caller;
        let id = made.then(|| self.id());
        let mut code = format!(
            "use super::{{{response}, again, refused}};\nuse crate::entities::{module};\n\
             use hworks::prelude::*;\n{imports}\n\
             #[request]\npub struct {request} {{\n{id_field}{fields}}}\n\n\
             #[endpoint]\npub struct {endpoint} {{\ndb: Db,\n}}\n\n\
             impl Endpoint for {endpoint} {{\ntype Request = {request};\n\
             type Response = Created<{response}>;\n\n{configure}\n\
             async fn handle(&self, req: {request}) -> Result<Created<{response}>> {{\n\
             let row = {module}::ActiveModel {{\n{settings}{rest}}};\n\
             {written}Ok({answer})\n}}\n}}\n",
            imports = imports(id.into_iter().chain(&self.entity.fields), false),
            id_field = match given_id {
                true => self.id_field(),
                false => String::new(),
            },
            rest = rest(&self.entity, made),
            fields = self.request_fields(),
            configure = self.configure(Op::Create, "post", route),
            settings = self.row_settings(),
            written = Self::written("insert"),
        );

        let app = self.signed(Op::Create);
        let read_back = self.read_back(1, || self.read_id(true));
        let _ = write!(
            code,
            "\n#[cfg(test)]\nmod tests {{\nuse super::super::test_rows;\nuse super::*;\n\n\
             fn request() -> {request} {{\n{request} {{\n{values}}}\n}}\n\n\
             #[tokio::test]\nasync fn creates() {{\nlet app = {app};\n\n\
             let res = app.call::<{endpoint}>(request()).await;\n\n\
             assert_eq!(res.status(), 201);\n{read_back}\n}}\n",
            values = match given_id {
                true => format!("id: {},\n{}", self.id_value(1), self.values(1, None)),
                false => self.values(1, None),
            },
        );
        code.push_str(&self.broken_rule("request()", app, &endpoint));
        if given_id {
            let _ = write!(
                code,
                "\n#[tokio::test]\nasync fn refuses_a_taken_id() {{\nlet app = {app};\n\
                 test_rows::insert(&app, test_rows::first()).await;\n\n\
                 let res = app.call::<{endpoint}>(request()).await;\n\n\
                 assert_eq!(res.status(), 409);\n\
                 assert!(res.problem().errors.contains_key(\"id\"));\n}}\n"
            );
        }
        if self.id().kind == Kind::String && given_id {
            let _ = write!(
                code,
                "\n#[tokio::test]\nasync fn refuses_an_id_no_path_holds() {{\nlet app = {app};\n\
                 let mut bad = request();\nbad.id = \"a/b\".to_owned();\n\n\
                 let res = app.call::<{endpoint}>(bad).await;\n\n\
                 assert_eq!(res.status(), 400);\n\
                 assert!(res.problem().errors.contains_key(\"id\"));\n}}\n"
            );
        }
        if let Some(field) = self.unique() {
            let column = field.column();
            // Of the two that are taken, the id would be named.
            let (other, sent) = match given_id {
                true => (
                    format!(
                        "let mut taken = request();\ntaken.id = {};\n",
                        self.id_value(2)
                    ),
                    "taken",
                ),
                false => (String::new(), "request()"),
            };
            let _ = write!(
                code,
                "\n#[tokio::test]\nasync fn refuses_a_taken_value() {{\nlet app = {app};\n\
                 test_rows::insert(&app, test_rows::first()).await;\n{other}\n\
                 let res = app.call::<{endpoint}>({sent}).await;\n\n\
                 assert_eq!(res.status(), 409);\n\
                 assert!(res.problem().errors.contains_key(\"{column}\"));\n}}\n"
            );
        }
        if let Some((field, missing)) = self.reference() {
            let column = field.column();
            let missing = held(field, Some(missing));
            let _ = write!(
                code,
                "\n#[tokio::test]\nasync fn refuses_a_missing_reference() {{\nlet app = {app};\n\
                 let mut bad = request();\nbad.{column} = {missing};\n\n\
                 let res = app.call::<{endpoint}>(bad).await;\n\n\
                 assert_eq!(res.status(), 422);\n\
                 assert!(res.problem().errors.contains_key(\"{column}\"));\n}}\n"
            );
        }
        code.push_str(&self.unauthorized(Op::Create, &endpoint, "request()"));
        code.push_str("}\n");
        code
    }

    fn get(&self) -> String {
        let pascal = &self.pascal;
        let module = &self.entity.module;
        let response = format!("{pascal}Response");
        let endpoint = format!("Get{pascal}");
        let request = format!("{endpoint}Request");
        let mut code = format!(
            "use super::{response};\nuse crate::entities::{module};\nuse hworks::prelude::*;\n\
             {imports}\n#[request]\npub struct {request} {{\n{id_field}}}\n\n\
             #[endpoint]\npub struct {endpoint} {{\ndb: Db,\n}}\n\n\
             impl Endpoint for {endpoint} {{\ntype Request = {request};\n\
             type Response = {response};\n\n{configure}\n\
             async fn handle(&self, req: {request}) -> Result<{response}> {{\n\
             let found = {module}::Entity::find_by_id(req.id).one(&self.db).await?;\n\
             Ok(found.ok_or_else(ApiError::not_found)?.into())\n}}\n}}\n",
            imports = imports([self.id()], false),
            id_field = self.id_field(),
            configure = self.configure(Op::Get, "get", &self.id_path()),
        );
        let app = self.signed(Op::Get);
        let read_back = self.read_back(1, || self.read_id(false));
        let _ = write!(
            code,
            "\n#[cfg(test)]\nmod tests {{\nuse super::super::test_rows;\nuse super::*;\n\n\
             #[tokio::test]\nasync fn gets() {{\nlet app = {app};\n\
             let row = test_rows::insert(&app, test_rows::first()).await;\n\n\
             let res = app.call::<{endpoint}>({request} {{ id: row.id }}).await;\n\n\
             assert_eq!(res.status(), 200);\n{read_back}\n}}\n\n\
             #[tokio::test]\nasync fn answers_404_for_no_row() {{\nlet app = {app};\n\n\
             let res = app.call::<{endpoint}>({request} {{ id: {none} }}).await;\n\n\
             assert_eq!(res.status(), 404);\n}}\n",
            none = Self::no_id(self.id()).unwrap_or_default(),
        );
        let some = format!("{request} {{ id: {} }}", self.id_value(1));
        code.push_str(&self.unauthorized(Op::Get, &endpoint, &some));
        code.push_str("}\n");
        code
    }

    fn list(&self) -> String {
        let Self {
            pascal,
            plural,
            route,
            ..
        } = self;
        let module = &self.entity.module;
        let response = format!("{pascal}Response");
        let endpoint = format!("List{plural}");
        let request = format!("{endpoint}Request");
        let answer = format!("{endpoint}Response");
        let mut code = format!(
            "use super::{response};\nuse crate::entities::{module};\nuse hworks::prelude::*;\n\n\
             #[request]\npub struct {request} {{\n\
             #[validate(range(min = 1))]\npub page: Option<u32>,\n\
             #[validate(range(min = 1, max = 100))]\npub per_page: Option<u32>,\n}}\n\n\
             #[response]\npub struct {answer} {{\npub items: Vec<{response}>,\n\
             pub page: u32,\npub per_page: u32,\npub total: u64,\n}}\n\n\
             #[endpoint]\npub struct {endpoint} {{\ndb: Db,\n}}\n\n\
             impl Endpoint for {endpoint} {{\ntype Request = {request};\n\
             type Response = {answer};\n\n{configure}\n\
             async fn handle(&self, req: {request}) -> Result<{answer}> {{\n\
             let page = req.page.unwrap_or(1);\nlet per_page = req.per_page.unwrap_or(20);\n\
             let total = {module}::Entity::find().count(&self.db).await?;\n\
             let rows = {module}::Entity::find()\n\
             .order_by_asc({module}::Column::{by})\n\
             .offset(u64::from(page - 1) * u64::from(per_page))\n\
             .limit(u64::from(per_page))\n.all(&self.db)\n.await?;\n\
             Ok({answer} {{\nitems: rows.into_iter().map({response}::from).collect(),\n\
             page,\nper_page,\ntotal,\n}})\n}}\n}}\n",
            by = self.id().variant(),
            configure = self.configure(Op::List, "get", route),
        );
        let (item, first, second) = match self.id().is_copy() {
            true => ("item.id", "first.id", "second.id"),
            false => ("item.id.clone()", "first.id.clone()", "second.id.clone()"),
        };
        let app = self.signed(Op::List);
        let _ = write!(
            code,
            "\n#[cfg(test)]\nmod tests {{\nuse super::super::test_rows;\nuse super::*;\n\n\
             fn page(page: Option<u32>, per_page: Option<u32>) -> {request} {{\n\
             {request} {{ page, per_page }}\n}}\n\n\
             #[tokio::test]\nasync fn lists_in_pages() {{\nlet app = {app};\n\
             let first = test_rows::insert(&app, test_rows::first()).await;\n\
             let second = test_rows::insert(&app, test_rows::second()).await;\n\n\
             let res = app.call::<{endpoint}>(page(None, None)).await;\n\n\
             assert_eq!(res.status(), 200);\nassert_eq!(res.body().total, 2);\n\
             assert_eq!(res.body().per_page, 20);\n\
             let ids: Vec<_> = res.body().items.iter().map(|item| {item}).collect();\n\
             assert_eq!(ids, [{first}, {second}]);\n\n\
             let res = app.call::<{endpoint}>(page(Some(2), Some(1))).await;\n\n\
             assert_eq!(res.body().items.len(), 1);\n\
             assert_eq!(res.body().items[0].id, second.id);\n}}\n\n\
             #[tokio::test]\nasync fn bounds_the_page() {{\nlet app = {app};\n\n\
             for request in [page(Some(0), None), page(None, Some(0)), page(None, Some(101))] {{\n\
             let res = app.call::<{endpoint}>(request).await;\n\n\
             assert_eq!(res.status(), 400);\n}}\n}}\n"
        );
        code.push_str(&self.unauthorized(Op::List, &endpoint, "page(None, None)"));
        code.push_str("}\n");
        code
    }

    fn update(&self) -> String {
        let pascal = &self.pascal;
        let module = &self.entity.module;
        let id = self.id().rust_type();
        let response = format!("{pascal}Response");
        let endpoint = format!("Update{pascal}");
        let request = format!("{endpoint}Request");
        let mut settings = String::new();
        for field in &self.entity.fields {
            let column = field.column();
            let _ = writeln!(settings, "row.{column} = Set(req.{column});");
        }
        let mut code = format!(
            "use super::{{{response}, again, refused}};\nuse crate::entities::{module};\n\
             use hworks::prelude::*;\n{imports}\n\
             #[request]\npub struct {request} {{\n{id_field}{fields}}}\n\n\
             #[endpoint]\npub struct {endpoint} {{\ndb: Db,\n}}\n\n\
             impl Endpoint for {endpoint} {{\ntype Request = {request};\n\
             type Response = {response};\n\n{configure}\n\
             async fn handle(&self, req: {request}) -> Result<{response}> {{\n\
             let found = {module}::Entity::find_by_id(req.id).one(&self.db).await?;\n\
             let mut row = found.ok_or_else(ApiError::not_found)?.into_active_model();\n\
             {settings}{written}Ok(model.into())\n}}\n}}\n",
            imports = imports(self.entity.key.iter().chain(&self.entity.fields), false),
            id_field = self.id_field(),
            fields = self.request_fields(),
            configure = self.configure(Op::Update, "put", &self.id_path()),
            written = Self::written("update"),
        );
        let app = self.signed(Op::Update);
        let read_back = self.read_back(3, || self.read_id(false));
        let _ = write!(
            code,
            "\n#[cfg(test)]\nmod tests {{\nuse super::super::test_rows;\nuse super::*;\n\n\
             fn request(id: {id}) -> {request} {{\n{request} {{\nid,\n{values}}}\n}}\n\n\
             #[tokio::test]\nasync fn updates() {{\nlet app = {app};\n\
             let row = test_rows::insert(&app, test_rows::first()).await;\n\n\
             let res = app.call::<{endpoint}>(request(row.id)).await;\n\n\
             assert_eq!(res.status(), 200);\n{read_back}\n}}\n\n\
             #[tokio::test]\nasync fn answers_404_for_no_row() {{\nlet app = {app};\n\n\
             let res = app.call::<{endpoint}>(request({none})).await;\n\n\
             assert_eq!(res.status(), 404);\n}}\n",
            values = self.values(3, None),
            none = Self::no_id(self.id()).unwrap_or_default(),
        );
        let some = format!("request({})", self.id_value(1));
        code.push_str(&self.broken_rule(&some, app, &endpoint));
        if let Some(field) = self.unique() {
            let column = field.column();
            let _ = write!(
                code,
                "\n#[tokio::test]\nasync fn refuses_a_taken_value() {{\nlet app = {app};\n\
                 let first = test_rows::insert(&app, test_rows::first()).await;\n\
                 test_rows::insert(&app, test_rows::second()).await;\n\
                 let taken = {request} {{\nid: first.id,\n{values}}};\n\n\
                 let res = app.call::<{endpoint}>(taken).await;\n\n\
                 assert_eq!(res.status(), 409);\n\
                 assert!(res.problem().errors.contains_key(\"{column}\"));\n}}\n",
                values = self.values(3, Some(field)),
            );
        }
        code.push_str(&self.unauthorized(Op::Update, &endpoint, &some));
        code.push_str("}\n");
        code
    }

    fn delete(&self) -> String {
        let pascal = &self.pascal;
        let module = &self.entity.module;
        let endpoint = format!("Delete{pascal}");
        let request = format!("{endpoint}Request");
        let mut code = format!(
            "use super::{{again, refused}};\nuse crate::entities::{module};\n\
             use hworks::prelude::*;\n{imports}\n\
             #[request]\npub struct {request} {{\n{id_field}}}\n\n\
             #[endpoint]\npub struct {endpoint} {{\ndb: Db,\n}}\n\n\
             impl Endpoint for {endpoint} {{\ntype Request = {request};\n\
             type Response = NoContent;\n\n{configure}\n\
             async fn handle(&self, req: {request}) -> Result<NoContent> {{\n\
             let mut tries = 0;\nloop {{\n\
             match {module}::Entity::delete_by_id({id}).exec(&self.db).await {{\n\
             Ok(done) if done.rows_affected == 0 => return Err(ApiError::not_found()),\n\
             Ok(_) => return Ok(NoContent),\n\
             Err(error) if again(&error, &mut tries).await => {{}}\n\
             Err(error) => {{\n\
             if let Some(sea_orm::SqlErr::ForeignKeyConstraintViolation(_)) = error.sql_err() {{\n\
             return Err(ApiError::conflict(\"other rows refer to this one\"));\n}}\n\
             let row = {module}::ActiveModel {{\nid: Unchanged(req.id),\n..Default::default()\n}};\n\
             return Err(refused(&self.db, row, error).await?);\n}}\n}}\n}}\n}}\n}}\n",
            imports = imports([self.id()], false),
            id_field = self.id_field(),
            id = match self.id().is_copy() {
                true => "req.id",
                false => "req.id.as_str()",
            },
            configure = self.configure(Op::Delete, "delete", &self.id_path()),
        );
        let app = self.signed(Op::Delete);
        let _ = write!(
            code,
            "\n#[cfg(test)]\nmod tests {{\nuse super::super::test_rows;\nuse super::*;\n\n\
             #[tokio::test]\nasync fn deletes() {{\nlet app = {app};\n\
             let row = test_rows::insert(&app, test_rows::first()).await;\n\n\
             let res = app.call::<{endpoint}>({request} {{ id: {kept} }}).await;\n\
             let again = app.call::<{endpoint}>({request} {{ id: row.id }}).await;\n\n\
             assert_eq!(res.status(), 204);\nassert_eq!(again.status(), 404);\n}}\n",
            kept = self.kept_id("row"),
        );
        let some = format!("{request} {{ id: {} }}", self.id_value(1));
        code.push_str(&self.unauthorized(Op::Delete, &endpoint, &some));
        code.push_str("}\n");
        code
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value as Json, json};

    // Stands for the one of the `validator` crate, which this crate does not use.
    struct ValidationError;

    impl ValidationError {
        fn new(_: &str) -> Self {
            Self
        }
    }

    include!("templates/storable_json.tmpl");

    #[test]
    fn json_is_kept_only_as_every_database_gives_it_back_and_no_larger_than_a_text() {
        let nested = |levels: usize| (0..levels).fold(json!(1), |inner, _| json!([inner]));
        let long = |length: usize| json!("a".repeat(length - 2));
        let numbers = |count: usize| json!(vec![1; count]);
        for value in [
            json!(null),
            json!({"a": [1, -2.5, true, "b"]}),
            nested(31),
            long(65_535),
            // Two bytes for each number, a bracket at each end and no comma after the last.
            numbers(32_767),
        ] {
            assert!(storable_json(&value).is_ok(), "{:.40}", value.to_string());
        }
        for value in [
            json!("a\0"),
            json!({"a\0": 1}),
            json!(1e30),
            nested(32),
            long(65_536),
            numbers(32_768),
            json!({"a".repeat(65_530): 1}),
        ] {
            assert!(storable_json(&value).is_err(), "{:.40}", value.to_string());
        }
    }
}
