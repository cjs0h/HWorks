#![forbid(unsafe_code)]

// The bus logs the refusals of a name at most once a second in a process, so what they write is
// tested in a program of its own, with one test.

use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use hworks::StatusCode;
use hworks::prelude::*;
use tokio::sync::oneshot;

// The errors that were logged.
static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Capture;

impl tracing::Subscriber for Capture {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::ERROR
    }

    fn event(&self, event: &tracing::Event<'_>) {
        struct Message(String);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let mut message = Message(String::new());
        event.record(&mut message);
        LINES.lock().unwrap().push(message.0);
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

// How many lines there are, and how many refusals they tell of. Any other error fails this.
fn told() -> (u64, u64) {
    let lines = LINES.lock().unwrap();
    let counts = lines.iter().map(|line| {
        let count = line.strip_suffix(" refused since the last such line)");
        let (_, count) = count.and_then(|c| c.rsplit_once('(')).expect(line);
        count.parse::<u64>().expect(line)
    });
    (lines.len() as u64, counts.sum())
}

// At most one line for each second since `started`, after `before` lines.
fn assert_a_handful(before: u64, started: Instant) {
    let lines = told().0 - before;
    let seconds = started.elapsed().as_secs();
    assert!(
        (1..=seconds + 1).contains(&lines),
        "{lines} lines in {seconds} s"
    );
}

#[event]
pub struct Unwanted;

#[event_handler]
pub struct OnUnwanted;

impl EventHandler for OnUnwanted {
    type Event = Unwanted;

    async fn handle(&self, _: &Unwanted) -> Result<()> {
        Ok(())
    }
}

// Its handler holds the only place there is, so that what it publishes is refused.
#[event]
pub struct Wanted;

#[event_handler]
pub struct OnWanted {
    bus: Bus,
}

impl EventHandler for OnWanted {
    type Event = Wanted;

    async fn handle(&self, _: &Wanted) -> Result<()> {
        self.bus.publish(Unwanted).await
    }
}

// A second name that is refused for want of room.
#[event]
pub struct Payment;

#[event_handler]
pub struct OnPayment;

impl EventHandler for OnPayment {
    type Event = Payment;

    async fn handle(&self, _: &Payment) -> Result<()> {
        Ok(())
    }
}

#[event]
pub struct Paying;

#[event_handler]
pub struct OnPaying {
    bus: Bus,
}

impl EventHandler for OnPaying {
    type Event = Paying;

    async fn handle(&self, _: &Paying) -> Result<()> {
        self.bus.publish(Payment).await
    }
}

#[endpoint]
pub struct Order {
    bus: Bus,
}

impl Endpoint for Order {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/order").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        self.bus.publish(Wanted).await?;
        Ok(NoContent)
    }
}

#[endpoint]
pub struct Feed {
    bus: Bus,
}

impl Endpoint for Feed {
    type Request = ();
    type Response = EventStream<u32>;

    fn configure(c: &mut Config<Self>) {
        c.get("/feed").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<EventStream<u32>> {
        let bus = self.bus.clone();
        Ok(EventStream::new("feed", move |_| async move {
            bus.publish(Wanted).await
        }))
    }
}

#[command]
pub struct Again;

#[command_handler]
pub struct AgainHandler {
    bus: Bus,
}

impl CommandHandler for AgainHandler {
    type Command = Again;

    async fn handle(&self, _: Again) -> Result<()> {
        self.bus.send(Again).await
    }
}

fn one_place() -> App {
    App::new()
        .without_discovery()
        .event_handler::<OnWanted>()
        .event_handler::<OnUnwanted>()
        .max_running_event_handlers(1)
}

fn last_line_says(part: &str) {
    let lines = LINES.lock().unwrap();
    let last = lines.last().unwrap();
    assert!(last.contains(part), "{last}");
}

#[tokio::test]
async fn a_hundred_thousand_refusals_write_a_handful_of_lines() {
    tracing::subscriber::set_global_default(Capture).unwrap();
    let app = one_place()
        .endpoint::<Order>()
        .endpoint::<Feed>()
        .event_handler::<OnPaying>()
        .event_handler::<OnPayment>()
        .command_handler::<AgainHandler>();
    let app = TestApp::new(app).await;
    let bus = app.bus();

    // Each runs a handler, which is refused and fails for that: every caller is told.
    let started = Instant::now();
    for n in 0..100_000 {
        let error = bus.publish(Wanted).await.expect_err("it took");
        assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR, "{n}");
    }
    assert_a_handful(0, started);

    // A request and an event stream that end for the same reason add nothing of their own.
    let reply = app.call::<Order>(()).await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let mut events = app.stream::<Feed>(()).await;
    assert!(events.next().await.is_none());

    // The first refusal of another name is said at once, however many the first one has.
    assert!(bus.publish(Paying).await.is_err());
    last_line_says("`Payment` was not published");

    // What was left is told without another refusal.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(told().1, 100_003);

    // The depth limit is said the same way.
    let (before, refused) = told();
    let started = Instant::now();
    for _ in 0..10_000 {
        assert!(bus.send(Again).await.is_err());
    }
    assert_a_handful(before, started);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(told().1, refused + 10_000);
    last_line_says("`Again` was called from handlers nested more than 32 deep");

    // After a second without one, a refusal is a first one again.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (lines, refused) = told();
    assert!(bus.send(Again).await.is_err());
    assert_eq!(told(), (lines + 1, refused + 1));

    // What is left when an application stops is told before it has stopped.
    let (lend, borrowed) = oneshot::channel();
    let running = one_place()
        .background(move |s| async move {
            let _ = lend.send(s.get::<Bus>().unwrap());
        })
        .assemble()
        .start(Default::default())
        .await
        .unwrap();
    let bus = borrowed.await.unwrap();
    let (_, refused) = told();
    for _ in 0..3 {
        assert!(bus.publish(Wanted).await.is_err());
    }
    let stopping = Instant::now();
    running.shutdown().await;
    assert_eq!(told().1, refused + 3);
    assert!(stopping.elapsed() < Duration::from_millis(900));

    // Refusals after that are still not each logged.
    let (lines, refused) = told();
    let started = Instant::now();
    for _ in 0..1_000 {
        assert!(bus.publish(Wanted).await.is_err());
    }
    assert_a_handful(lines, started);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(told().1, refused + 1_000);
}
