use std::borrow::Cow;
use std::env;
use std::fmt;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;
use tracing::{Event, Level as Verbosity, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::filter::{LevelFilter, Targets, filter_fn};
use tracing_subscriber::fmt::format::{Format, Writer};
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields, MakeWriter};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;

const FILTER: &str = "RUST_LOG";
const OWN: &str = "hworks";
// SeaORM puts the options a connection is opened with, password included, in TRACE spans of
// these modules.
const CONNECTIONS: &str = "sea_orm::driver::sqlx_";

// For an application that has set up no logging: its lines are shown beside HWorks' own. A
// global subscriber can be set once, so one it has set stays.
pub(crate) fn set_up<W>(to: W)
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    // The unit tests of this crate set their own.
    if cfg!(test) {
        return;
    }
    let asked = env::var_os(FILTER).filter(|text| !text.is_empty());
    let read = asked.as_ref().and_then(|text| filter(text.to_str()?));
    let unread = asked.is_some() && read.is_none();
    let lines = tracing_subscriber::fmt::layer()
        .event_format(Lines(Format::default()))
        .with_writer(to)
        .with_ansi(false)
        // Or a closed stderr would panic whatever logs.
        .log_internal_errors(false)
        .with_filter(read.unwrap_or_else(usual));
    // Over whatever the variable asks for.
    let no_passwords = filter_fn(|line| {
        *line.level() != Verbosity::TRACE || !line.target().starts_with(CONNECTIONS)
    });
    let subscriber = tracing_subscriber::registry()
        .with(lines)
        .with(no_passwords);
    if tracing::subscriber::set_global_default(subscriber).is_ok() && unread {
        warn("RUST_LOG is not a filter HWorks can read, so the level is info");
    }
}

fn filter(text: &str) -> Option<Targets> {
    let directives = text.split(',').map(str::trim).filter(|d| !d.is_empty());
    directives.collect::<Vec<_>>().join(",").parse().ok()
}

// Without a line for each SQL statement, which shows whatever is written into it.
fn usual() -> Targets {
    Targets::new()
        .with_default(LevelFilter::INFO)
        .with_target("sqlx::", LevelFilter::WARN)
}

// HWorks' own lines read as they do with no subscriber.
struct Lines(Format);

impl<S, N> FormatEvent<S, N> for Lines
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        context: &FmtContext<'_, S, N>,
        mut out: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        if event.metadata().target() != OWN {
            return self.0.format_event(context, out, event);
        }
        out.write_str("HWorks: ")?;
        context.field_format().format_fields(out.by_ref(), event)?;
        writeln!(out)
    }
}

#[derive(Clone, Copy)]
enum Level {
    Info,
    Warn,
    Error,
}

pub(crate) fn info(message: &str) {
    write(Level::Info, message);
}

pub(crate) fn warn(message: &str) {
    write(Level::Warn, message);
}

pub(crate) fn error(message: &str) {
    write(Level::Error, message);
}

// For a line that clients can cause as often as they like, which is written once a minute.
#[derive(Default)]
pub(crate) struct Minutely(Mutex<Option<Instant>>);

impl Minutely {
    pub(crate) fn due(&self) -> bool {
        const MINUTE: Duration = Duration::from_secs(60);
        let mut last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let due = last.is_none_or(|last| last.elapsed() >= MINUTE);
        if due {
            *last = Some(Instant::now());
        }
        due
    }
}

fn write(level: Level, message: &str) {
    let message = escape(message);
    if tracing::dispatcher::has_been_set() {
        match level {
            Level::Info => tracing::info!(target: OWN, "{message}"),
            Level::Warn => tracing::warn!(target: OWN, "{message}"),
            Level::Error => tracing::error!(target: OWN, "{message}"),
        }
    } else {
        eprintln!("HWorks: {message}");
    }
}

fn escape(message: &str) -> Cow<'_, str> {
    if !message.chars().any(char::is_control) {
        return Cow::Borrowed(message);
    }
    let mut out = String::with_capacity(message.len());
    for c in message.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

// What is logged, for the unit tests of this crate. The process has one subscriber: with one for
// each test, tracing lets a thread that has none mark a log line unwanted for every thread. A
// test reads what its own thread logged.
#[cfg(test)]
pub(crate) mod captured {
    use std::cell::RefCell;
    use std::fmt::Debug;
    use std::sync::Once;

    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};

    thread_local! {
        static LINES: RefCell<Vec<(tracing::Level, String)>> = const { RefCell::new(Vec::new()) };
    }

    struct Capture;

    impl tracing::Subscriber for Capture {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn event(&self, event: &tracing::Event<'_>) {
            struct Line(String);
            impl Visit for Line {
                fn record_debug(&mut self, _: &Field, value: &dyn Debug) {
                    self.0.push_str(&format!("{value:?}"));
                }
            }
            let mut line = Line(String::new());
            event.record(&mut line);
            let level = *event.metadata().level();
            LINES.with_borrow_mut(|lines| lines.push((level, line.0)));
        }

        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _: &Id, _: &Record<'_>) {}

        fn record_follows_from(&self, _: &Id, _: &Id) {}

        fn enter(&self, _: &Id) {}

        fn exit(&self, _: &Id) {}
    }

    // A test calls this first: it starts its own list.
    pub(crate) fn start() {
        static SET: Once = Once::new();
        SET.call_once(|| tracing::subscriber::set_global_default(Capture).unwrap());
        LINES.with_borrow_mut(Vec::clear);
    }

    pub(crate) fn lines() -> Vec<(tracing::Level, String)> {
        LINES.with_borrow(Clone::clone)
    }
}
