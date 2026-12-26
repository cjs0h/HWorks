#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::ThreadId;
use std::time::Duration;

use futures_util::StreamExt;
use hworks::axum::body::{Body, BodyDataStream};
use hworks::http::{Method, Request};
use hworks::prelude::*;
use hworks::{Respond, StartOptions, StartupError, StatusCode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};
use tower::ServiceExt;

#[response]
#[derive(Debug, PartialEq)]
pub struct Tick {
    pub symbol: String,
    pub price: u32,
}

fn tick(symbol: &str, price: u32) -> Tick {
    Tick {
        symbol: symbol.into(),
        price,
    }
}

// What the producers tell the test.
#[derive(Clone)]
pub struct Probe {
    seen: mpsc::UnboundedSender<String>,
    sent: Arc<AtomicUsize>,
    release: Arc<Notify>,
}

struct Told(mpsc::UnboundedReceiver<String>, Arc<AtomicUsize>);

impl Told {
    async fn next(&mut self) -> String {
        timeout(Duration::from_secs(60), self.0.recv())
            .await
            .expect("the producer said nothing")
            .expect("the probe is gone")
    }
}

// Reports that the producer's future was dropped.
struct OnDrop(mpsc::UnboundedSender<String>);

impl Drop for OnDrop {
    fn drop(&mut self) {
        let _ = self.0.send("dropped".into());
    }
}

#[request]
pub struct WatchRequest {
    pub symbol: String,
}

#[endpoint]
pub struct Watch;

impl Endpoint for Watch {
    type Request = WatchRequest;
    type Response = EventStream<Tick>;

    fn configure(c: &mut Config<Self>) {
        c.get("/prices/{symbol}/stream").allow_anonymous();
    }

    async fn handle(&self, req: WatchRequest) -> Result<EventStream<Tick>> {
        if req.symbol == "none" {
            return Err(ApiError::not_found());
        }
        Ok(EventStream::new("price", move |out| async move {
            out.send(tick(&req.symbol, 1)).await?;
            out.send_with_id(7, tick(&req.symbol, 2)).await?;
            out.send_with_id("last", tick("two\r\nlines", 3)).await?;
            Ok(())
        }))
    }
}

#[endpoint]
pub struct Hostile;

impl Endpoint for Hostile {
    type Request = ();
    type Response = EventStream<u32>;

    fn configure(c: &mut Config<Self>) {
        c.get("/hostile").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<EventStream<u32>> {
        Ok(EventStream::new(
            "price\r\ndata: forged\n\nevent: evil\0",
            |out| async move {
                out.send_with_id("1\ndata: forged\r\n\r\n\0", 5).await?;
                Ok(())
            },
        ))
    }
}

#[endpoint]
pub struct Wrapped;

impl Endpoint for Wrapped {
    type Request = ();
    type Response = EventStream<u32>;

    fn configure(c: &mut Config<Self>) {
        c.get("/wrapped").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<EventStream<u32>> {
        let items = futures_util::stream::iter(1..=100);
        Ok(EventStream::from_stream("number", items))
    }
}

#[request]
pub struct HowRequest {
    pub how: String,
}

#[endpoint]
pub struct Failing;

impl Endpoint for Failing {
    type Request = HowRequest;
    type Response = EventStream<u32>;

    fn configure(c: &mut Config<Self>) {
        c.get("/failing").allow_anonymous();
    }

    async fn handle(&self, req: HowRequest) -> Result<EventStream<u32>> {
        Ok(EventStream::new("number", move |out| async move {
            out.send(1).await?;
            match req.how.as_str() {
                "panic" => panic!("the producer broke"),
                "other" => Err(std::io::Error::other("the feed broke"))?,
                _ => Err(ApiError::conflict("the feed closed")),
            }
        }))
    }
}

#[endpoint]
pub struct Busy {
    probe: Probe,
}

impl Endpoint for Busy {
    type Request = ();
    type Response = EventStream<usize>;

