#![forbid(unsafe_code)]
// What `serve` holds its connections to, against what other features keep open: the calls and
// events of another application and an event stream, and the clocks of a request body on every
// kind of route. The clock is paused to get past the limits, two of which have no setting.
#![cfg(feature = "remote")]

use std::io::Write;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hworks::axum::extract::Request;
use hworks::axum::middleware::{Next, from_fn};
use hworks::axum::routing::post;
use hworks::http::Method;
use hworks::prelude::*;
use hworks::{EventStream, Remote, RemoteServer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

const KEY: &str = "0123456789abcdef-0123456789abcdef";
// Past how long a kept-alive connection may be idle (75 seconds), and so past the time for a
// request head, the time a client has to take what is written and the clocks of a body, which
// are 30 seconds each.
const QUIET: Duration = Duration::from_secs(100);

#[derive(Clone, Default)]
struct Journal(Arc<Mutex<Vec<String>>>);

impl Journal {
    fn write(&self, line: impl Into<String>) {
        self.0.lock().unwrap().push(line.into());
    }

    fn count(&self, line: &str) -> usize {
        let lines = self.0.lock().unwrap();
        lines.iter().filter(|one| *one == line).count()
    }

    async fn has(&self, line: &str) {
        within(async {
            while self.count(line) == 0 {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
    }
}

// Holds a handler until the test lets it go.
#[derive(Clone)]
struct Gate(Arc<Semaphore>);

impl Gate {
    async fn pass(&self) {
        self.0.acquire().await.unwrap().forget();
    }
}

async fn within<T>(work: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(20), work)
        .await
        .expect("it did not happen in time")
}

#[command(name = "rules.slow", result = u32)]
struct Slow {
    how: String,
}

#[command_handler]
struct SlowHandler {
    gate: Gate,
    journal: Journal,
}

impl CommandHandler for SlowHandler {
    type Command = Slow;

    async fn handle(&self, slow: Slow) -> Result<u32> {
        self.journal.write(format!("slow {}", slow.how));
        self.gate.pass().await;
        self.journal.write(format!("done {}", slow.how));
        Ok(7)
    }
}

#[command(name = "rules.count", stream = u32)]
struct Count;

#[command_handler]
struct CountHandler {
    gate: Gate,
    journal: Journal,
}

impl StreamHandler for CountHandler {
    type Command = Count;

    async fn handle(&self, _: Count, out: Sender<u32>) -> Result<()> {
        self.journal.write("count");
        out.send(1).await?;
        self.gate.pass().await;
        out.send(2).await
    }
}

#[event(name = "rules.rang")]
struct Rang {
    times: u32,
}

#[event_handler]
struct OnRang {
    journal: Journal,
}

impl EventHandler for OnRang {
    type Event = Rang;

    async fn handle(&self, rang: &Rang) -> Result<()> {
        self.journal.write(format!("rang {}", rang.times));
        Ok(())
    }
}

#[endpoint]
struct Ring {
    bus: Bus,
}

impl Endpoint for Ring {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/ring").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        self.bus.publish(Rang { times: 1 }).await?;
        Ok(NoContent)
    }
}

#[endpoint]
struct Ticks {
    gate: Gate,
    journal: Journal,
}

impl Endpoint for Ticks {
    type Request = ();
    type Response = EventStream<u32>;

    fn configure(c: &mut Config<Self>) {
        c.get("/ticks").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<EventStream<u32>> {
        let gate = self.gate.clone();
        self.journal.write("ticks");
        Ok(EventStream::new("tick", |out| async move {
            out.send(1).await?;
            gate.pass().await;
            out.send(2).await
        }))
    }
}

#[endpoint]
struct Ping;

impl Endpoint for Ping {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/ping").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok("pong".to_owned())
    }
}

#[request]
struct NoteRequest {
    text: String,
}

macro_rules! takes_a_note {
    ($name:ident, $path:literal $(, $idempotent:ident)?) => {
        #[endpoint]
        struct $name;

        impl Endpoint for $name {
            type Request = NoteRequest;
            type Response = String;

            fn configure(c: &mut Config<Self>) {
                c.post($path).allow_anonymous()$(.$idempotent())?;
            }

            async fn handle(&self, note: NoteRequest) -> Result<String> {
                Ok(note.text)
            }
        }
    };
}

takes_a_note!(Plain, "/plain");
takes_a_note!(Once, "/once", idempotent);

#[request(form)]
struct FileRequest {
    file: UploadedFile,
}

#[endpoint]
struct Upload;

impl Endpoint for Upload {
    type Request = FileRequest;
    type Response = usize;

    fn configure(c: &mut Config<Self>) {
        c.post("/upload").allow_anonymous();
    }

    async fn handle(&self, req: FileRequest) -> Result<usize> {
        Ok(req.file.len())
    }
}

fn serves(gate: &Gate, journal: &Journal) -> App {
    App::new()
        .without_discovery()
        .service(gate.clone())
        .service(journal.clone())
        .command_handler::<SlowHandler>()
        .command_handler::<CountHandler>()
        .remote_server(
            RemoteServer::new(KEY)
                .command::<Slow>()
                .command::<Count>()
                .event::<Rang>(),
        )
}

struct Server {
    address: SocketAddr,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

async fn serve(app: App) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let stopped = async move {
            let _ = stopped.await;
        };
        app.serve_listener(listener, stopped).await.unwrap();
    });
    Server {
        address,
        stop,
        task,
    }
}

