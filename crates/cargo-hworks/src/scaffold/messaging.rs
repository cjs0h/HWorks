//! `make command`, `make job`, `make event` and `make handler`.

use std::fs;

use clap::Args;
use syn::{Fields, Item, ItemStruct, Type, Visibility};

use super::changes::Changes;
use super::entity::require_database;
use super::fields::{self, Field, Kind};
use super::names::{self, Name};
use super::{chain, modules, render};

pub(super) const COMMAND_EXAMPLE: &str =
    "Example: cargo hworks make command SumOrder order_id:bigint note:string? --result decimal";
pub(super) const JOB_EXAMPLE: &str = "Example: cargo hworks make job SendWelcome user_id:int";
pub(super) const EVENT_EXAMPLE: &str = "Example: cargo hworks make event OrderPlaced order_id:int";
pub(super) const HANDLER_EXAMPLE: &str =
    "Example: cargo hworks make handler SendReceipt --event OrderPlaced";

const COMMAND: &str = include_str!("templates/command.tmpl");
const EVENT: &str = include_str!("templates/event.tmpl");
const HANDLER: &str = include_str!("templates/handler.tmpl");
const HANDLER_TEST: &str = include_str!("templates/handler_test.tmpl");

// Names that the generated files of these commands use for something else: what the prelude
// and the field types bring in.
const USED: &[&str] = &[
    "Accepted",
    "ActiveModelTrait",
    "ActiveValue",
    "ApiError",
    "App",
    "Bus",
    "Cache",
    "CacheSettings",
    "CacheStorage",
    "Clone",
    "ColumnTrait",
    "CommandHandler",
    "CommandMiddleware",
    "CommandNext",
    "CommandOutcome",
    "Condition",
    "Config",
    "ConnectionTrait",
    "CookieAuth",
    "Cors",
    "Copy",
    "Created",
    "Date",
    "DateTimeUtc",
    "Db",
    "Debug",
    "Decimal",
    "Default",
    "Drop",
    "Endpoint",
    "EndpointGroup",
    "EntityLoaderTrait",
    "EntityTrait",
    "Env",
    "EventHandler",
    "EventStream",
    "FieldErrors",
    "FileResponse",
    "Fn",
    "FromEntity",
    "Future",
    "GlobalPostContext",
    "GlobalPostProcessor",
    "GlobalPreContext",
    "GlobalPreProcessor",
    "IntoActiveModel",
    "JobId",
    "JobOptions",
    "JobSettings",
    "Jobs",
    "Json",
    "Jwt",
    "LoaderTrait",
    "ModelTrait",
    "NoContent",
    "NotSet",
    "Order",
    "OutputCache",
    "PaginatorTrait",
    "PostContext",
    "PostProcessor",
    "PreContext",
    "PreProcessor",
    "Principal",
    "Probe",
    "ProbeHandler",
    "QueryFilter",
    "QueryOrder",
    "QuerySelect",
    "Raw",
    "RefreshTokens",
    "Renewal",
    "RequestState",
    "Result",
    "SelectExt",
    "Send",
    "Sender",
    "Set",
    "SignedIn",
    "SignedOut",
    "StatusCode",
    "StreamHandler",
    "Sync",
    "TestApp",
    "ToEntity",
    "TokenPair",
    "TokenRequest",
    "Tokens",
    "TransactionTrait",
    "Unchanged",
    "UploadPart",
    "UploadStream",
    "UploadedFile",
    "Uuid",
    "Wait",
];

/// `names::name`, and none of the names the generated code uses itself.
pub(super) fn new_name(text: &str) -> Result<Name, String> {
    let name = names::name(text)?;
    if USED.contains(&name.pascal.as_str()) {
        return Err(format!(
            "{text:?} cannot be used as a name: the generated code uses `{}` for something else",
            name.pascal
        ));
    }
    Ok(name)
}

/// Whether `app()` turned discovery off, so that what is generated has to be registered.
pub(super) fn by_hand(changes: &Changes) -> Result<bool, String> {
    Ok(chain::app_calls(changes)?.is_some_and(|calls| calls.contains("without_discovery")))
}

// The fields of a command or an event.
fn message_fields(changes: &Changes, given: &[String]) -> Result<Vec<Field>, String> {
    let mut fields = fields::parse(given)?;
    for field in &mut fields {
        let refused = |why: String| Err(format!("field `{}`: {why}", field.name));
        if field.unique {
            return refused("only a column of an entity can be `:unique`".to_owned());
        }
        if field.import().is_some() {
            require_database(changes, &format!("field `{}`", field.name))?;
        }
        if let Kind::Ref { entity, big } = &mut field.kind {
            let file = format!("src/entities/{entity}.rs");
            if !changes.exists(&file)? {
                return refused(format!("there is no entity `{entity}`: {file} is missing"));
            }
            let (_, parsed) = changes.parse(&file)?;
            *big = parsed.items.iter().any(|item| {
                matches!(item, Item::Struct(model) if model.ident == "Model"
                && model.fields.iter().any(|field| {
                    field.ident.as_ref().is_some_and(|ident| ident == "id")
                        && type_name(&field.ty).as_deref() == Some("i64")
                }))
            });
        }
    }
    Ok(fields)
}