    fn configure(c: &mut Config<Self>) {
        c.get("/busy").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<EventStream<usize>> {
        let probe = self.probe.clone();
        Ok(EventStream::new("number", |out| async move {
            loop {
                let next = probe.sent.load(Ordering::SeqCst);
                if let Err(error) = out.send(next).await {
                    let _ = probe.seen.send("send failed".into());
                    return Err(error);
                }
                probe.sent.fetch_add(1, Ordering::SeqCst);
            }
        }))
    }
}

#[endpoint]
pub struct Idle {
    probe: Probe,
}

impl Endpoint for Idle {
    type Request = ();
    type Response = EventStream<u32>;

    fn configure(c: &mut Config<Self>) {
        c.get("/idle").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<EventStream<u32>> {
        let guard = OnDrop(self.probe.seen.clone());
        Ok(EventStream::new("number", |out| async move {
            let _guard = guard;
            out.send(1).await?;
            std::future::pending::<()>().await;
            Ok(())
        }))
    }
}

// Carries on whatever `send` says.
#[endpoint]
pub struct Stubborn {
    probe: Probe,
}

impl Endpoint for Stubborn {
    type Request = ();
    type Response = EventStream<u32>;

    fn configure(c: &mut Config<Self>) {
        c.get("/stubborn").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<EventStream<u32>> {
        let seen = self.probe.seen.clone();
        Ok(EventStream::new("number", |out| async move {
            let _guard = OnDrop(seen.clone());
            for _ in 0..200_000 {
                let _ = out.send(1).await;
            }
            let _ = seen.send("finished".into());
            Ok(())
        }))
    }
}

// Takes two seconds to clean up once `send` has failed.
#[endpoint]
pub struct Cleanup {
    probe: Probe,
}

impl Endpoint for Cleanup {
    type Request = ();
    type Response = EventStream<u32>;

    fn configure(c: &mut Config<Self>) {
        c.get("/cleanup").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<EventStream<u32>> {
        let seen = self.probe.seen.clone();
        Ok(EventStream::new("number", |out| async move {
            loop {
                if let Err(error) = out.send(1).await {
                    sleep(Duration::from_secs(2)).await;
                    let _ = seen.send("cleaned".into());
                    return Err(error);
                }
                sleep(Duration::from_millis(20)).await;
            }
        }))
    }
}

// Once `send` has failed, cleans up until the test lets it finish.
#[endpoint]
pub struct Holding {
    probe: Probe,
}

impl Endpoint for Holding {
    type Request = ();
    type Response = EventStream<u32>;

    fn configure(c: &mut Config<Self>) {
        c.get("/holding").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<EventStream<u32>> {
        let probe = self.probe.clone();
        Ok(EventStream::new("number", |out| async move {
            let _guard = OnDrop(probe.seen.clone());
            loop {
                if let Err(error) = out.send(1).await {
                    let _ = probe.seen.send("send failed".into());
                    probe.release.notified().await;
                    return Err(error);
                }
                sleep(Duration::from_millis(20)).await;
            }
        }))
    }
}

// Sends more than a client that reads nothing will take.
#[endpoint]
pub struct Flood {
    probe: Probe,
}

impl Endpoint for Flood {
    type Request = ();
    type Response = EventStream<String>;

    fn configure(c: &mut Config<Self>) {
        c.get("/flood").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<EventStream<String>> {
        let probe = self.probe.clone();
        Ok(EventStream::new("text", |out| async move {
            let text = "x".repeat(100_000);
            loop {
                if let Err(error) = out.send(text.clone()).await {
                    let _ = probe.seen.send("send failed".into());
                    return Err(error);
                }
                probe.sent.fetch_add(1, Ordering::SeqCst);
            }
        }))
    }
}

#[endpoint]
pub struct Slow;

impl Endpoint for Slow {
    type Request = ();
    type Response = EventStream<u32>;

