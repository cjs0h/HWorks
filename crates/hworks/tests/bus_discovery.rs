#![forbid(unsafe_code)]

// This test program is a crate that holds a handler and no endpoint.
use std::fmt;
use std::sync::Mutex;

use hworks::prelude::*;

#[command]
pub struct Sweep;

#[command_handler]
pub struct SweepHandler;

impl CommandHandler for SweepHandler {
    type Command = Sweep;

    async fn handle(&self, _: Sweep) -> Result<()> {
        Ok(())
    }
}

static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Capture;

impl tracing::Subscriber for Capture {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct Line(String);
        impl tracing::field::Visit for Line {
            fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn fmt::Debug) {
                self.0.push_str(&format!("{value:?}"));
            }
        }
        let mut line = Line(String::new());
        event.record(&mut line);
        LINES.lock().unwrap().push(line.0);
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn discover_in_may_name_a_crate_that_holds_only_handlers() {
    tracing::subscriber::set_global_default(Capture).unwrap();
    let app = App::new().discover_in(["bus_discovery", "nowhere"]);
    let app = TestApp::new(app).await;
    app.bus().send(Sweep).await.unwrap();

    let lines = LINES.lock().unwrap();
    let warned = |name: &str| {
        let start = format!("discover_in names `{name}`");
        lines.iter().any(|line| line.contains(&start))
    };
    assert!(warned("nowhere"), "{lines:?}");
    assert!(!warned("bus_discovery"), "{lines:?}");
}