fn type_name(kind: &Type) -> Option<String> {
    match kind {
        Type::Path(path) => Some(path.path.segments.last()?.ident.to_string()),
        _ => None,
    }
}

// `use` lines for a file that names the types of `fields`.
fn imports(fields: &[Field]) -> String {
    let mut types: Vec<&str> = fields.iter().filter_map(Field::import).collect();
    types.sort_unstable();
    types.dedup();
    let types = match types.as_slice() {
        [] => return "use hworks::prelude::*;\n".to_owned(),
        [one] => (*one).to_owned(),
        several => format!("{{{}}}", several.join(", ")),
    };
    format!("use hworks::prelude::*;\nuse hworks::sea_orm::entity::prelude::{types};\n")
}

// The body of the struct.
fn declaration(fields: &[Field]) -> String {
    if fields.is_empty() {
        return "{}".to_owned();
    }
    let lines: String = fields
        .iter()
        .map(|field| format!("    pub {}: {},\n", field.column(), field.rust_type()))
        .collect();
    format!("{{\n{lines}}}")
}

// ` (a, b)` for a log line: the names only, as a value may be a secret.
fn listed(names: &[String]) -> String {
    if names.is_empty() {
        String::new()
    } else {
        format!(" ({})", names.join(", "))
    }
}

fn columns(fields: &[Field]) -> Vec<String> {
    fields.iter().map(Field::column).collect()
}

// A value of the struct, for a test.
fn value(fields: &[Field]) -> String {
    if fields.is_empty() {
        return "{}".to_owned();
    }
    let lines: String = fields
        .iter()
        .map(|field| {
            let value = if field.optional {
                "None".to_owned()
            } else {
                field.sample(1)
            };
            format!("            {}: {value},\n", field.column())
        })
        .collect();
    format!("{{\n{lines}        }}")
}

#[derive(Args)]
pub(super) struct CommandArgs {
    #[arg(help = "Name of the command, such as SumOrder")]
    name: String,
    #[arg(value_name = "name:type", help = "Fields, such as id:int note:string?")]
    fields: Vec<String>,
    #[arg(
        long,
        value_name = "type",
        help = "Type of the command's result, such as string or int?",
        conflicts_with = "stream"
    )]
    result: Option<String>,
    #[arg(
        long,
        value_name = "type",
        help = "Type of the items a streaming command sends"
    )]
    stream: Option<String>,
}

#[derive(Args)]
pub(super) struct JobArgs {
    #[arg(help = "Name of the job, such as SendWelcome")]
    name: String,
    #[arg(value_name = "name:type", help = "Fields, such as user_id:int")]
    fields: Vec<String>,
}

// What the command gives back.
enum Gives {
    Nothing,
    Result(Field),
    Stream(Field),
    // Nothing, and it is run from a queue.
    Job,
}

// The type of `--result` or `--stream`: one of the field table.
fn given_type(changes: &Changes, flag: &str, given: &str) -> Result<Field, String> {
    let refused = |why: &str| Err(format!("{flag} {given:?}: {why}"));
    if given.contains(':') {
        return refused("give a type such as string, int or int?");
    }
    // Under this name the parser accepts any type, and its errors name it.
    let mut parsed = message_fields(changes, &[format!("result:{given}")])
        .map_err(|error| error.replace("field `result`", &format!("{flag} {given:?}")))?;
    Ok(parsed.remove(0))
}

pub(super) fn command(args: &CommandArgs, changes: &mut Changes) -> Result<(), String> {
    let gives = match (&args.result, &args.stream) {
        (Some(result), _) => Gives::Result(given_type(changes, "--result", result)?),
        (_, Some(stream)) => Gives::Stream(given_type(changes, "--stream", stream)?),
        _ => Gives::Nothing,
    };
    handled(changes, "commands", &args.name, &args.fields, gives)
}

pub(super) fn job(args: &JobArgs, changes: &mut Changes) -> Result<(), String> {
    handled(changes, "jobs", &args.name, &args.fields, Gives::Job)
}