impl Server {
    async fn stop(self) {
        self.stop.send(()).unwrap();
        within(self.task).await.unwrap();
    }
}

async fn connect(server: &Server, request: &str) -> TcpStream {
    let mut stream = TcpStream::connect(server.address).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    stream
}

// Reads until what has come holds `part`.
async fn read_until(stream: &mut TcpStream, got: &mut String, part: &str) {
    within(async {
        let mut buffer = [0; 4096];
        while !got.contains(part) {
            let read = stream.read(&mut buffer).await.unwrap();
            assert_ne!(read, 0, "the connection was closed after: {got}");
            got.push_str(std::str::from_utf8(&buffer[..read]).unwrap());
        }
    })
    .await;
}

// The warnings and errors logged on this thread, which is where everything here runs.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<u8>>>);

impl Write for Warnings {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        all.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Warnings {
    fn capture() -> (Self, (tracing::subscriber::DefaultGuard, tracing::Dispatch)) {
        let warnings = Self::default();
        let writer = warnings.clone();
        // With a single subscriber, tracing lets a thread without it mark a log line unwanted
        // for every thread. A second one prevents that.
        let second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_ansi(false)
                .with_max_level(tracing::Level::WARN)
                .with_writer(move || writer.clone())
                .finish(),
        );
        (warnings, (guard, second))
    }

