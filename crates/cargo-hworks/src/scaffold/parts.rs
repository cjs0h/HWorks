//! `make processor`, `make service` and `make middleware`.

use clap::Args;

use super::changes::Changes;
use super::messaging::{by_hand, new_name};
use super::names::Name;
use super::{chain, modules, render};

pub(super) const PROCESSOR_EXAMPLE: &str =
    "Example: cargo hworks make processor AuditLog --post --global";
pub(super) const SERVICE_EXAMPLE: &str = "Example: cargo hworks make service Billing";
pub(super) const MIDDLEWARE_EXAMPLE: &str = "Example: cargo hworks make middleware LogCommands";

const PROCESSOR: &str = include_str!("templates/processor.tmpl");
const CALLER_PROCESSOR: &str = include_str!("templates/caller_processor.tmpl");
const SERVICE: &str = include_str!("templates/service.tmpl");
const MIDDLEWARE: &str = include_str!("templates/middleware.tmpl");

#[derive(Args)]
pub(super) struct ProcessorArgs {
    #[arg(help = "Name of the processor, such as TenantCheck")]
    name: String,
    #[arg(long, help = "Run after `handle`, not before it")]
    post: bool,
    #[arg(long, help = "Run for every endpoint, and add it to `app()`")]
    global: bool,
    #[arg(
        long,
        help = "Complete the signed-in caller, before the access rules, and add it to `app()`",
        conflicts_with_all = ["post", "global"]
    )]
    caller: bool,
}

#[derive(Args)]
pub(super) struct ServiceArgs {
    #[arg(help = "Name of the service, such as Billing")]
    name: String,
}

#[derive(Args)]
pub(super) struct MiddlewareArgs {
    #[arg(help = "Name of the middleware, such as LogCommands")]
    name: String,
}

// The impl block of each of the four kinds.
fn implementation(name: &str, post: bool, global: bool) -> String {
    let (kind, context) = match (post, global) {
        (false, false) => (
            "<E: Endpoint> PreProcessor<E>",
            "PreContext<'_, E>".to_owned(),
        ),
        (true, false) => (
            "<E: Endpoint> PostProcessor<E>",
            "PostContext<'_, E>".to_owned(),
        ),
        (false, true) => (" GlobalPreProcessor", "GlobalPreContext<'_>".to_owned()),
        (true, true) => (" GlobalPostProcessor", "GlobalPostContext<'_>".to_owned()),
    };
    let log = match (post, global) {
        (false, _) => format!("\"{name} runs before {{}}\", ctx.route()"),
        (true, false) => format!(
            "\n            \"{name} runs after {{}}, which succeeded: {{}}\",\n            \
             ctx.route(),\n            ctx.result.is_ok()\n        "
        ),
        (true, true) => format!(
            "\n            \"{name} runs after {{}}, which answers {{}}\",\n            \
             ctx.route(),\n            ctx.status()\n        "
        ),
    };
    format!(
        "impl{kind} for {name} {{\n    \
         async fn run(&self, ctx: &mut {context}) -> Result<()> {{\n        \
         hworks::tracing::info!({log});\n        \
         Ok(())\n    }}\n}}"
    )
}

