//! `cargo hworks make <kind>`: one plan for every kind, written or, with `--dry-run`, printed.

use clap::{Args, Subcommand};

use super::add::{self, Endpoint};
use super::auth;
use super::changes::Changes;
use super::entity::{self, NewEntity};
use super::group::{self, GroupArgs};
use super::messaging::{self, CommandArgs, EventArgs, HandlerArgs, JobArgs};
use super::migration::{self, NewMigration};
use super::parts::{self, MiddlewareArgs, ProcessorArgs, ServiceArgs};
use super::resource::{self, NewResource};

#[derive(Args)]
pub struct Make {
    #[command(subcommand)]
    kind: Kind,
    #[arg(
        long,
        global = true,
        help = "Print what would be created and changed, and write nothing"
    )]
    dry_run: bool,
}

#[derive(Subcommand)]
enum Kind {
    #[command(
        about = "Add an endpoint; the same as `add`",
        after_long_help = add::EXAMPLE
    )]
    Endpoint(Endpoint),
    #[command(about = "Add an entity, a table of the database", after_long_help = entity::EXAMPLE)]
    Entity(NewEntity),
    #[command(about = "Add a migration to write a change of the schema in", after_long_help = migration::EXAMPLE)]
    Migration(NewMigration),
    #[command(
        about = "Add an entity with endpoints to create, get, list, update and delete it",
        after_long_help = resource::EXAMPLE
    )]
    Resource(NewResource),
    #[command(
        about = "Add a command and its handler",
        after_long_help = messaging::COMMAND_EXAMPLE
    )]
    Command(CommandArgs),
    #[command(
        about = "Add a command that runs from the job queue, and its handler",
        after_long_help = messaging::JOB_EXAMPLE
    )]
    Job(JobArgs),
    #[command(about = "Add an event", after_long_help = messaging::EVENT_EXAMPLE)]
    Event(EventArgs),
    #[command(
        about = "Add an event handler",
        after_long_help = messaging::HANDLER_EXAMPLE
    )]
    Handler(HandlerArgs),
    #[command(
        about = "Add a pre- or post-processor",
        after_long_help = parts::PROCESSOR_EXAMPLE
    )]
    Processor(ProcessorArgs),
    #[command(
        about = "Add a group: a prefix and access rules that endpoints share",
        after_long_help = group::EXAMPLE
    )]
    Group(GroupArgs),
    #[command(about = "Add a service", after_long_help = parts::SERVICE_EXAMPLE)]
    Service(ServiceArgs),
    #[command(
        about = "Add a command middleware to the application",
        after_long_help = parts::MIDDLEWARE_EXAMPLE
    )]
    Middleware(MiddlewareArgs),
    #[command(
        about = "Add accounts: register, sign in, refresh, sign out and who am I",
        after_long_help = auth::EXAMPLE
    )]
    Auth,
}

pub fn make(args: &Make) -> Result<(), String> {
    let mut changes = Changes::open()?;
    match &args.kind {
        Kind::Endpoint(endpoint) => add::plan(endpoint, &mut changes)?,
        Kind::Entity(new) => entity::plan(new, &mut changes)?,
        Kind::Migration(new) => migration::plan(new, &mut changes)?,
        Kind::Resource(new) => resource::plan(new, &mut changes)?,
        Kind::Command(args) => messaging::command(args, &mut changes)?,
        Kind::Job(args) => messaging::job(args, &mut changes)?,
        Kind::Event(args) => messaging::event(args, &mut changes)?,
        Kind::Handler(args) => messaging::handler(args, &mut changes)?,
        Kind::Processor(args) => parts::processor(args, &mut changes)?,
        Kind::Group(args) => group::group(args, &mut changes)?,
        Kind::Service(args) => parts::service(args, &mut changes)?,
        Kind::Middleware(args) => parts::middleware(args, &mut changes)?,
        Kind::Auth => auth::plan(&mut changes)?,
    }
    changes.finish(args.dry_run)
}
