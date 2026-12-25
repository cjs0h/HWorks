use std::env::{self, VarError};
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use super::{App, Assembled, Model, routes};
use crate::errors::StartupError;
use crate::log;

const COMMAND: &str = "HWORKS_COMMAND";
const OUT: &str = "HWORKS_OUT";
const RELEASE: &str = "HWORKS_RELEASE";
const REPORT: &str = "HWORKS_REPORT";

// For `Assembled::start`, which hands out a running application and so cannot do a job in
// place of one.
pub(super) fn refuse() -> Result<(), StartupError> {
    if env::var_os(COMMAND).is_none() {
        return Ok(());
    }
    // An application that goes on regardless has still not done the job.
    record("failed")?;
    Err(StartupError::new(format!(
        "{COMMAND} is set, and `Assembled::start` cannot run it: start with App::serve, \
         App::serve_with_shutdown, App::serve_listener or App::into_router, or unset {COMMAND}"
    )))
}

// Tells `cargo hworks`, which does not take an exit status of 0 to mean that the job was done.
fn record(word: &str) -> Result<(), StartupError> {
    let Some(report) = env::var_os(REPORT) else {
        return Ok(());
    };
    fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&report)
        // In one write, as two jobs may report at once.
        .and_then(|mut file| file.write_all(format!("{word}\n").as_bytes()))
        .map_err(|error| StartupError::new(format!("cannot write {report:?}: {error}")))
}

// The file a job writes.
fn out(command: &str, file: Option<OsString>) -> Result<PathBuf, StartupError> {
    let file = file.filter(|file| !file.is_empty()).ok_or_else(|| {
        StartupError::new(format!(
            "{COMMAND}={command} needs {OUT}, the file to write"
        ))
    })?;
    Ok(file.into())
}

// One job to do in place of serving, asked for by `cargo hworks` or by a deployment.
pub(super) enum Command {
    OpenApi {
        out: PathBuf,
        release: Option<String>,
    },
    Migrate,
    Routes {
        out: PathBuf,
    },
}

impl Command {
    // Anything in `HWORKS_COMMAND` that is not a command stops the start: it never serves.
    pub(super) fn requested() -> Result<Option<Self>, StartupError> {
        let Some(name) = env::var_os(COMMAND) else {
            return Ok(None);
        };
        match name.to_str() {
            Some("openapi") => Self::openapi(env::var_os(OUT), env::var(RELEASE)).map(Some),
            Some("migrate") => Ok(Some(Self::Migrate)),
            Some("routes") => Ok(Some(Self::Routes {
                out: out("routes", env::var_os(OUT))?,
            })),
            _ => Err(StartupError::new(format!(
                "{COMMAND} is {name:?}, which is not a command: use \"openapi\", \"migrate\" or \
                 \"routes\", or unset it to serve"
            ))),
        }
    }

    fn openapi(
        file: Option<OsString>,
        release: Result<String, VarError>,
    ) -> Result<Self, StartupError> {
        let out = out("openapi", file)?;
        let release = match release {
            Ok(name) => Some(name),
            Err(VarError::NotPresent) => None,
            Err(VarError::NotUnicode(_)) => {
                return Err(StartupError::new(format!("{RELEASE} is not valid UTF-8")));
            }
        };
        Ok(Self::OpenApi { out, release })
    }

    pub(super) async fn run(self, app: App) -> Result<(), StartupError> {
        record("started")?;
        let done = self.carry_out(app).await;
        match done {
            Ok(()) => record("done"),
            Err(error) => {
                // The job's own error says more than one about the report would.
                let _ = record("failed");
                Err(error)
            }
        }
    }

    // Nothing is started: no listener, start step, factory or background work.
    async fn carry_out(self, app: App) -> Result<(), StartupError> {
        // Only the model is kept: `serve` must stay `Send`, and an `App` is not `Sync`.
        let Assembled {
            model,
            problems,
            warnings,
            ..
        } = app.assemble();
        if !problems.is_empty() {
            return Err(StartupError::all(problems));
        }
        for warning in &warnings {
            log::warn(warning);
        }
        match self {
            Self::OpenApi { out, release } => openapi(&model, &out, release.as_deref()),
            Self::Migrate => Box::pin(migrate(&model)).await,
            Self::Routes { out } => write(&out, &routes::list(&model)),
        }
    }
}

fn openapi(model: &Model, out: &Path, release: Option<&str>) -> Result<(), StartupError> {
    let document = model.openapi_document(release).ok_or_else(|| {
        StartupError::new(match release {
            Some(name) if model.openapi_document(None).is_some() => format!(
                "there is no release `{name}`: declare it with App::openapi_release(\"{name}\", ..)"
            ),
            _ => "the application has no OpenAPI document: add App::openapi(title, version)"
                .to_owned(),
        })
    })?;
    write(out, &format!("{document:#}\n"))
}

fn write(out: &Path, text: &str) -> Result<(), StartupError> {
    let written = || -> std::io::Result<()> {
        if let Some(folder) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(folder)?;
        }
        fs::write(out, text)
    };
    written().map_err(|error| StartupError::new(format!("cannot write {out:?}: {error}")))
}

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
async fn migrate(model: &Model) -> Result<(), StartupError> {
    use crate::database::{connect, tables};

    let db = Box::pin(connect::open(model)).await?;
    let done = Box::pin(tables::bring_up_to_date(&db, model)).await;
    // The work is committed by now, so a pool that does not close cleanly changes nothing.
    let _ = db.close().await;
    done?;
    for line in tables::steps(model) {
        // `println!` would panic on a closed pipe.
        let _ = writeln!(std::io::stdout(), "HWorks: {line}");
    }
    Ok(())
}

#[cfg(not(any(feature = "sqlite", feature = "postgres", feature = "mysql")))]
async fn migrate(_: &Model) -> Result<(), StartupError> {
    Err(StartupError::new(
        "there is no database to migrate: turn on the sqlite, postgres or mysql feature of \
         hworks and add App::database(..)",
    ))
}
