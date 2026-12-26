// The seams that job queues and remote calls are built on. Handlers here have no fields:
// discovery hands them to every other unit test of this crate as well.
use std::any::TypeId;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use serde_json::json;

use super::CommandStream;
use super::JsonText;
use super::seams::{CommandSender, at_depth, catalog, depth};
use super::stream::Sender;
use crate::log::captured;
use crate::prelude::*;
use crate::{AnyCommand, Phase, StartupError, StatusCode, TestApp};

#[command(result = u32)]
struct Double {
    number: u32,
}

#[command_handler]
struct DoubleHandler;

impl CommandHandler for DoubleHandler {
    type Command = Double;

    async fn handle(&self, command: Double) -> Result<u32> {
        match command.number {
            13 => Err(ApiError::invalid("number", "is unlucky")),
            14 => Err(Gone)?,
            15 => panic!("fifteen"),
            number => Ok(number * 2),
        }
    }
}

#[derive(Debug)]
struct Gone;

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("gone")
    }
}

impl std::error::Error for Gone {}

#[command(stream = u32, name = "seam.count")]
struct Count {
    to: u32,
}

#[command_handler]
struct CountHandler;

impl StreamHandler for CountHandler {
    type Command = Count;

    async fn handle(&self, command: Count, out: Sender<u32>) -> Result<()> {
        for i in 0..command.to {
            out.send(i).await?;
        }
        if command.to > 2 {
            Err(Gone)?;
        }
        Ok(())
    }
}

#[command(result = String)]
struct Elsewhere {
    text: String,
}

#[command(stream = String)]
struct ElsewhereStream;

#[event(name = "seam.arrived")]
struct Arrived {
    number: u32,
}

static ARRIVED: Mutex<Vec<u32>> = Mutex::new(Vec::new());

#[event_handler]
struct OnArrived;

impl EventHandler for OnArrived {
    type Event = Arrived;

    async fn handle(&self, event: &Arrived) -> Result<()> {
        if event.number == 0 {
            return Err(ApiError::conflict("zero"));
        }
        ARRIVED.lock().unwrap().push(event.number);
        if event.number == u32::MAX {
            // Holds its place until the test ends.
            std::future::pending::<()>().await;
        }
        Ok(())
    }
}

fn arrived(number: u32) -> bool {
    ARRIVED.lock().unwrap().contains(&number)
}

// Refuses one command that no other test sends.
#[command_middleware]
struct RefusesStreams;

impl CommandMiddleware for RefusesStreams {
    async fn run(&self, command: &str, next: CommandNext) -> Result<CommandOutcome> {
        if command == ElsewhereStream::NAME {
            return Err(ApiError::forbidden());
        }
        Ok(next.run().await)
    }
}

fn app() -> App {
    App::new()
        .without_discovery()
        .command_handler::<DoubleHandler>()
        .command_handler::<CountHandler>()
        .event_handler::<OnArrived>()
        .command_middleware::<RefusesStreams>()
        .map_error(|_: Gone| ApiError::new(StatusCode::GONE, "it is gone"))
}

async fn all(mut items: CommandStream<JsonText>) -> (Vec<JsonText>, Option<ApiError>) {
    let mut got = Vec::new();
    while let Some(item) = items.next().await {
        match item {
            Ok(item) => got.push(item),
            Err(error) => return (got, Some(error)),
        }
    }
    (got, None)
}