    fn lines(&self) -> Vec<String> {
        let all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&all)
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

#[tokio::test]
async fn quiet_remote_calls_events_and_streams_outlast_the_connection_limits() {
    let (warnings, _capture) = Warnings::capture();
    let gate = Gate(Arc::new(Semaphore::new(0)));
    let journal = Journal::default();
    let claimed = journal.clone();
    let server = serve(
        serves(&gate, &journal)
            .endpoint::<Ticks>()
            .endpoint::<Ring>()
            .endpoint::<Ping>()
            .max_connections(8)
            // Every client here has the one address, and the cap on all of them is meant.
            .max_connections_per_address(usize::MAX)
            // Far shorter than the quiet stretch: what is in flight is never idle.
            .keep_alive_timeout(Duration::from_secs(2))
            .layer(from_fn(move |request: Request, next: Next| {
                if request.uri().path() == "/_hworks/remote/events/claim" {
                    claimed.write("claim");
                }
                async move { next.run(request).await }
            })),
    )
    .await;

    let inbox = Journal::default();
    let url = format!("http://{}", server.address);
    let caller = App::new()
        .without_discovery()
        .service(inbox.clone())
        .event_handler::<OnRang>()
        .remote(
            Remote::new(url.as_str(), KEY)
                .command::<Slow>()
                .command::<Count>()
                .subscribe::<Rang>("listener")
                // Longer than the quiet stretch, for the command that is sent and waited for.
                .timeout(Duration::from_secs(600)),
        )
        .assemble()
        .start(Default::default())
        .await
        .unwrap();
    let bus: Bus = caller.services().get().unwrap();
    let jobs: Jobs = caller.services().get().unwrap();

    // One of each, held open and quiet.
    journal.has("claim").await;
    let sent = bus.clone();
    let sent = tokio::spawn(async move { sent.send(Slow { how: "sent".into() }).await });
    jobs.enqueue(Slow {
        how: "queued".into(),
    })
    .await
    .unwrap();
    let mut counted = bus.stream(Count).await.unwrap();
    assert_eq!(within(counted.next()).await.unwrap().unwrap(), 1);
    let mut ticks = connect(&server, "GET /ticks HTTP/1.1\r\nhost: test\r\n\r\n").await;
    let mut ticked = String::new();
    read_until(&mut ticks, &mut ticked, "data: 1\n").await;
    journal.has("slow sent").await;
    journal.has("slow queued").await;

    tokio::time::pause();
    sleep(QUIET).await;
    tokio::time::resume();

    // More newcomers than the cap has room for: idle connections make way, and these are not.
    let mut idle = Vec::new();
    for _ in 0..12 {
        let mut stream = connect(&server, "GET /ping HTTP/1.1\r\nhost: test\r\n\r\n").await;
        read_until(&mut stream, &mut String::new(), "\"pong\"").await;
        idle.push(stream);
    }

    gate.0.add_permits(4);
    assert_eq!(within(sent).await.unwrap().unwrap(), 7);
    assert_eq!(within(counted.next()).await.unwrap().unwrap(), 2);
    assert!(within(counted.next()).await.is_none());
    read_until(&mut ticks, &mut ticked, "\r\n0\r\n\r\n").await;
    assert!(ticked.contains("data: 2\n"), "{ticked}");
    journal.has("done queued").await;
    for line in ["slow sent", "slow queued", "count", "ticks"] {
        assert_eq!(journal.count(line), 1, "{line}");
    }
    let ring = "POST /ring HTTP/1.1\r\nhost: test\r\ncontent-length: 0\r\n\r\n";
    let mut ringing = connect(&server, ring).await;
    read_until(&mut ringing, &mut String::new(), "204 No Content").await;
    inbox.has("rang 1").await;
    // A connection cut on either side would have been logged. What is said instead is what the
    // two applications are, and that the cap was reached.
    let mut said: Vec<_> = warnings
        .lines()
        .iter()
        .map(|line| match line.split_once("hworks: ") {
            Some((_, said)) => said.to_owned(),
            None => line.clone(),
        })
        .collect();
    said.sort();
    assert_eq!(
        said,
        [
            "all 8 connections are in use: idle ones are closed for new ones, which wait while \
             none is idle (App::max_connections)",
            "kept in memory, and will not survive a restart: jobs; set App::database(..) to keep \
             them",
            "kept in memory, and will not survive a restart: remote event queues, jobs; set \
             App::database(..) to keep them",
            "the application has no endpoints",
        ]
    );

    caller.shutdown().await;
    server.stop().await;
}

// Sends the head of a request, and waits until the body is asked for.
async fn reading(server: &Server, path: &str, headers: &str) -> TcpStream {
    let head = format!(
        "POST {path} HTTP/1.1\r\nhost: test\r\nconnection: close\r\nexpect: 100-continue\r\n\
         {headers}\r\ncontent-length: 100\r\n\r\n"
    );
    let mut stream = connect(server, &head).await;
    let mut got = String::new();
    read_until(&mut stream, &mut got, "\r\n\r\n").await;
    assert_eq!(got, "HTTP/1.1 100 Continue\r\n\r\n", "{path}");
    stream
}

#[tokio::test]
async fn a_body_that_stalls_is_ended_on_every_kind_of_route() {
    let gate = Gate(Arc::new(Semaphore::new(0)));
    let server = serve(
        serves(&gate, &Journal::default())
            .endpoint::<Plain>()
            .endpoint::<Once>()
            .endpoint::<Upload>()
            .route(Method::POST, "/raw", |_| {
                post(|body: String| async move { body })
            }),
    )
    .await;

    let json = "content-type: application/json";
    let authorized = format!("authorization: Bearer {KEY}\r\n{json}");
    let multipart = "content-type: multipart/form-data; boundary=B";
    let keyed = format!("{json}\r\nidempotency-key: a1");
    let routes = [
        ("/plain", json),
        ("/once", &keyed),
        ("/upload", multipart),
        ("/raw", "content-type: text/plain"),
        ("/_hworks/remote/commands/rules.slow", &authorized),
        ("/_hworks/remote/queued/rules.slow", &authorized),
        ("/_hworks/remote/streams/rules.count", &authorized),
        ("/_hworks/remote/events/claim", &authorized),
        ("/_hworks/remote/events/renew", &authorized),
        ("/_hworks/remote/events/confirm", &authorized),
    ];
    for (path, headers) in routes {
        let mut stream = reading(&server, path, headers).await;
        // One byte, and then nothing more.
        stream.write_all(b"-").await.unwrap();
        tokio::time::pause();
        let from = Instant::now();
        let mut got = String::new();
        let read = stream.read_to_string(&mut got);
        let read = timeout(Duration::from_secs(600), read).await;
        read.expect("still waited for").unwrap();
        let waited = from.elapsed().as_secs();
        tokio::time::resume();
        assert!((29..=31).contains(&waited), "{path}: {waited}");
        assert!(got.starts_with("HTTP/1.1 408 "), "{path}: {got}");
        assert!(got.contains("application/problem+json"), "{path}: {got}");
    }
    server.stop().await;
}
