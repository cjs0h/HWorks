use std::env;
use std::error::Error;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{self, PathBuf};
use std::process::{self, Command};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::Args;

// The developer's application, as `cargo run` finds it from the current directory.
#[derive(Args)]
pub struct Application {
    #[arg(
        short,
        long,
        value_name = "name",
        help = "Package with the application"
    )]
    package: Option<String>,
    #[arg(long, value_name = "name", help = "Binary of the application")]
    bin: Option<String>,
    #[arg(long, value_name = "list", help = "Cargo features to build it with")]
    features: Vec<String>,
}

impl Application {
    pub fn migrate(&self) -> Result<(), Box<dyn Error>> {
        self.run(&Scratch::new()?, "migrate", &[])
    }

    // Builds and runs the application, which does `command` in place of serving.
    fn run(
        &self,
        scratch: &Scratch,
        command: &str,
        variables: &[(&str, &OsStr)],
    ) -> Result<(), Box<dyn Error>> {
        let report = scratch.0.join("report");
        let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut run = Command::new(cargo);
        run.arg("run");
        for (flag, value) in [("--package", &self.package), ("--bin", &self.bin)] {
            if let Some(value) = value {
                run.args([flag, value]);
            }
        }
        for features in &self.features {
            run.args(["--features", features]);
        }
        // What is printed to stdout is the list, without what the application says on the way.
        if command == "routes" {
            run.stdout(io::stderr());
        }
        // What the shell still holds from another run must not steer this one.
        run.env("HWORKS_COMMAND", command)
            .env_remove("HWORKS_OUT")
            .env_remove("HWORKS_RELEASE")
            .env("HWORKS_REPORT", &report)
            .envs(variables.iter().copied());
        let status = run
            .status()
            .map_err(|error| format!("cannot run cargo: {error}"))?;
        if !status.success() {
            return Err(format!("`cargo run` for `{command}` failed ({status})").into());
        }
        // Not there when the application never took the job up.
        let report = fs::read_to_string(&report).unwrap_or_default();
        Ok(check_report(command, &report)?)
    }

    // The application's endpoints, which it lists in a file for us.
    pub fn routes(&self) -> Result<String, Box<dyn Error>> {
        let scratch = Scratch::new()?;
        let file = scratch.0.join("routes.json");
        self.run(&scratch, "routes", &[("HWORKS_OUT", file.as_os_str())])?;
        Ok(fs::read_to_string(&file)
            .map_err(|error| format!("cannot read the application's list: {error}"))?)
    }

    // The application's OpenAPI document, which it writes to a file for us.
    pub fn openapi_document(&self, release: Option<&str>) -> Result<String, Box<dyn Error>> {
        let scratch = Scratch::new()?;
        let file = scratch.0.join("openapi.json");
        let mut variables = vec![("HWORKS_OUT", file.as_os_str())];
        if let Some(release) = release {
            variables.push(("HWORKS_RELEASE", release.as_ref()));
        }
        self.run(&scratch, "openapi", &variables)?;
        Ok(fs::read_to_string(&file)
            .map_err(|error| format!("cannot read the application's document: {error}"))?)
    }
}

// An application may exit with status 0 and not have done the job: it must have taken the job
// up, and have finished it every time it did.
fn check_report(command: &str, report: &str) -> Result<(), String> {
    let count = |word| report.lines().filter(|line| *line == word).count();
    if count("failed") > 0 {
        return Err(format!(
            "the application reported that `{command}` failed, although it exited with status 0"
        ));
    }
    if count("started") == 0 || count("done") < count("started") {
        return Err(format!(
            "the application ended without reporting that `{command}` was done: its main must \
             call serve() or into_router() on its App, and wait for it"
        ));
    }
    Ok(())
}

// A directory of this run's own, removed with what is in it.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self, Box<dyn Error>> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let name = format!("cargo-hworks-{}-{now}", process::id());
        let directory = path::absolute(env::temp_dir().join(name))?;
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        // Fails if the name is taken, so nothing put there beforehand is used.
        builder
            .create(&directory)
            .map_err(|error| format!("cannot create {directory:?}: {error}"))?;
        Ok(Self(directory))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::check_report;

    #[test]
    fn only_a_report_of_finished_jobs_and_no_failure_is_success() {
        for report in ["started\ndone\n", "started\nstarted\ndone\ndone\n"] {
            assert_eq!(check_report("migrate", report), Ok(()), "{report:?}");
        }
        for (report, why) in [
            ("", "without reporting"),
            ("started\n", "without reporting"),
            // One of two was left unfinished.
            ("started\nstarted\ndone\n", "without reporting"),
            ("started\nfailed\n", "reported that"),
            ("started\ndone\nstarted\nfailed\n", "reported that"),
            // A start that refused took up no job.
            ("started\ndone\nfailed\n", "reported that"),
        ] {
            let error = check_report("migrate", report).unwrap_err();
            assert!(error.contains(why), "{report:?}: {error}");
        }
    }
}