#[tokio::test]
async fn a_command_runs_by_name_from_json() {
    let app = TestApp::new(app()).await;
    let bus = app.bus();
    let result = bus
        .send_by_name("Double", json!({ "number": 4 }).into())
        .await;
    assert_eq!(result.unwrap(), json!(8));

    let run = async |payload: serde_json::Value| {
        bus.send_by_name("Double", payload.into())
            .await
            .unwrap_err()
    };
    let error = run(json!({ "number": 13 })).await;
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error.errors().get("number").unwrap(), ["is unlucky"]);
    let error = run(json!({ "number": 14 })).await;
    assert_eq!(
        error.status(),
        StatusCode::GONE,
        "as an endpoint would map it"
    );
    let error = run(json!({ "number": 15 })).await;
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let error = run(json!({ "number": "hunter2" })).await;
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert!(!format!("{error:?}").contains("hunter2"), "{error:?}");

    for name in ["Nothing", "seam.count"] {
        let error = bus.send_by_name(name, json!({ "to": 1 }).into()).await;
        assert_eq!(
            error.unwrap_err().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
}

#[tokio::test]
async fn a_streaming_command_runs_by_name_from_json() {
    let app = TestApp::new(app()).await;
    let bus = app.bus();
    let items = bus
        .stream_by_name("seam.count", json!({ "to": 2 }).into())
        .await;
    let (items, error) = all(items.unwrap()).await;
    assert_eq!(items, [json!(0), json!(1)]);
    assert!(error.is_none());

    let items = bus
        .stream_by_name("seam.count", json!({ "to": 3 }).into())
        .await;
    let (items, error) = all(items.unwrap()).await;
    assert_eq!(items.len(), 3);
    assert_eq!(error.unwrap().status(), StatusCode::GONE);

    for (name, payload) in [
        ("seam.count", json!(1)),
        ("Double", json!({})),
        ("No", json!(1)),
    ] {
        assert!(
            bus.stream_by_name(name, payload.into()).await.is_err(),
            "{name}"
        );
    }
}

#[tokio::test]
async fn an_event_is_delivered_by_name_from_json() {
    let app = TestApp::new(app()).await;
    let bus = app.bus();
    let passed_on = Arc::new(Mutex::new(Vec::new()));
    let seen = passed_on.clone();
    bus.set_tap::<Arrived>(move |payload| {
        seen.lock().unwrap().push(payload);
        Box::pin(async { Ok(()) })
    })
    .unwrap();

    assert!(
        bus.deliver("seam.arrived", json!({ "number": 101 }).into())
            .await
            .is_ok()
    );
    assert!(arrived(101));
    assert!(
        bus.deliver("seam.arrived", json!({ "number": 0 }).into())
            .await
            .is_err()
    );
    assert!(
        bus.deliver("seam.arrived", json!({ "number": "x" }).into())
            .await
            .is_err()
    );
    assert!(
        bus.deliver("Unknown", json!({}).into()).await.is_ok(),
        "nothing failed"
    );
    assert!(
        passed_on.lock().unwrap().is_empty(),
        "taps are not for this"
    );
}

#[tokio::test]
async fn a_tap_receives_each_published_event() {
    let app = TestApp::new(app()).await;
    let bus = app.bus();
    let queue = Arc::new(Mutex::new(Vec::new()));
    let seen = queue.clone();
    bus.set_tap::<Arrived>(move |payload| {
        let seen = seen.clone();
        Box::pin(async move {
            // `publish` waits for this.
            tokio::task::yield_now().await;
            let payload = payload.value();
            if payload["number"] == 103 {
                return Err(ApiError::conflict("the queue is full"));
            }
            if payload["number"] == 0 {
                return Err(ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "no queue"));
            }
            seen.lock().unwrap().push(payload);
            Ok(())
        })
    })
    .unwrap();

    bus.publish(Arrived { number: 102 }).await.unwrap();
    assert_eq!(*queue.lock().unwrap(), [json!({ "number": 102 })]);
    assert!(arrived(102));
    bus.publish_with(Arrived { number: 104 }, Wait::None)
        .await
        .unwrap();
    assert_eq!(queue.lock().unwrap().len(), 2, "queued before it returns");

    let error = bus.publish(Arrived { number: 103 }).await.unwrap_err();
    assert_eq!(error.status(), StatusCode::CONFLICT);
    assert!(arrived(103), "the local handlers run all the same");
    for wait in [Wait::Any, Wait::None] {
        let error = bus.publish_with(Arrived { number: 103 }, wait).await;
        assert_eq!(
            error.unwrap_err().status(),
            StatusCode::CONFLICT,
            "{wait:?}"
        );
    }
    // The handler fails as well: what was not passed on is what is reported.
    let error = bus.publish(Arrived { number: 0 }).await.unwrap_err();
    assert_eq!(error.status(), StatusCode::SERVICE_UNAVAILABLE);
}

