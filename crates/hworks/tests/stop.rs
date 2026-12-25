#![forbid(unsafe_code)]
// What `App::on_stop` registers, and when it runs.

use std::future::{Ready, pending, ready};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hworks::http::Method;
use hworks::prelude::*;
use hworks::{BoxError, StartOptions, Startup, StartupError, Tasks};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

#[derive(Clone, Default)]
struct Journal(Arc<Mutex<Vec<&'static str>>>);

impl Journal {
    fn write(&self, line: &'static str) {
        self.0.lock().unwrap().push(line);
    }

    fn lines(&self) -> Vec<&'static str> {
        self.0.lock().unwrap().clone()
    }
}

// Told when a request has reached its handler.
#[derive(Clone, Default)]
struct Reached(Arc<Notify>);

#[endpoint]
pub struct Slow {
    journal: Journal,
    reached: Reached,
    tasks: Tasks,
}

impl Endpoint for Slow {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/slow").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        self.reached.0.notify_one();
        sleep(Duration::from_millis(200)).await;
        let journal = self.journal.clone();
        self.tasks.spawn(async move {
            sleep(Duration::from_millis(200)).await;
            journal.write("work done");
        });
        self.journal.write("request done");
        Ok(NoContent)
    }
}

#[endpoint]
pub struct Hang {
    reached: Reached,
}

impl Endpoint for Hang {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/hang").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        self.reached.0.notify_one();
        pending().await
    }
}

fn app(journal: &Journal, reached: &Reached) -> App {
    App::new()
        .without_discovery()
        .endpoint::<Slow>()
        .endpoint::<Hang>()
        .service(journal.clone())
        .service(reached.clone())
}

// A stop step that finds the journal among the services and signs it.
fn sign(line: &'static str) -> impl FnOnce(Startup) -> Ready<Result<(), BoxError>> + Send {
    move |startup| {
        let journal = startup.get::<Journal>();
        ready(journal.map(|j| j.write(line)).map_err(BoxError::from))
    }
}

struct Server {
    address: SocketAddr,
    stop: oneshot::Sender<()>,
    task: JoinHandle<Result<(), StartupError>>,
}

impl Server {
    async fn start(app: App) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(app.serve_listener(listener, async {
            let _ = stopped.await;
        }));
        Self {
            address,
            stop,
            task,
        }
    }

    // Says how long the server took to end.
    async fn stop(self) -> Duration {
        let from = Instant::now();
        self.stop.send(()).unwrap();
        timeout(Duration::from_secs(5), self.task)
            .await
            .expect("the server did not end")
            .unwrap()
            .unwrap();
        from.elapsed()
    }

    async fn get(&self, path: &str) -> TcpStream {
        let mut stream = TcpStream::connect(self.address).await.unwrap();
        let head = format!("GET {path} HTTP/1.1\r\nhost: test\r\nconnection: close\r\n\r\n");
        stream.write_all(head.as_bytes()).await.unwrap();
        stream
    }
}

async fn answer(mut stream: TcpStream) -> String {
    let mut got = String::new();
    stream.read_to_string(&mut got).await.unwrap();
    got
}

#[tokio::test]
async fn stop_steps_run_after_requests_and_work_in_order_whatever_fails() {
    let (journal, reached) = (Journal::default(), Reached::default());
    let app = app(&journal, &reached)
        .on_stop(sign("first"))
        .on_stop(|_| async { Err("the first failure".into()) })
        .on_stop(|_| async { panic!("the second failure") })
        .on_stop(sign("last"));
    let server = Server::start(app).await;
    let client = server.get("/slow").await;
    reached.0.notified().await;
    server.stop().await;
    assert!(answer(client).await.starts_with("HTTP/1.1 204"));
    assert_eq!(
        journal.lines(),
        ["request done", "work done", "first", "last"]
    );
}

#[tokio::test]
async fn stop_steps_run_after_a_request_that_is_cut_off() {
    let (journal, reached) = (Journal::default(), Reached::default());
    let app = app(&journal, &reached)
        .shutdown_grace(Duration::from_millis(300))
        .on_stop(sign("stopped"));
    let server = Server::start(app).await;
    let client = server.get("/hang").await;
    reached.0.notified().await;
    server.stop().await;
    assert!(answer(client).await.starts_with("HTTP/1.1 503"));
    assert_eq!(journal.lines(), ["stopped"]);
}

#[tokio::test]
async fn the_stop_steps_get_one_grace_period_between_them() {
    let (journal, reached) = (Journal::default(), Reached::default());
    let app = app(&journal, &reached)
        .shutdown_grace(Duration::from_secs(1))
        .on_stop(|_| async {
            sleep(Duration::from_millis(800)).await;
            Ok(())
        })
        .on_stop(|_| pending())
        .on_stop(sign("too late"));
    let took = Server::start(app).await.stop().await;
    assert!(took >= Duration::from_millis(900), "{took:?}");
    assert!(took < Duration::from_millis(1600), "{took:?}");
    assert_eq!(journal.lines(), Vec::<&str>::new());
}

#[tokio::test]
async fn only_serving_runs_the_stop_steps_and_only_once() {
    let (journal, reached) = (Journal::default(), Reached::default());
    let with = |line| app(&journal, &reached).on_stop(sign(line));

    let tested = TestApp::new(with("TestApp")).await;
    let res = tested.request(Method::GET, "/nowhere").send().await;
    assert_eq!(res.status(), 404);
    drop(tested);
    drop(with("into_router").into_router().await.unwrap());
    assert_eq!(journal.lines(), Vec::<&str>::new());

    let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let failed = with("no address").serve(taken.local_addr().unwrap()).await;
    assert!(failed.is_err());

    let by_hand = with("by hand").assemble().start(StartOptions::default());
    let running = by_hand.await.unwrap();
    running.shutdown().await;
    running.shutdown().await;
    assert_eq!(journal.lines(), ["no address", "by hand"]);
}