// A command and its handler, in `src/<folder>/`.
fn handled(
    changes: &mut Changes,
    folder: &str,
    name: &str,
    given: &[String],
    gives: Gives,
) -> Result<(), String> {
    let name = new_name(name)?;
    // The handler is named after the command, and may take the name of the trait it implements.
    let handler = format!("{}Handler", name.pascal);
    if USED.contains(&handler.as_str()) {
        return Err(format!(
            "{:?} cannot be used as a name: its handler would be `{handler}`, which the generated \
             code uses for something else",
            name.pascal
        ));
    }
    // Two commands of one name stop the application from starting.
    for other in ["commands", "jobs"] {
        let file = format!("src/{other}/{}.rs", name.snake);
        if other != folder && changes.exists(&file)? {
            return Err(format!(
                "{file} has a command named `{}` already: choose another name",
                name.pascal
            ));
        }
    }
    let fields = message_fields(changes, given)?;
    let command = &name.pascal;

    let mut used: Vec<Field> = Vec::new();
    let (mut argument, mut kind) = (String::new(), "CommandHandler");
    let (mut out, mut output) = (String::new(), "()".to_owned());
    let mut body = "        Ok(())".to_owned();
    let send = "        app.bus().send(command).await";
    let mut check = format!("{send}.unwrap();");
    match gives {
        Gives::Nothing => {}
        Gives::Result(result) => {
            output = result.rust_type();
            argument = format!("(result = {output})");
            if result.optional {
                body = "        // Work out the result here.\n        Ok(None)".to_owned();
                check = "        let result = app.bus().send(command).await.unwrap();\n\n        \
                         assert!(result.is_none());"
                    .to_owned();
            } else {
                // No value of the type would be true, so the handler says that it has none.
                body = format!(
                    "        // Work out the result here and return it.\n        \
                     Err(ApiError::new(\n            \
                     hworks::StatusCode::NOT_IMPLEMENTED,\n            \
                     \"{command} does not work out its result yet\",\n        ))"
                );
                check =
                    "        let error = app.bus().send(command).await.unwrap_err();\n\n        \
                         assert_eq!(error.status(), 501);"
                        .to_owned();
            }
            used.push(result);
        }
        Gives::Stream(item) => {
            let item_type = item.rust_type();
            argument = format!("(stream = {item_type})");
            kind = "StreamHandler";
            out = format!(", _out: Sender<{item_type}>");
            body = "        // Send each item with `_out.send(item).await?`.\n        Ok(())"
                .to_owned();
            check = "        let mut items = app.bus().stream(command).await.unwrap();\n\n        \
                     assert!(items.next().await.is_none());"
                .to_owned();
            used.push(item);
        }
        Gives::Job => {
            body = "        // A job can run more than once, so what is done here must bear \
                    repeating.\n        Ok(())"
                .to_owned();
            check = format!(
                "        let id = app.jobs().enqueue(command).await.unwrap();\n        \
                 app.run_jobs().await;\n\n        \
                 let result = app.jobs().result::<{command}>(id).await.unwrap();\n        \
                 assert!(result.is_some());"
            );
        }
    }

    if by_hand(changes)? {
        let handler = format!("{folder}::{}::{command}Handler", name.snake);
        chain::add_call(changes, &format!(".command_handler::<{handler}>()"))?;
    }
    let names = listed(&columns(&fields));
    let (declaration, value) = (declaration(&fields), value(&fields));
    used.extend(fields);
    let own = [format!(".command_handler::<{command}Handler>()")];
    let app = chain::test_app(changes, Some(&own), false)?;
    let content = render(
        COMMAND,
        &[
            ("imports", &imports(&used)),
            ("argument", &argument),
            ("name", command),
            ("fields", &declaration),
            ("trait", kind),
            ("out", &out),
            ("output", &output),
            ("names", &names),
            ("body", &body),
            ("app", &app),
            ("value", &value),
            ("check", &check),
        ],
    );
    modules::add(changes, &[folder, &name.snake], content)?;
    Ok(())
}

#[derive(Args)]
pub(super) struct EventArgs {
    #[arg(help = "Name of the event, such as OrderPlaced")]
    name: String,
    #[arg(value_name = "name:type", help = "Fields, such as order_id:int")]
    fields: Vec<String>,
}

pub(super) fn event(args: &EventArgs, changes: &mut Changes) -> Result<(), String> {
    let name = new_name(&args.name)?;
    let fields = message_fields(changes, &args.fields)?;
    let content = render(
        EVENT,
        &[
            ("imports", &imports(&fields)),
            ("name", &name.pascal),
            ("fields", &declaration(&fields)),
        ],
    );
    modules::add(changes, &["events", &name.snake], content)?;
    Ok(())
}

#[derive(Args)]
pub(super) struct HandlerArgs {
    #[arg(help = "Name of the handler, such as SendReceipt")]
    name: String,
    #[arg(
        long,
        value_name = "Event",
        help = "Event it handles, one under src/events/"
    )]
    event: String,
}