pub(super) fn processor(args: &ProcessorArgs, changes: &mut Changes) -> Result<(), String> {
    let name = new_name(&args.name)?;
    if args.caller {
        return caller_processor(&name, changes);
    }
    let (kind, order) = match args.post {
        false => ("pre", "Before"),
        true => ("post", "After"),
    };
    let type_path = format!("processors::{}::{}", name.snake, name.pascal);
    let global = format!(".global_{kind}_processor::<{type_path}>(Order::{order})");

    // What the test's application needs when the project has no `app()`.
    let mut own = vec![
        // Named after the processor: the OpenAPI document refuses two endpoints of one name.
        format!(".endpoint::<{}Probe>()", name.pascal),
    ];
    let attach = if args.global {
        own.push(format!(
            ".global_{kind}_processor::<{}>(Order::{order})",
            name.pascal
        ));
        String::new()
    } else {
        format!(".{kind}_processor::<{}>()", name.pascal)
    };
    let app = if by_hand(changes)? {
        chain::isolated(&own, false)
    } else {
        chain::test_app(changes, &own, false)?
    };
    let content = render(
        PROCESSOR,
        &[
            ("name", &name.pascal),
            (
                "implementation",
                &implementation(&name.pascal, args.post, args.global),
            ),
            ("module", &name.snake),
            ("attach", &attach),
            ("app", &app),
        ],
    );
    let unused = if args.global {
        !chain::add_call(changes, &global)?
    } else {
        true
    };
    let content = if unused {
        allow_unused(content, "#[processor]")
    } else {
        content
    };
    modules::add(changes, &["processors", &name.snake], content)?;
    if !args.global {
        changes.next_step(format!(
            "in an endpoint's `configure`, add `c.{kind}_processor::<crate::{type_path}>();`"
        ));
    }
    Ok(())
}

fn caller_processor(name: &Name, changes: &mut Changes) -> Result<(), String> {
    // An application in which nobody can sign in does not start with one.
    chain::require_sign_in(changes)?;
    // An application of its own: `app()` may look up the account of the caller, and there is none.
    let own = [
        format!(".endpoint::<{}Probe>()", name.pascal),
        format!(".caller_processor::<{}>()", name.pascal),
    ];
    let content = render(
        CALLER_PROCESSOR,
        &[
            ("name", &name.pascal),
            ("module", &name.snake),
            ("app", &chain::isolated(&own, true)),
        ],
    );
    let call = format!(
        ".caller_processor::<processors::{}::{}>()",
        name.snake, name.pascal
    );
    let content = if chain::add_call(changes, &call)? {
        content
    } else {
        allow_unused(content, "#[processor]")
    };
    modules::add(changes, &["processors", &name.snake], content)?;
    Ok(())
}

// Nothing builds the type until it is attached, which the compiler would warn of.
fn allow_unused(content: String, attribute: &str) -> String {
    content.replace(
        &format!("{attribute}\n"),
        &format!("// Unused until it is attached.\n#[allow(dead_code)]\n{attribute}\n"),
    )
}

pub(super) fn service(args: &ServiceArgs, changes: &mut Changes) -> Result<(), String> {
    let name = new_name(&args.name)?;
    let database = chain::app_calls(changes)?.is_some_and(|calls| calls.contains("database"));
    let (comment, fields) = if database {
        (
            "// The fields are unused until a method reads them.\n#[allow(dead_code)]\n",
            " {\n    db: Db,\n}",
        )
    } else {
        ("", ";")
    };
    let app = chain::test_app(changes, &[], false)?;
    let content = render(
        SERVICE,
        &[
            ("comment", comment),
            ("name", &name.pascal),
            ("fields", fields),
            ("app", &app),
        ],
    );
    modules::add(changes, &["services", &name.snake], content)?;
    Ok(())
}

pub(super) fn middleware(args: &MiddlewareArgs, changes: &mut Changes) -> Result<(), String> {
    let name = new_name(&args.name)?;
    let call = format!(
        ".command_middleware::<middleware::{}::{}>()",
        name.snake, name.pascal
    );
    let own = [
        ".command_handler::<ProbeHandler>()".to_owned(),
        format!(".command_middleware::<{}>()", name.pascal),
    ];
    let app = if by_hand(changes)? {
        chain::isolated(&own, false)
    } else {
        chain::test_app(changes, &own, false)?
    };
    let content = render(
        MIDDLEWARE,
        &[
            ("name", &name.pascal),
            ("module", &name.snake),
            ("app", &app),
        ],
    );
    let content = if chain::add_call(changes, &call)? {
        content
    } else {
        allow_unused(content, "#[command_middleware]")
    };
    modules::add(changes, &["middleware", &name.snake], content)?;
    Ok(())
}