// A stand-in for another service.
struct Remote(Arc<Mutex<Vec<(&'static str, JsonText)>>>);

impl CommandSender for Remote {
    fn send(&self, name: &'static str, payload: JsonText) -> BoxFuture<'static, Result<JsonText>> {
        self.0.lock().unwrap().push((name, payload.clone()));
        Box::pin(async move {
            match payload.value()["text"].as_str() {
                Some("refuse") => Err(ApiError::invalid("text", "refused over there")),
                _ => Ok(json!("from afar").into()),
            }
        })
    }

    fn stream(
        &self,
        name: &'static str,
        payload: JsonText,
    ) -> BoxFuture<'static, Result<CommandStream<JsonText>>> {
        self.0.lock().unwrap().push((name, payload));
        Box::pin(async {
            let items = [
                Ok(json!("a").into()),
                Ok(json!("b").into()),
                Err(ApiError::conflict("over there")),
            ];
            Ok(CommandStream::new(futures_util::stream::iter(items)))
        })
    }
}

fn text(text: &str) -> Elsewhere {
    Elsewhere { text: text.into() }
}

#[tokio::test]
async fn a_sender_takes_over_a_command() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let remote = Remote(calls.clone());
    // As the remote calls would set it up.
    let app = app().on_start(Phase::AfterServices, move |startup| async move {
        startup.get::<Bus>()?.set_sender::<Elsewhere>(remote)?;
        Ok(())
    });
    let app = TestApp::new(app).await;
    let bus = app.bus();
    assert!(bus.can_send::<Elsewhere>());
    assert!(bus.can_send::<Double>());
    assert!(!bus.can_send::<ElsewhereStream>());

    assert_eq!(bus.send(text("hi")).await.unwrap(), "from afar");
    let error = bus.send(text("refuse")).await.unwrap_err();
    assert_eq!(error.errors().get("text").unwrap(), ["refused over there"]);
    let result = bus
        .send_by_name("Elsewhere", json!({ "text": "n" }).into())
        .await;
    assert_eq!(result.unwrap(), json!("from afar"));
    let (name, payload) = calls.lock().unwrap()[0].clone();
    assert_eq!(
        (name, payload.value()),
        ("Elsewhere", json!({ "text": "hi" }))
    );
    assert_eq!(calls.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn a_sender_takes_over_a_stream_inside_the_middleware() {
    #[command(stream = String)]
    struct Far;

    let calls = Arc::new(Mutex::new(Vec::new()));
    let app = TestApp::new(app()).await;
    let bus = app.bus();
    bus.set_sender::<Far>(Remote(calls.clone())).unwrap();
    bus.set_sender::<ElsewhereStream>(Remote(calls.clone()))
        .unwrap();

    let mut items: CommandStream<String> = bus.stream(Far).await.unwrap();
    assert_eq!(items.next().await.unwrap().unwrap(), "a");
    assert_eq!(items.next().await.unwrap().unwrap(), "b");
    let error = items.next().await.unwrap().unwrap_err();
    assert_eq!(error.status(), StatusCode::CONFLICT);
    assert!(items.next().await.is_none());

    let (items, error) = all(bus.stream_by_name("Far", json!(null).into()).await.unwrap()).await;
    assert_eq!(items, [json!("a"), json!("b")]);
    assert!(error.is_some());

    let error = bus.stream(ElsewhereStream).await.err().unwrap();
    assert_eq!(error.status(), StatusCode::FORBIDDEN);
    let error = bus
        .stream_by_name("ElsewhereStream", json!(null).into())
        .await;
    assert_eq!(error.err().unwrap().status(), StatusCode::FORBIDDEN);
}

#[test]
fn what_the_application_handles_can_be_listed() {
    let seen = Arc::new(Mutex::new(None));
    let into = seen.clone();
    let app = app().check(move |model, _| *into.lock().unwrap() = Some(catalog(model)));
    assert!(app.assemble().problems().is_empty());
    let catalog = seen.lock().unwrap().take().unwrap();

    let commands: Vec<_> = catalog
        .commands
        .iter()
        .map(|c| (c.name, c.type_id, c.streams))
        .collect();
    assert_eq!(
        commands,
        [
            ("seam.count", TypeId::of::<Count>(), true),
            ("Double", TypeId::of::<Double>(), false),
        ]
    );
    assert!(catalog.commands[1].type_name.ends_with("::Double"));
    let events: Vec<_> = catalog.events.iter().map(|e| (e.name, e.type_id)).collect();
    assert_eq!(events, [("seam.arrived", TypeId::of::<Arrived>())]);
    assert!(catalog.has_handler(TypeId::of::<Double>()));
    assert!(!catalog.has_handler(TypeId::of::<Elsewhere>()));
}

// A test calls this first: it starts its own list.
fn capture_logs() {
    captured::start();
}

fn logged(part: &str) -> bool {
    captured::lines()
        .iter()
        .any(|(_, line)| line.contains(part))
}

#[tokio::test]
async fn a_refused_send_gives_up_the_thread() {
    let (items, receiver) = tokio::sync::mpsc::channel(1);
    drop(receiver);
    let sender = Sender(items);
    // One poll does not answer.
    assert!(sender.send(1).now_or_never().is_none());
    assert!(sender.send(1).await.is_err());
}

mod theirs {
    use crate::prelude::*;

    #[command(result = String, name = "seam.same")]
    pub(super) struct Same {
        pub(super) text: String,
    }

    #[event(name = "seam.news")]
    pub(super) struct News;

    #[command(name = "seam.report")]
    pub(super) struct Report;

    #[command(name = "seam.other")]
    pub(super) struct Other;

    #[event(name = "seam.arrived")]
    pub(super) struct Landed;
}

#[command(result = String, name = "seam.same")]
struct Ours;

#[command_handler]
struct OursHandler;

impl CommandHandler for OursHandler {
    type Command = Ours;

    async fn handle(&self, _: Ours) -> Result<String> {
        Ok("local".into())
    }
}

#[event(name = "seam.news")]
struct News;

#[command(name = "seam.report")]
struct Report;

#[command(name = "seam.other")]
struct Other;

#[event(name = "seam.report")]
struct Reported;

fn refusal(result: std::result::Result<(), StartupError>) -> String {
    result.expect_err("it took").problems().join("; ")
}

fn names_both(why: &str, one: &str, other: &str) {
    assert!(why.contains(one) && why.contains(other), "{why}");
}

#[tokio::test]
async fn a_name_that_a_handled_command_has_is_given_to_no_other() {
    let app = TestApp::new(app().command_handler::<OursHandler>()).await;
    let bus = app.bus();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let why = refusal(bus.set_sender::<theirs::Same>(Remote(calls.clone())));
    names_both(&why, "`Ours`", "`Same`");
    assert!(why.contains("seam.same"), "{why}");
    let why = refusal(bus.set_sender::<Ours>(Remote(calls.clone())));
    names_both(&why, "`OursHandler`", "`seam.same`");

    // What was refused is nowhere: the name and the type still run the handler here.
    assert!(!bus.can_send::<theirs::Same>());
    let result = bus.send_by_name("seam.same", json!(null).into()).await;
    assert_eq!(result.unwrap(), json!("local"));
    assert_eq!(bus.send(Ours).await.unwrap(), "local");
    assert!(calls.lock().unwrap().is_empty());

    let fake = AssertUnwindSafe(|| app.fake_handler::<theirs::Same>(|_| Ok("faked".into())));
    assert!(std::panic::catch_unwind(fake).is_err());
    let result = bus.send_by_name("seam.same", json!(null).into()).await;
    assert_eq!(result.unwrap(), json!("local"));
}

#[tokio::test]
async fn a_name_that_a_sender_a_fake_or_a_tap_has_is_given_to_no_other() {
    let app = TestApp::new(app()).await;
    let bus = app.bus();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let remote = || Remote(calls.clone());

    bus.set_sender::<theirs::Report>(remote()).unwrap();
    bus.set_sender::<theirs::Report>(remote())
        .expect("the same type again");
    // Two types of one short name are told apart by their paths.
    let why = refusal(bus.set_sender::<Report>(remote()));
    names_both(&why, "theirs::Report`", "tests::Report`");
    let fake = AssertUnwindSafe(|| app.fake_handler::<Report>(|_| Ok(())));
    assert!(std::panic::catch_unwind(fake).is_err());

    app.fake_handler::<theirs::Other>(|_| Ok(()));
    let why = refusal(bus.set_sender::<Other>(remote()));
    names_both(&why, "theirs::Other`", "tests::Other`");

    let tap = |_: JsonText| -> BoxFuture<'static, Result<()>> { Box::pin(async { Ok(()) }) };
    bus.set_tap::<theirs::News>(tap).unwrap();
    bus.set_tap::<theirs::News>(tap)
        .expect("the same type again");
    let why = refusal(bus.set_tap::<News>(tap));
    names_both(&why, "theirs::News`", "tests::News`");
    // Against a handled event, and a command and an event may share a name.
    let why = refusal(bus.set_tap::<theirs::Landed>(tap));
    names_both(&why, "`Arrived`", "`Landed`");
    bus.set_tap::<Reported>(tap).unwrap();
}

#[tokio::test]
async fn the_names_that_can_be_sent_are_listed() {
    let app = TestApp::new(app().command_handler::<OursHandler>()).await;
    let bus = app.bus();
    let calls = Arc::new(Mutex::new(Vec::new()));
    // The handlers of a streaming command are not for this.
    assert_eq!(bus.sendable(), ["Double", "seam.same"]);

    bus.set_sender::<Elsewhere>(Remote(calls.clone())).unwrap();
    assert!(
        bus.set_sender::<theirs::Same>(Remote(calls.clone()))
            .is_err()
    );
    app.fake_handler::<theirs::Other>(|_| Ok(()));
    app.fake_handler::<Double>(|_| Ok(0));
    app.fake_stream_handler::<ElsewhereStream>(|_| Ok(Vec::new()));
    assert_eq!(
        bus.sendable(),
        ["Double", "Elsewhere", "seam.other", "seam.same"]
    );
}

#[tokio::test]
async fn a_tap_belongs_to_a_type() {
    let app = TestApp::new(app()).await;
    let bus = app.bus();
    let passed_on = Arc::new(Mutex::new(0));
    let seen = passed_on.clone();
    bus.set_tap::<theirs::News>(move |_| {
        *seen.lock().unwrap() += 1;
        Box::pin(async { Ok(()) })
    })
    .unwrap();
    // Another type of the same name, never tied to anything itself.
    bus.publish(News).await.unwrap();
    assert_eq!(*passed_on.lock().unwrap(), 0);
    bus.publish(theirs::News).await.unwrap();
    assert_eq!(*passed_on.lock().unwrap(), 1);
}

fn unwritable<S: serde::Serializer>(_: &u32, _: S) -> std::result::Result<S::Ok, S::Error> {
    Err(serde::ser::Error::custom("it cannot be written"))
}

#[event(name = "seam.odd")]
struct Odd {
    #[serde(serialize_with = "unwritable")]
    number: u32,
}

static ODD: Mutex<Vec<u32>> = Mutex::new(Vec::new());

#[event_handler]
struct OnOdd;

impl EventHandler for OnOdd {
    type Event = Odd;

    async fn handle(&self, event: &Odd) -> Result<()> {
        ODD.lock().unwrap().push(event.number);
        Ok(())
    }
}

#[tokio::test]
async fn an_event_that_cannot_be_passed_on_still_reaches_its_local_handlers() {
    capture_logs();
    let app = TestApp::new(app().event_handler::<OnOdd>()).await;
    let bus = app.bus();
    let ran = |number| ODD.lock().unwrap().contains(&number);
    // Without a tap nothing has to be written.
    bus.publish(Odd { number: 1 }).await.unwrap();
    assert!(ran(1));

    bus.set_tap::<Odd>(|_| Box::pin(async { Ok(()) })).unwrap();
    let error = bus.publish(Odd { number: 2 }).await.unwrap_err();
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(ran(2));
    assert!(logged("the event `seam.odd` was not passed on"));

    let any = bus.publish_with(Odd { number: 3 }, Wait::Any).await;
    assert!(any.is_err() && ran(3));
    assert!(
        bus.publish_with(Odd { number: 4 }, Wait::None)
            .await
            .is_err()
    );
    while !ran(4) {
        tokio::task::yield_now().await;
    }
}

#[command_middleware]
struct Refuses;

impl CommandMiddleware for Refuses {
    async fn run(&self, _: &str, _: CommandNext) -> Result<CommandOutcome> {
        Err(ApiError::forbidden())
    }
}

#[tokio::test]
async fn nothing_of_a_sender_runs_unless_the_middleware_lets_the_command_through() {
    let app = App::new()
        .without_discovery()
        .command_middleware::<Refuses>();
    let app = TestApp::new(app).await;
    let bus = app.bus();
    let calls = Arc::new(Mutex::new(Vec::new()));
    bus.set_sender::<Elsewhere>(Remote(calls.clone())).unwrap();
    bus.set_sender::<ElsewhereStream>(Remote(calls.clone()))
        .unwrap();

    let refused = |error: ApiError| assert_eq!(error.status(), StatusCode::FORBIDDEN);
    refused(bus.send(text("x")).await.unwrap_err());
    let by_name = bus
        .send_by_name("Elsewhere", json!({ "text": "x" }).into())
        .await;
    refused(by_name.unwrap_err());
    refused(bus.stream(ElsewhereStream).await.err().unwrap());
    let by_name = bus
        .stream_by_name("ElsewhereStream", json!(null).into())
        .await;
    refused(by_name.err().unwrap());
    assert!(calls.lock().unwrap().is_empty(), "{:?}", calls.lock());
}

struct Explodes;

impl serde::Serialize for Explodes {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_unit()
    }
}

impl<'de> serde::Deserialize<'de> for Explodes {
    fn deserialize<D: serde::Deserializer<'de>>(_: D) -> std::result::Result<Self, D::Error> {
        panic!("the decoder broke")
    }
}

#[event(name = "seam.mine")]
struct Mine {
    #[allow(dead_code)]
    part: Explodes,
}

#[event_handler]
struct OnMine;

impl EventHandler for OnMine {
    type Event = Mine;

    async fn handle(&self, _: &Mine) -> Result<()> {
        Ok(())
    }
}

#[command(name = "seam.defuse")]
struct Defuse {
    #[allow(dead_code)]
    part: Explodes,
}

#[command_handler]
struct DefuseHandler;

impl CommandHandler for DefuseHandler {
    type Command = Defuse;

    async fn handle(&self, _: Defuse) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_decoder_that_panics_is_a_logged_failure() {
    capture_logs();
    let app = app()
        .event_handler::<OnMine>()
        .command_handler::<DefuseHandler>();
    let app = TestApp::new(app).await;
    let bus = app.bus();
    assert!(
        bus.deliver("seam.mine", json!({ "part": 1 }).into())
            .await
            .is_err()
    );
    assert!(logged(
        "the payload of the event `seam.mine` cannot be read: the code that reads or writes it \
         panicked"
    ));
    let error = bus
        .send_by_name("seam.defuse", json!({ "part": 1 }).into())
        .await;
    assert_eq!(
        error.unwrap_err().status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(logged(
        "the payload is not a valid `seam.defuse`: the code that reads or writes it panicked"
    ));
    assert!(
        !logged("the decoder broke"),
        "what it panics with may quote"
    );
}

// A sender that panics before it has made a future.
struct Broken;

impl CommandSender for Broken {
    fn send(&self, _: &'static str, _: JsonText) -> BoxFuture<'static, Result<JsonText>> {
        panic!("the sender broke")
    }

    fn stream(
        &self,
        _: &'static str,
        _: JsonText,
    ) -> BoxFuture<'static, Result<CommandStream<JsonText>>> {
        panic!("the sender broke")
    }
}

#[tokio::test]
async fn a_sender_that_panics_is_a_logged_failure() {
    #[command(stream = u32)]
    struct Lost;

    capture_logs();
    let app = TestApp::new(app()).await;
    let bus = app.bus();
    bus.set_sender::<Lost>(Broken).unwrap();
    bus.set_sender::<Elsewhere>(Broken).unwrap();
    let failed = |error: ApiError| assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    failed(bus.stream(Lost).await.err().unwrap());
    failed(
        bus.stream_by_name("Lost", json!(null).into())
            .await
            .err()
            .unwrap(),
    );
    failed(bus.send(text("x")).await.unwrap_err());
    let by_name = bus
        .send_by_name("Elsewhere", json!({ "text": "x" }).into())
        .await;
    failed(by_name.unwrap_err());
    assert!(logged("`the remote sender` panicked while handling `Lost`"));
    assert!(!logged("the sender broke"), "what it panics with may quote");
}

#[tokio::test]
async fn a_fake_wins_over_a_sender() {
    let app = TestApp::new(App::new().without_discovery()).await;
    let bus = app.bus();
    let calls = Arc::new(Mutex::new(Vec::new()));
    bus.set_sender::<Elsewhere>(Remote(calls.clone())).unwrap();
    bus.set_sender::<ElsewhereStream>(Remote(calls.clone()))
        .unwrap();
    app.fake_handler::<Elsewhere>(|_| Ok("faked".into()));
    app.fake_stream_handler::<ElsewhereStream>(|_| Ok(vec!["faked".into()]));

    assert_eq!(bus.send(text("x")).await.unwrap(), "faked");
    let by_name = bus
        .send_by_name("Elsewhere", json!({ "text": "x" }).into())
        .await;
    assert_eq!(by_name.unwrap(), json!("faked"));
    let mut items = bus.stream(ElsewhereStream).await.unwrap();
    assert_eq!(items.next().await.unwrap().unwrap(), "faked");
    let items = bus
        .stream_by_name("ElsewhereStream", json!(null).into())
        .await;
    assert_eq!(all(items.unwrap()).await.0, [json!("faked")]);
    assert!(calls.lock().unwrap().is_empty());
}

// Stands for another application that sends everything back. With `crosses` as over a network:
// in a task of its own, which is told how deep the call is.
#[derive(Clone)]
struct Back {
    other: Arc<OnceLock<Bus>>,
    crosses: bool,
    hops: Arc<AtomicU32>,
}

impl Back {
    fn over<T: Send + 'static, F>(&self, call: impl FnOnce(Bus) -> F) -> BoxFuture<'static, T>
    where
        F: Future<Output = T> + Send + 'static,
    {
        self.hops.fetch_add(1, Ordering::SeqCst);
        let there = call(self.other.get().unwrap().clone());
        if self.crosses {
            let told = depth();
            Box::pin(async move { tokio::spawn(at_depth(told, there)).await.unwrap() })
        } else {
            Box::pin(there)
        }
    }
}

impl CommandSender for Back {
    fn send(&self, name: &'static str, payload: JsonText) -> BoxFuture<'static, Result<JsonText>> {
        self.over(|bus| async move { bus.send_by_name(name, payload).await })
    }

    fn stream(
        &self,
        name: &'static str,
        payload: JsonText,
    ) -> BoxFuture<'static, Result<CommandStream<JsonText>>> {
        self.over(|bus| async move { bus.stream_by_name(name, payload).await })
    }
}

#[tokio::test]
async fn a_loop_through_two_applications_ends_at_the_depth_of_a_chain() {
    for crosses in [false, true] {
        let hops = Arc::new(AtomicU32::new(0));
        let apps = [
            TestApp::new(App::new().without_discovery()).await,
            TestApp::new(App::new().without_discovery()).await,
        ];
        for (here, there) in [(0, 1), (1, 0)] {
            let other = Arc::new(OnceLock::new());
            assert!(other.set(apps[there].bus()).is_ok());
            let back = Back {
                other,
                crosses,
                hops: hops.clone(),
            };
            let bus = apps[here].bus();
            bus.set_sender::<Elsewhere>(back.clone()).unwrap();
            bus.set_sender::<ElsewhereStream>(back).unwrap();
        }
        let bus = apps[0].bus();
        let ends = |error: ApiError| {
            assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(hops.swap(0, Ordering::SeqCst), 32, "crosses: {crosses}");
        };
        ends(bus.send(text("x")).await.unwrap_err());
        let by_name = bus
            .send_by_name("Elsewhere", json!({ "text": "x" }).into())
            .await;
        ends(by_name.unwrap_err());
        ends(bus.stream(ElsewhereStream).await.err().unwrap());
        let by_name = bus
            .stream_by_name("ElsewhereStream", json!(null).into())
            .await;
        ends(by_name.err().unwrap());
    }
}

#[tokio::test]
async fn the_depth_of_a_chain_can_be_read_and_set() {
    let app = TestApp::new(app()).await;
    let bus = app.bus();
    assert_eq!(depth(), 0);
    assert_eq!(at_depth(7, async { depth() }).await, 7);

    // What a tap reads, to send it along with the event.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let into = seen.clone();
    bus.set_tap::<Arrived>(move |_| {
        into.lock().unwrap().push(depth());
        Box::pin(async { Ok(()) })
    })
    .unwrap();
    bus.publish(Arrived { number: 108 }).await.unwrap();
    let published = bus.publish_with(Arrived { number: 108 }, Wait::None);
    at_depth(5, published).await.unwrap();
    assert_eq!(*seen.lock().unwrap(), [1, 6]);

    let payload = json!({ "number": 106 });
    assert!(
        at_depth(32, bus.deliver("seam.arrived", payload.into()))
            .await
            .is_err()
    );
    let payload = json!({ "number": 107 });
    assert!(
        at_depth(31, bus.deliver("seam.arrived", payload.into()))
            .await
            .is_ok()
    );
    assert!(!arrived(106) && arrived(107));

    // The number is the word of another process: no more of it is taken than a chain has.
    let error = at_depth(u32::MAX, bus.send(Double { number: 1 })).await;
    assert_eq!(
        error.unwrap_err().status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test(start_paused = true)]
async fn a_tap_that_hangs_is_given_up_after_30_seconds() {
    capture_logs();
    let app = TestApp::new(app()).await;
    let bus = app.bus();
    bus.set_tap::<Arrived>(|_| Box::pin(std::future::pending()))
        .unwrap();
    let before = tokio::time::Instant::now();
    let publish = bus.publish_with(Arrived { number: 105 }, Wait::None);
    let answer = tokio::time::timeout(Duration::from_secs(600), publish).await;
    let error = answer.expect("the publish hangs").unwrap_err();
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(before.elapsed().as_secs(), 30);
    assert!(arrived(105), "the local handlers run all the same");
    assert!(logged("the event `seam.arrived` was not passed on"));
}

#[tokio::test]
async fn a_publish_past_the_limit_is_not_passed_on_either() {
    let app = TestApp::new(app().max_running_event_handlers(1)).await;
    let bus = app.bus();
    // Takes the only place there is.
    bus.publish_with(Arrived { number: u32::MAX }, Wait::None)
        .await
        .unwrap();
    let tapped = Arc::new(Mutex::new(0));
    let seen = tapped.clone();
    bus.set_tap::<Arrived>(move |_| {
        *seen.lock().unwrap() += 1;
        Box::pin(async { Ok(()) })
    })
    .unwrap();

    for wait in [Wait::Any, Wait::None] {
        let error = bus.publish_with(Arrived { number: 109 }, wait).await;
        assert_eq!(
            error.unwrap_err().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
    assert!(
        bus.deliver("seam.arrived", json!({ "number": 109 }).into())
            .await
            .is_err()
    );
    tokio::task::yield_now().await;
    assert!(!arrived(109));
    assert_eq!(*tapped.lock().unwrap(), 0);
    assert_eq!(app.published::<Arrived>().len(), 1);
    // An event that nothing here handles takes no place.
    bus.publish(News).await.unwrap();
}

// What no log line and no error may show, in the middle of two megabytes.
const MARKER: &str = "4111-1111-1111-1111";

fn large() -> String {
    let half = "x".repeat(1_000_000);
    format!("{half}{MARKER}{half}")
}

fn says_nothing_of_it(errors: &[ApiError]) {
    let lines = captured::lines();
    assert!(!lines.is_empty());
    for (_, line) in &lines {
        assert!(line.len() <= 300, "a line of {} bytes", line.len());
        assert!(!line.contains(MARKER), "{line}");
    }
    for error in errors {
        let told = format!("{error:?} {:?}", error.problem());
        assert!(told.len() <= 400, "an error of {} bytes", told.len());
        assert!(!told.contains(MARKER), "{told}");
    }
}

// Answers with JSON that is not what was asked for, as another version of a service might.
struct Mistyped;

impl CommandSender for Mistyped {
    fn send(&self, _: &'static str, _: JsonText) -> BoxFuture<'static, Result<JsonText>> {
        Box::pin(async { Ok(json!(large()).into()) })
    }

    fn stream(
        &self,
        _: &'static str,
        _: JsonText,
    ) -> BoxFuture<'static, Result<CommandStream<JsonText>>> {
        Box::pin(async {
            let items =
                futures_util::stream::iter([Ok(json!(7).into()), Ok(json!(large()).into())]);
            Ok(CommandStream::new(items))
        })
    }
}

#[command(result = u32)]
struct Counted;

#[command(stream = u32)]
struct Ticks;

#[tokio::test]
async fn an_answer_of_the_wrong_type_is_named_and_never_quoted() {
    capture_logs();
    let app = TestApp::new(app()).await;
    let bus = app.bus();
    bus.set_sender::<Counted>(Mistyped).unwrap();
    bus.set_sender::<Ticks>(Mistyped).unwrap();

    let result = bus.send(Counted).await.unwrap_err();
    let mut items = bus.stream(Ticks).await.unwrap();
    assert_eq!(items.next().await.unwrap().unwrap(), 7);
    let item = items.next().await.unwrap().unwrap_err();
    assert!(items.next().await.is_none());

    assert!(logged("the result of `Counted` cannot be read: data error"));
    assert!(logged("an item of `Ticks` cannot be read: data error"));
    says_nothing_of_it(&[result, item]);
}

fn misread() -> serde_json::Error {
    serde_json::from_value::<u32>(json!(large())).unwrap_err()
}

// A sender whose own reading of JSON fails, or that panics over what it read.
struct Clumsy {
    panics: bool,
}

impl CommandSender for Clumsy {
    fn send(&self, _: &'static str, _: JsonText) -> BoxFuture<'static, Result<JsonText>> {
        let panics = self.panics;
        Box::pin(async move {
            assert!(!panics, "{MARKER}");
            Err(misread().into())
        })
    }

    fn stream(
        &self,
        _: &'static str,
        _: JsonText,
    ) -> BoxFuture<'static, Result<CommandStream<JsonText>>> {
        let panics = self.panics;
        Box::pin(async move {
            let items = futures_util::stream::once(async move {
                assert!(!panics, "{MARKER}");
                Err(misread().into())
            });
            Ok(CommandStream::new(items))
        })
    }
}

// Cannot be written, and says why with the value; read, it panics with it.
struct Leaky;

impl serde::Serialize for Leaky {
    fn serialize<S: serde::Serializer>(&self, _: S) -> std::result::Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom(large()))
    }
}

impl<'de> serde::Deserialize<'de> for Leaky {
    fn deserialize<D: serde::Deserializer<'de>>(_: D) -> std::result::Result<Self, D::Error> {
        panic!("{MARKER}")
    }
}

#[command(name = "seam.leaks")]
struct Leaks {
    leaky: Leaky,
}

#[command(stream = u32, name = "seam.pours")]
struct Pours {
    leaky: Leaky,
}

#[command(name = "seam.takes")]
struct Takes {
    #[allow(dead_code)]
    leaky: Leaky,
}

#[command_handler]
struct TakesHandler;

impl CommandHandler for TakesHandler {
    type Command = Takes;

    async fn handle(&self, _: Takes) -> Result<()> {
        Ok(())
    }
}

#[command(result = Leaky, name = "seam.answers")]
struct Answers;

#[command_handler]
struct AnswersHandler;

impl CommandHandler for AnswersHandler {
    type Command = Answers;

    async fn handle(&self, _: Answers) -> Result<Leaky> {
        Ok(Leaky)
    }
}

#[command(stream = Leaky, name = "seam.lists")]
struct Lists;

#[command_handler]
struct ListsHandler;

impl StreamHandler for ListsHandler {
    type Command = Lists;

    async fn handle(&self, _: Lists, out: Sender<Leaky>) -> Result<()> {
        out.send(Leaky).await
    }
}

#[event(name = "seam.spills")]
struct Spills {
    leaky: Leaky,
}

#[event_handler]
struct OnSpills;

impl EventHandler for OnSpills {
    type Event = Spills;

    async fn handle(&self, event: &Spills) -> Result<()> {
        let Leaky = event.leaky;
        Ok(())
    }
}

#[event(name = "seam.misread")]
struct Misread;

#[event_handler]
struct OnMisread;

impl EventHandler for OnMisread {
    type Event = Misread;

    async fn handle(&self, _: &Misread) -> Result<()> {
        Err(misread().into())
    }
}

#[tokio::test]
async fn nothing_else_that_carries_a_payload_quotes_it() {
    capture_logs();
    let app = app()
        .command_handler::<TakesHandler>()
        .command_handler::<AnswersHandler>()
        .command_handler::<ListsHandler>()
        .event_handler::<OnSpills>()
        .event_handler::<OnMisread>()
        .event_handler::<OnOdd>();
    let app = TestApp::new(app).await;
    let bus = app.bus();
    let mut errors = Vec::new();
    let number = || json!({ "number": large() });

    // By name: a payload of the wrong type, and a name as long as a caller likes.
    let error = bus
        .send_by_name("Double", number().into())
        .await
        .unwrap_err();
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    let why = "the payload is not a valid `Double`: data error at line 1 column ";
    assert!(error.detail().unwrap().starts_with(why), "{error:?}");
    errors.push(error);
    let payload = json!({ "to": large() });
    let opened = bus.stream_by_name("seam.count", payload.into()).await;
    errors.push(opened.err().unwrap());
    errors.push(
        bus.send_by_name(&large(), json!(1).into())
            .await
            .unwrap_err(),
    );
    let opened = bus.stream_by_name(&large(), json!(1).into()).await;
    errors.push(opened.err().unwrap());
    assert!(bus.deliver("seam.odd", number().into()).await.is_err());
    assert!(logged(
        "the payload of the event `seam.odd` cannot be read: data error"
    ));

    // A decoder of the application's own that panics.
    let leaky = || json!({ "leaky": 1 });
    errors.push(
        bus.send_by_name("seam.takes", leaky().into())
            .await
            .unwrap_err(),
    );
    assert!(bus.deliver("seam.spills", leaky().into()).await.is_err());

    // What cannot be written, on the way out and on the way back.
    bus.set_sender::<Leaks>(Mistyped).unwrap();
    bus.set_sender::<Pours>(Mistyped).unwrap();
    errors.push(bus.send(Leaks { leaky: Leaky }).await.unwrap_err());
    let opened = bus.stream(Pours { leaky: Leaky }).await;
    errors.push(opened.err().unwrap());
    let answered = bus.send_by_name("seam.answers", json!(null).into()).await;
    errors.push(answered.unwrap_err());
    let opened = bus.stream_by_name("seam.lists", json!(null).into()).await;
    let (_, error) = all(opened.unwrap()).await;
    errors.push(error.unwrap());
    bus.set_tap::<Spills>(|_| Box::pin(async { Ok(()) }))
        .unwrap();
    let published = bus.publish(Spills { leaky: Leaky }).await;
    errors.push(published.unwrap_err());

    // Senders and taps that fail over JSON of their own, or panic.
    for panics in [false, true] {
        bus.set_sender::<Counted>(Clumsy { panics }).unwrap();
        bus.set_sender::<Ticks>(Clumsy { panics }).unwrap();
        errors.push(bus.send(Counted).await.unwrap_err());
        let by_name = bus.send_by_name("Counted", json!(null).into()).await;
        errors.push(by_name.unwrap_err());
        let mut items = bus.stream(Ticks).await.unwrap();
        errors.push(items.next().await.unwrap().unwrap_err());
        let opened = bus.stream_by_name("Ticks", json!(null).into()).await;
        let (_, error) = all(opened.unwrap()).await;
        errors.push(error.unwrap());
        bus.set_tap::<Arrived>(move |_| {
            Box::pin(async move {
                assert!(!panics, "{MARKER}");
                Err(misread().into())
            })
        })
        .unwrap();
        let published = bus.publish(Arrived { number: 110 }).await;
        errors.push(published.unwrap_err());
    }
    assert!(logged("cannot carry `Counted` as JSON: data error"));
    assert!(logged(
        "`the event tap` panicked while handling `seam.arrived`"
    ));
    says_nothing_of_it(&errors);

    // What a handler of the application's own returns is its caller's, but the line about it
    // is the bus's.
    assert!(bus.publish(Misread).await.is_err());
    assert!(logged(
        "`OnMisread` failed on `seam.misread`: JSON data error"
    ));
    says_nothing_of_it(&[]);
}

#[crate::event(name = "seam.unlucky")]
struct Unlucky;

#[crate::event_handler]
struct AlwaysFails;

impl crate::bus::EventHandler for AlwaysFails {
    type Event = Unlucky;

    async fn handle(&self, _: &Unlucky) -> Result<()> {
        Err(ApiError::internal("no luck"))
    }
}

#[tokio::test(start_paused = true)]
async fn a_handler_that_keeps_failing_is_logged_ten_times_a_second_then_once() {
    capture_logs();
    let app = App::new()
        .without_discovery()
        .event_handler::<AlwaysFails>();
    let app = TestApp::new(app).await;
    let fail = async |times| {
        for _ in 0..times {
            app.bus().publish(Unlucky).await.unwrap_err();
        }
    };
    let lines = || {
        let part = "the event handler `AlwaysFails` failed on `seam.unlucky`";
        let lines = captured::lines().into_iter().map(|(_, line)| line);
        lines.filter(|line| line.contains(part)).collect::<Vec<_>>()
    };
    fail(100).await;
    assert_eq!(lines().len(), 10);
    // While it goes on, one a second with how many were left out.
    for (second, left_out) in [(11, 90), (12, 9), (13, 9)] {
        tokio::time::advance(Duration::from_secs(1)).await;
        fail(10).await;
        let lines = lines();
        assert_eq!(lines.len(), second);
        let count = format!("({left_out} more since the last such line)");
        assert!(
            lines.last().is_some_and(|line| line.contains(&count)),
            "{lines:?}"
        );
    }
    // After a second with one failure only, each is written again.
    tokio::time::advance(Duration::from_secs(1)).await;
    fail(1).await;
    tokio::time::advance(Duration::from_secs(1)).await;
    fail(100).await;
    assert_eq!(lines().len(), 13 + 1 + 10);
}