    fn configure(c: &mut Config<Self>) {
        c.get("/slow").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<EventStream<u32>> {
        Ok(EventStream::new("number", |out| async move {
            sleep(Duration::from_secs(40)).await;
            out.send(9).await?;
            Ok(())
        }))
    }
}

fn app() -> App {
    App::new()
        .without_discovery()
        .endpoint::<Watch>()
        .endpoint::<Hostile>()
        .endpoint::<Wrapped>()
        .endpoint::<Failing>()
        .endpoint::<Busy>()
        .endpoint::<Idle>()
        .endpoint::<Stubborn>()
        .endpoint::<Cleanup>()
        .endpoint::<Holding>()
        .endpoint::<Flood>()
        .endpoint::<Slow>()
}

async fn start() -> (TestApp, Told) {
    let (seen, told) = mpsc::unbounded_channel();
    let sent = Arc::new(AtomicUsize::new(0));
    let probe = Probe {
        seen,
        sent: sent.clone(),
        release: Arc::default(),
    };
    (TestApp::new(app().service(probe)).await, Told(told, sent))
}

async fn text(app: &TestApp, path: &str) -> String {
    app.request(Method::GET, path).send().await.text()
}

async fn raw(app: &TestApp, path: &str) -> BodyDataStream {
    let request = Request::get(path).body(Body::empty()).unwrap();
    let response = app.router().oneshot(request).await.unwrap();
    response.into_body().into_data_stream()
}

#[tokio::test]
async fn an_event_has_a_name_json_data_and_an_optional_id() {
    let (app, _) = start().await;
    let res = app.request(Method::GET, "/prices/acme/stream").send().await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.header("content-type"), Some("text/event-stream"));
    assert_eq!(res.header("cache-control"), Some("no-cache"));
    assert_eq!(res.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(res.header("x-accel-buffering"), Some("no"));
    assert_eq!(
        res.text(),
        "event: price\ndata: {\"symbol\":\"acme\",\"price\":1}\n\n\
         id: 7\nevent: price\ndata: {\"symbol\":\"acme\",\"price\":2}\n\n\
         id: last\nevent: price\ndata: {\"symbol\":\"two\\r\\nlines\",\"price\":3}\n\n"
    );
}

#[tokio::test]
async fn names_and_ids_cannot_forge_events() {
    let (app, _) = start().await;
    assert_eq!(
        text(&app, "/hostile").await,
        "id: 1data: forged\nevent: pricedata: forgedevent: evil\ndata: 5\n\n"
    );
}

#[tokio::test]
async fn the_test_helper_yields_typed_items_until_the_stream_closes() {
    let (app, _) = start().await;
    let mut events = app
        .stream::<Watch>(WatchRequest {
            symbol: "acme".into(),
        })
        .await;
    assert_eq!(events.next().await, Some(tick("acme", 1)));
    assert_eq!(events.next().await, Some(tick("acme", 2)));
    assert_eq!(events.next().await, Some(tick("two\r\nlines", 3)));
    assert_eq!(events.next().await, None);
}

#[tokio::test]
async fn an_error_before_the_stream_is_an_ordinary_problem() {
    let (app, _) = start().await;
    let res = app
        .call::<Watch>(WatchRequest {
            symbol: "none".into(),
        })
        .await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert_eq!(res.problem().status, 404);
}

#[tokio::test]
#[should_panic(expected = "the 404 Not Found response is not an event stream")]
async fn the_test_helper_reports_a_response_that_is_no_stream() {
    let (app, _) = start().await;
    app.stream::<Watch>(WatchRequest {
        symbol: "none".into(),
    })
    .await;
}

#[tokio::test]
async fn an_existing_stream_is_sent_whole() {
    let (app, _) = start().await;
    let mut events = app.stream::<Wrapped>(()).await;
    let mut received = Vec::new();
    while let Some(number) = events.next().await {
        received.push(number);
    }
    assert_eq!(received, (1..=100).collect::<Vec<u32>>());
    assert!(
        text(&app, "/wrapped")
            .await
            .starts_with("event: number\ndata: 1\n\n")
    );
}

type Lines = Vec<(ThreadId, String)>;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Lines>>);

// One subscriber for the whole test binary: `tracing` caches whether a line is wanted, and a
// subscriber of one thread races with the other tests for that.
fn log() -> &'static Log {
    static LOG: OnceLock<Log> = OnceLock::new();
    LOG.get_or_init(|| {
        let log = Log::default();
        tracing::subscriber::set_global_default(log.clone()).unwrap();
        log
    })
}

impl tracing::Subscriber for Log {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Message<'a>(&'a mut Lines);
        impl tracing::field::Visit for Message<'_> {
            fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                let thread = std::thread::current().id();
                self.0.push((thread, format!("{value:?}")));
            }
        }
        event.record(&mut Message(&mut self.0.lock().unwrap()));
    }
}

impl Log {
    // What this test's own thread logged about its streams.
    fn errors(&self) -> Vec<String> {
        let mine = std::thread::current().id();
        let lines = self.0.lock().unwrap();
        let errors = lines
            .iter()
            .filter(|(thread, line)| *thread == mine && line.contains("event stream"));
        errors.map(|(_, line)| line.clone()).collect()
    }
}

#[tokio::test]
async fn a_failing_producer_is_logged_and_closes_the_stream() {
    let log = log();
    let (app, _) = start().await;
    for how in ["refuse", "other", "panic"] {
        let mut events = app.stream::<Failing>(HowRequest { how: how.into() }).await;
        assert_eq!(events.next().await, Some(1), "{how}");
        assert_eq!(events.next().await, None, "{how}");
    }
    let errors = log.errors();
    assert_eq!(errors.len(), 3, "{errors:?}");
    assert!(errors[0].contains("the `number` event stream failed"));
    assert!(errors[0].contains("the feed closed"), "{errors:?}");
    assert!(errors[1].contains("the feed broke"), "{errors:?}");
    assert!(errors[2].contains("the `number` event stream panicked"));
}

#[tokio::test(start_paused = true)]
async fn send_fails_once_the_client_has_left() {
    let log = log();
    let (app, mut told) = start().await;
    let mut events = app.stream::<Busy>(()).await;
    assert_eq!(events.next().await, Some(0));
    drop(events);
    assert_eq!(told.next().await, "send failed");
    sleep(Duration::from_secs(1)).await;
    assert_eq!(log.errors(), Vec::<String>::new(), "leaving is no failure");
}

#[tokio::test(start_paused = true)]
async fn a_producer_with_nothing_to_send_ends_after_the_client_leaves() {
    let (app, mut told) = start().await;
    let mut events = app.stream::<Idle>(()).await;
    assert_eq!(events.next().await, Some(1));
    sleep(Duration::from_secs(3600)).await;
    assert!(
        told.0.try_recv().is_err(),
        "it runs while the client stays connected"
    );
    let left = Instant::now();
    drop(events);
    assert_eq!(told.next().await, "dropped");
    assert!(left.elapsed() <= Duration::from_secs(6));
}

// It has the headers of a `GET`, and nobody reads the events.
#[tokio::test]
async fn a_head_request_starts_no_producer() {
    let (app, mut told) = start().await;
    let headers = async |method: Method| {
        let request = Request::builder().method(method).uri("/idle");
        let request = request.body(Body::empty()).unwrap();
        let response = app.router().oneshot(request).await.unwrap();
        assert_eq!(response.status(), 200);
        response.headers().clone()
    };
    let asked = headers(Method::HEAD).await;
    // What the producer holds is dropped at once, not five seconds after the client has left.
    assert_eq!(told.0.try_recv().unwrap(), "dropped");
    assert_eq!(told.1.load(Ordering::SeqCst), 0);
    assert_eq!(asked, headers(Method::GET).await);
}

#[tokio::test(start_paused = true)]
async fn a_slow_client_slows_the_producer() {
    let (app, told) = start().await;
    let mut events = app.stream::<Busy>(()).await;
    sleep(Duration::from_secs(60)).await;
    let waiting = told.1.load(Ordering::SeqCst);
    assert!((1..=17).contains(&waiting), "{waiting} events were queued");
    for expected in 0..100 {
        assert_eq!(events.next().await, Some(expected));
    }
    sleep(Duration::from_secs(60)).await;
    let sent = told.1.load(Ordering::SeqCst);
    assert!((100..=117).contains(&sent), "{sent} events were sent");
}

#[tokio::test(start_paused = true)]
async fn a_comment_keeps_a_quiet_stream_alive_every_15_seconds() {
    let (app, _) = start().await;
    let started = Instant::now();
    let mut body = raw(&app, "/slow").await;
    for after in [15, 30] {
        let chunk = body.next().await.unwrap().unwrap();
        assert_eq!(&chunk[..], b":\n\n");
        assert_eq!(started.elapsed().as_secs(), after);
    }
    let chunk = body.next().await.unwrap().unwrap();
    assert_eq!(&chunk[..], b"event: number\ndata: 9\n\n");
    assert_eq!(started.elapsed().as_secs(), 40);

    let mut events = app.stream::<Slow>(()).await;
    assert_eq!(events.next().await, Some(9), "comments are not items");
}

// Sends a request and reads until `expected` has arrived.
async fn open(client: &mut TcpStream, path: &str, expected: &str) -> String {
    let request = format!("GET {path} HTTP/1.1\r\nhost: x\r\n\r\n");
    client.write_all(request.as_bytes()).await.unwrap();
    let mut received = String::new();
    let mut buffer = [0; 1024];
    while !received.contains(expected) {
        let read = timeout(Duration::from_secs(10), client.read(&mut buffer))
            .await
            .expect("the event did not arrive")
            .unwrap();
        assert_ne!(read, 0, "{received}");
        received.push_str(&String::from_utf8_lossy(&buffer[..read]));
    }
    received
}

struct Server {
    address: SocketAddr,
    stop: oneshot::Sender<()>,
    served: JoinHandle<Result<(), StartupError>>,
    told: Told,
    release: Arc<Notify>,
}

// A real server with the default grace period of 30 seconds, unless `grace` is given.
async fn serve(grace: Option<Duration>) -> Server {
    // Before the application would set up logging of its own.
    log();
    let (seen, told) = mpsc::unbounded_channel();
    let sent = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let probe = Probe {
        seen,
        sent: sent.clone(),
        release: release.clone(),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let mut app = app().service(probe);
    if let Some(grace) = grace {
        app = app.shutdown_grace(grace);
    }
    let served = tokio::spawn(app.serve_listener(listener, async {
        let _ = stopped.await;
    }));
    Server {
        address,
        stop,
        served,
        told: Told(told, sent),
        release,
    }
}

impl Server {
    async fn connect(&self) -> TcpStream {
        TcpStream::connect(self.address).await.unwrap()
    }

    // Returns what the producers had reported by the time `serve` returned.
    async fn shut_down(mut self, within: Duration) -> Vec<String> {
        self.stop.send(()).unwrap();
        timeout(within, self.served)
            .await
            .expect("shutdown took too long")
            .unwrap()
            .unwrap();
        std::iter::from_fn(|| self.told.0.try_recv().ok()).collect()
    }
}

#[tokio::test]
async fn over_a_socket_events_arrive_at_once_and_leaving_ends_the_producer() {
    let mut server = serve(None).await;
    let mut client = server.connect().await;
    let received = open(&mut client, "/idle", "event: number\ndata: 1\n\n").await;
    assert!(received.contains("content-type: text/event-stream"));
    drop(client);
    assert_eq!(server.told.next().await, "dropped");
    server.shut_down(Duration::from_secs(3)).await;
}

#[tokio::test]
async fn an_open_stream_does_not_hold_shutdown_for_the_grace_period() {
    let server = serve(None).await;
    let mut client = server.connect().await;
    let mut received = open(&mut client, "/idle", "data: 1\n\n").await;
    let reports = server.shut_down(Duration::from_secs(3)).await;
    assert_eq!(reports, ["dropped"], "the producer has ended too");
    // The response was ended, not cut off.
    client.read_to_string(&mut received).await.unwrap();
    assert!(received.ends_with("0\r\n\r\n"), "{received:?}");
}

#[tokio::test]
async fn shutdown_waits_for_a_producer_to_clean_up() {
    let server = serve(None).await;
    let mut client = server.connect().await;
    open(&mut client, "/cleanup", "data: 1\n\n").await;
    let reports = server.shut_down(Duration::from_secs(5)).await;
    assert_eq!(reports, ["cleaned"]);
}

#[tokio::test]
async fn shutdown_does_not_wait_for_the_producer_of_a_client_that_left() {
    let mut server = serve(None).await;
    let mut client = server.connect().await;
    open(&mut client, "/holding", "data: 1\n\n").await;
    drop(client);
    assert_eq!(server.told.next().await, "send failed");
    // It has five seconds of its own, which shutdown does not sit through.
    let reports = server.shut_down(Duration::from_secs(2)).await;
    assert_eq!(reports, ["dropped"]);
}

#[tokio::test]
async fn shutdown_ends_the_response_while_its_producer_is_still_cleaning_up() {
    let mut server = serve(None).await;
    let mut client = server.connect().await;
    let mut received = open(&mut client, "/holding", "data: 1\n\n").await;
    server.stop.send(()).unwrap();
    assert_eq!(server.told.next().await, "send failed");
    timeout(Duration::from_secs(3), client.read_to_string(&mut received))
        .await
        .expect("the response stayed open")
        .unwrap();
    assert!(received.ends_with("0\r\n\r\n"), "{received:?}");
    assert!(server.told.0.try_recv().is_err(), "it was still at work");
    server.release.notify_one();
    timeout(Duration::from_secs(3), server.served)
        .await
        .expect("serve did not return")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn a_stalled_client_does_not_keep_the_producer_running_through_shutdown() {
    let grace = Duration::from_secs(4);
    let mut server = serve(Some(grace)).await;
    let mut client = server.connect().await;
    client
        .write_all(b"GET /flood HTTP/1.1\r\nhost: x\r\n\r\n")
        .await
        .unwrap();
    // Waits until the buffers between the two are full.
    let mut sent = 0;
    loop {
        sleep(Duration::from_millis(300)).await;
        let now = server.told.1.load(Ordering::SeqCst);
        if now == sent && now > 0 {
            break;
        }
        sent = now;
    }
    server.stop.send(()).unwrap();
    let report = timeout(Duration::from_secs(1), server.told.0.recv()).await;
    assert_eq!(report.expect("still producing"), Some("send failed".into()));
    // The client is cut off when the grace period ends.
    timeout(grace + Duration::from_secs(3), server.served)
        .await
        .expect("serve did not return")
        .unwrap()
        .unwrap();
    drop(client);
}

// Nothing reads this body at all, so only `send` can tell its producer about the shutdown.
#[tokio::test]
async fn a_send_waiting_on_a_full_queue_fails_when_shutdown_begins() {
    let (seen, told) = mpsc::unbounded_channel();
    let probe = Probe {
        seen,
        sent: Arc::default(),
        release: Arc::default(),
    };
    let mut told = Told(told, Arc::default());
    let running = app()
        .service(probe)
        .assemble()
        .start(StartOptions::default())
        .await
        .unwrap();
    let request = Request::get("/flood").body(Body::empty()).unwrap();
    let response = running.router().oneshot(request).await.unwrap();
    sleep(Duration::from_millis(100)).await;
    assert!(told.0.try_recv().is_err(), "the queue is full and waits");

    timeout(Duration::from_secs(3), running.shutdown())
        .await
        .expect("shutdown took too long");
    assert_eq!(told.0.try_recv().ok().as_deref(), Some("send failed"));
    drop(response);
}

#[tokio::test(start_paused = true)]
async fn a_producer_that_ignores_a_failed_send_is_stopped() {
    let (app, mut told) = start().await;
    let mut events = app.stream::<Stubborn>(()).await;
    assert_eq!(events.next().await, Some(1));
    let left = Instant::now();
    drop(events);
    assert_eq!(told.next().await, "dropped", "it ran to its own end");
    assert!((5..=6).contains(&left.elapsed().as_secs()));
}

#[test]
fn the_response_is_described_as_a_stream_of_the_item_type() {
    let doc = <EventStream<Tick> as Respond>::doc();
    assert_eq!(doc.status, StatusCode::OK);
    assert_eq!(doc.content_type, Some("text/event-stream"));
    assert!(!doc.storable);
    let mut generator = hworks::schemars::SchemaGenerator::default();
    let schema = doc.schema.unwrap()(&mut generator);
    assert_eq!(schema.as_value()["$ref"], "#/$defs/Tick");
}
