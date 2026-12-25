// Its own test binary, because it listens to everything the process logs.
#![cfg(all(feature = "postgres", feature = "mysql"))]

use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hworks::prelude::*;
use hworks::sea_orm::ConnectOptions;
use tracing_subscriber::fmt::format::FmtSpan;

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// Of a URL, only the scheme and the host get into an error or a log line.
#[tokio::test]
async fn nothing_but_the_scheme_and_host_of_a_url_reaches_the_logs_even_at_trace() {
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_span_events(FmtSpan::FULL)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();

    let mut errors = Vec::new();
    for url in [
        "postgres://userzz:s3cret@db.invalid/dbzz?sslmode=require",
        "postgres://userzz@db.invalid/dbzz?sslmode=require&password=s3cret",
        "mysql://userzz:s3cret@db.invalid/dbzz?ssl-mode=REQUIRED",
    ] {
        let mut options = ConnectOptions::new(url);
        options.connect_timeout(Duration::from_millis(500));
        for app in [App::new().database(url), App::new().database(options)] {
            errors.push(start(app).await);
        }
    }
    // Parameters hworks does not pass on, which the driver would log.
    for url in [
        "postgres://userzz@db.invalid/dbzz?sslmode=require&password=ab&s3cret",
        "postgres://userzz@db.invalid/dbzz?sslmode=require&sslpassword=s3cret",
        "postgres://userzz@db.invalid/dbzz?sslmode=require&pwd=s3cret",
        "mysql://userzz@db.invalid/dbzz;password=s3cret",
        "sqlite:dbzz.db?s3cret=1",
    ] {
        errors.push(start(App::new().database(url)).await);
    }

    let text = logs.0.lock().unwrap_or_else(PoisonError::into_inner);
    let text = String::from_utf8_lossy(&text);
    // SeaORM's spans were listened to, and they name the server.
    assert!(text.contains("db.invalid"), "{text}");
    assert!(!text.contains("s3cret"), "{text}");
    // Options the application gives are its own; what it gives as a URL stays in it.
    for error in &errors {
        for part in ["s3cret", "userzz", "dbzz"] {
            assert!(!error.contains(part), "{error}");
        }
    }
    for part in ["userzz", "dbzz"] {
        assert!(!text.contains(part), "{text}");
    }
}

async fn start(app: App) -> String {
    let started = app.without_discovery().assemble().start(Default::default());
    started.await.err().unwrap().to_string()
}