// The `#[event]` struct of the name, and the module under `events` that has it.
fn find_event(changes: &Changes, event: &Name) -> Result<(Option<String>, ItemStruct), String> {
    let folder = changes.project.path("src/events")?;
    let mut files: Vec<String> = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|file| file.ends_with(".rs"))
        .collect();
    files.sort();
    for file in files {
        let (_, parsed) = changes.parse(&format!("src/events/{file}"))?;
        let found = parsed.items.into_iter().find_map(|item| match item {
            Item::Struct(found)
                if found.ident == event.pascal.as_str()
                    && found.attrs.iter().any(|a| {
                        let last = a.path().segments.last();
                        last.is_some_and(|last| last.ident == "event")
                    }) =>
            {
                Some(found)
            }
            _ => None,
        });
        if let Some(found) = found {
            let module = file.trim_end_matches(".rs");
            if module == "mod" {
                return Ok((None, found));
            }
            if !names::is_snake_case(module) {
                return Err(format!("src/events/{file} is not a module's file"));
            }
            return Ok((Some(module.to_owned()), found));
        }
    }
    Err(format!(
        "there is no event `{}` under src/events/: add it with `cargo hworks make event {0}`",
        event.pascal
    ))
}

// A value of the event, when a test can make one: every field public and with a default.
fn event_value(event: &ItemStruct) -> Result<String, String> {
    // Types whose `Default` is known.
    const DEFAULT: &[&str] = &[
        "BTreeMap",
        "BTreeSet",
        "Date",
        "DateTime",
        "DateTimeUtc",
        "Decimal",
        "HashMap",
        "HashSet",
        "Json",
        "NaiveDate",
        "NaiveDateTime",
        "Option",
        "String",
        "Uuid",
        "Value",
        "Vec",
        "VecDeque",
        "bool",
        "char",
        "f32",
        "f64",
        "i128",
        "i16",
        "i32",
        "i64",
        "i8",
        "isize",
        "u128",
        "u16",
        "u32",
        "u64",
        "u8",
        "usize",
    ];
    match &event.fields {
        Fields::Unit => Ok(String::new()),
        Fields::Unnamed(_) => Err("its fields have no names".to_owned()),
        Fields::Named(named) => {
            let mut lines = String::new();
            for field in &named.named {
                let Some(name) = &field.ident else { continue };
                if !matches!(field.vis, Visibility::Public(_)) {
                    return Err(format!("its field `{name}` is not `pub`"));
                }
                if !type_name(&field.ty).is_some_and(|kind| DEFAULT.contains(&kind.as_str())) {
                    return Err(format!(
                        "a value for its field `{name}` cannot be made here"
                    ));
                }
                lines.push_str(&format!("            {name}: Default::default(),\n"));
            }
            if lines.is_empty() {
                Ok(" {}".to_owned())
            } else {
                Ok(format!(" {{\n{lines}        }}"))
            }
        }
    }
}

pub(super) fn handler(args: &HandlerArgs, changes: &mut Changes) -> Result<(), String> {
    let name = new_name(&args.name)?;
    let event = new_name(&args.event)?;
    let (module, found) = find_event(changes, &event)?;
    if !matches!(found.vis, Visibility::Public(_)) {
        return Err(format!(
            "`{}` is not `pub`, so a handler in another module cannot use it",
            event.pascal
        ));
    }
    if name.pascal == event.pascal {
        return Err(format!(
            "the handler cannot be named `{}`, as the event is: give it a name of its own",
            name.pascal
        ));
    }
    // Declares what a file written by hand may not be declared by yet.
    let mut path = vec!["events"];
    path.extend(module.as_deref());
    modules::ensure(changes, &path)?;
    path.push(&event.pascal);

    let tests = match event_value(&found) {
        Ok(value) => {
            let own = [format!(".event_handler::<{}>()", name.pascal)];
            let app = chain::test_app(changes, Some(&own), false)?;
            render(
                HANDLER_TEST,
                &[("app", &app), ("event", &event.pascal), ("value", &value)],
            )
        }
        Err(why) => {
            changes.next_step(format!(
                "write a test for `{}`: none was written for `{}`, as {why}",
                name.pascal, event.pascal
            ));
            String::new()
        }
    };
    let fields: Vec<String> = found
        .fields
        .iter()
        .filter_map(|field| Some(field.ident.as_ref()?.to_string()))
        .collect();
    let content = render(
        HANDLER,
        &[
            ("path", &path.join("::")),
            ("name", &name.pascal),
            ("event", &event.pascal),
            ("names", &listed(&fields)),
            ("tests", &tests),
        ],
    );
    if by_hand(changes)? {
        let handler = format!("handlers::{}::{}", name.snake, name.pascal);
        chain::add_call(changes, &format!(".event_handler::<{handler}>()"))?;
    }
    modules::add(changes, &["handlers", &name.snake], content)?;
    Ok(())
}
