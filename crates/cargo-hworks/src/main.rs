#![forbid(unsafe_code)]

mod application;
mod routes;

use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use application::Application;
use cargo_hworks::scaffold;
use cargo_hworks::typescript;
use clap::{Parser, Subcommand};
use serde_json::Value;

#[derive(Parser)]
#[command(name = "cargo-hworks", bin_name = "cargo hworks", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = "Create a new project")]
    New(scaffold::New),
    #[command(about = "Add an endpoint to the project in this folder")]
    Add(scaffold::Add),
    #[command(about = "Generate code: an endpoint and more")]
    Make(scaffold::Make),
    #[command(about = "Write the application's OpenAPI document")]
    Openapi {
        #[arg(long, value_name = "openapi.json", help = "File to write")]
        out: PathBuf,
        #[arg(long, value_name = "name", help = "Write this release's document")]
        release: Option<String>,
        #[command(flatten)]
        application: Application,
    },
    #[command(subcommand, about = "Generate an API client")]
    Client(Language),
    #[command(about = "Bring the application's database up to date")]
    Migrate {
        #[command(flatten)]
        application: Application,
    },
    #[command(about = "List the application's endpoints")]
    #[command(
        long_about = "List the application's endpoints\n\nExample: cargo hworks routes --json"
    )]
    Routes {
        #[arg(long, help = "Print the list as JSON")]
        json: bool,
        #[command(flatten)]
        application: Application,
    },
}

#[derive(Subcommand)]
enum Language {
    #[command(about = "Generate a TypeScript client")]
    Typescript {
        #[arg(
            long,
            value_name = "openapi.json",
            help = "Generate from this OpenAPI 3.1 document, not from the application",
            conflicts_with_all = ["Application", "release"]
        )]
        from: Option<PathBuf>,
        #[arg(long, value_name = "file.ts", help = "File to write")]
        out: PathBuf,
        #[arg(long, value_name = "name", help = "Cover this release only")]
        release: Option<String>,
        #[arg(
            long = "tag",
            value_name = "name",
            help = "Cover only the operations with this tag; give it again for each further one"
        )]
        tags: Vec<String>,
        #[command(flatten)]
        application: Application,
    },
}

fn main() -> ExitCode {
    let mut args: Vec<OsString> = std::env::args_os().collect();
    // cargo starts the binary as `cargo-hworks hworks ...`
    if args.get(1).is_some_and(|arg| arg == "hworks") {
        args.remove(1);
    }
    match run(Cli::parse_from(args)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), Box<dyn Error>> {
    match cli.command {
        Command::New(args) => Ok(scaffold::new_project(&args)?),
        Command::Add(args) => Ok(scaffold::add(&args)?),
        Command::Make(args) => Ok(scaffold::make(&args)?),
        Command::Openapi {
            out,
            release,
            application,
        } => write(&out, &application.openapi_document(release.as_deref())?),
        Command::Client(Language::Typescript {
            from,
            out,
            release,
            tags,
            application,
        }) => {
            let mut document = match from {
                Some(from) => read_document(&from)?,
                None => serde_json::from_str(&application.openapi_document(release.as_deref())?)?,
            };
            if !tags.is_empty() {
                typescript::keep_tagged(&mut document, &tags)?;
            }
            write_typescript(&document, &out)
        }
        Command::Migrate { application } => application.migrate(),
        Command::Routes { json, application } => {
            let list = application.routes()?;
            print(&if json { list } else { routes::table(&list)? })
        }
    }
}

fn read_document(path: &Path) -> Result<Value, Box<dyn Error>> {
    let text =
        fs::read_to_string(path).map_err(|error| format!("cannot read {path:?}: {error}"))?;
    Ok(serde_json::from_str(&text).map_err(|error| format!("{path:?} is not JSON: {error}"))?)
}

fn write_typescript(document: &Value, out: &Path) -> Result<(), Box<dyn Error>> {
    let client = typescript::generate(document)?;
    for warning in &client.warnings {
        eprintln!("warning: {warning}");
    }
    write(out, &client.code)
}

// `print!` would panic on a closed pipe, as `| head` leaves one.
fn print(text: &str) -> Result<(), Box<dyn Error>> {
    match io::stdout().write_all(text.as_bytes()) {
        Err(error) if error.kind() != io::ErrorKind::BrokenPipe => Err(error.into()),
        _ => Ok(()),
    }
}

fn write(out: &Path, text: &str) -> Result<(), Box<dyn Error>> {
    if let Some(parent) = out.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|error| format!("cannot create {parent:?}: {error}"))?;
    }
    fs::write(out, text).map_err(|error| format!("cannot write {out:?}: {error}"))?;
    Ok(())
}
