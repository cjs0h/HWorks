use std::convert::Infallible;
use std::future::{Future, poll_fn};
use std::io::{self, ErrorKind, Write};
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use axum::extract::{ConnectInfo, Request};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::Route;
use axum::{Extension, Router};
use futures_util::future::{Either, join, select};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::{Service, service_fn};
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpSocket};
use tokio::time::{Instant, sleep};
use tokio_util::sync::CancellationToken;
use tower::{Service as _, layer::layer_fn};

#[cfg(feature = "tls")]
use super::listen::Socket;
use super::listen::{self, Limits, Listening};
use super::open::{Arriving, Connection};
use super::{App, Running};
use crate::errors::{ApiError, ErrorFormat, StartupError};
use crate::log;
use crate::pipeline::watch_bodies;
use crate::rate_limit::trusts_forwarded_for;
use crate::response::Reply;
use crate::services::Tasks;
use crate::setting::Setting;

// The connections that may wait to be accepted. `TcpListener::bind` leaves room for so few that
// a busy server drops complete requests.
const BACKLOG: u32 = 4096;

impl App {
    pub async fn into_router(self) -> Result<Router, StartupError> {
        self.refuse_tls("App::into_router")?;
        let Some(running) = self.launch_or_run().await? else {
            // The caller would go on to start a server.
            let _ = io::stdout().flush();
            std::process::exit(0);
        };
        Ok(running.into_router())
    }

    pub async fn serve(self, address: impl Into<Setting>) -> Result<(), StartupError> {
        self.serve_with_shutdown(address, shutdown_signal()).await
    }

    pub async fn serve_with_shutdown(
        mut self,
        address: impl Into<Setting>,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), StartupError> {
        // Read when the application starts, with the other settings.
        self.address = Some(address.into());
        let Some(running) = self.launch_or_run().await? else {
            return Ok(());
        };
        match bind(&running.addresses) {
            Ok(listener) => Box::pin(running.serve(listener, shutdown)).await,
            Err(error) => {
                Box::pin(running.shutdown()).await;
                Err(StartupError::new(format!("cannot listen: {error}")))
            }
        }
    }

    pub async fn serve_listener(
        self,
        listener: TcpListener,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), StartupError> {
        let Some(running) = self.launch_or_run().await? else {
            return Ok(());
        };
        Box::pin(running.serve(listener, shutdown)).await
    }
}

impl Running {
    async fn serve(
        mut self,
        listener: TcpListener,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), StartupError> {
        let most = listen::cap(self.max_connections);
        // Behind a proxy every peer is the proxy.
        let per_address = (!trusts_forwarded_for(&self.model)).then(|| {
            self.max_connections_per_address
                .unwrap_or_else(|| (most / 10).max(1))
        });
        let (secure, limits) = self.secure();
        if let Ok(address) = listener.local_addr() {
            let how = if secure.is_some() { " with TLS" } else { "" };
            log::info(&format!("listening on {address}{how}"));
        }
        let tasks = self.tasks.clone();
        let format = &self.runtime.error_format;
        let router = abortable(
            with_fallbacks(self.router.clone(), format),
            tasks.clone(),
            format,
        );
        // CORS goes outside the body watch, which makes answers of its own.
        let router = self.cross_origin(watch_bodies(self.layered(router), format));
        let listening = Listening::new(listener, most, limits).per_address(per_address);
        // Cancelled when no connection is to be left open.
        let cut = CancellationToken::new();
        let server = accept(listening, secure, router, tasks.clone(), cut.clone());
        let server = Box::pin(server);

        let result = match select(pin!(shutdown), pin!(server)).await {
            Either::Left(((), mut server)) => {
                log::info("shutting down");
                tasks.stop();
                let started = Instant::now();
                let drain = tokio::time::timeout(self.grace, &mut server);
                match join(drain, tasks.shutdown(self.grace)).await.0 {
                    Ok(result) => {
                        // The requests that were still running may have started more.
                        let left = self.grace.saturating_sub(started.elapsed());
                        tasks.shutdown(left).await;
                        result
                    }
                    Err(_) => {
                        log::warn(
                            "cutting off the requests and connections still open after the grace \
                             period",
                        );
                        tasks.abort();
                        // The requests cut off are told so before their connections close.
                        match tokio::time::timeout(Duration::from_secs(1), &mut server).await {
                            Ok(result) => result,
                            Err(_) => {
                                cut.cancel();
                                server.await
                            }
                        }
                    }
                }
            }
            Either::Right((result, _)) => {
                tasks.shutdown(self.grace).await;
                result
            }
        };
        // What was cut off winds down before the stop steps take things away.
        tasks.shutdown(Duration::ZERO).await;
        self.run_stop_steps().await;
        result.map_err(|error| StartupError::new(format!("the server stopped: {error}")))
    }

    // What connections speak TLS with, if they do, and the limits they are held to.
    fn secure(&mut self) -> (Option<Secure>, Limits) {
        #[cfg(feature = "tls")]
        if let Some(tls) = self.tls.take() {
            // The client's first request comes a round trip or two later than without TLS.
            let limits = Limits {
                eviction: self.limits.eviction.max(Duration::from_secs(1)),
                ..self.limits
            };
            return (Some(Arc::new(tls)), limits);
        }
        (None, self.limits)
    }
}

#[cfg(feature = "tls")]
type Secure = Arc<crate::tls::Acceptor>;
#[cfg(not(feature = "tls"))]
type Secure = Infallible;

// As `TcpListener::bind`, with the backlog above.
fn bind(addresses: &[SocketAddr]) -> io::Result<TcpListener> {
    let on = |address: SocketAddr| {
        let socket = if address.is_ipv4() {
            TcpSocket::new_v4()?
        } else {
            TcpSocket::new_v6()?
        };
        // As there: a port with connections still closing can be taken again.
        #[cfg(unix)]
        socket.set_reuseaddr(true)?;
        socket.bind(address)?;
        socket.listen(BACKLOG)
    };
    let mut failed = io::Error::new(ErrorKind::InvalidInput, "no address to listen on");
    for &address in addresses {
        match on(address) {
            Ok(listener) => return Ok(listener),
            Err(error) => failed = error,
        }
    }
    Err(failed)
}

// `axum::serve` keeps no time limits. This is its loop with those of `serve`, and it ends
// when the last connection has closed.
async fn accept(
    mut listener: Listening,
    secure: Option<Secure>,
    router: Router,
    tasks: Tasks,
    cut: CancellationToken,
) -> io::Result<()> {
    let mut http = http1::Builder::new();
    // `connection` keeps the time limits, and hyper's would end idle connections early.
    http.header_read_timeout(None);
    let connections = listener.tracker();
    let open = listener.open();
    let mut stopping = pin!(tasks.stopping());
    while let Either::Right(((socket, client), _)) =
        select(stopping.as_mut(), pin!(listener.accept())).await
    {
        let (router, tasks, cut) = (router.clone(), tasks.clone(), cut.clone());
        let state = socket.connection();
        match &secure {
            None => {
                let peer = (state, client);
                connections.spawn(connection(&http, socket, peer, router, tasks, cut));
            }
            #[cfg(feature = "tls")]
            Some(tls) => {
                let (tls, http) = (tls.clone(), http.clone());
                connections.spawn(async move {
                    let stream = shake_hands(&tls, socket, &state, &tasks).await;
                    if let Some((stream, shown)) = stream {
                        let router = tower::Layer::layer(&Extension(shown), router);
                        let peer = (state, client);
                        connection(&http, stream, peer, router, tasks, cut).await;
                    }
                });
            }
            #[cfg(not(feature = "tls"))]
            Some(never) => match *never {},
        }
    }
    drop(listener);
    connections.close();
    // Upgraded connections and responses without an end outlast the requests.
    if let Either::Right(_) = select(pin!(connections.wait()), pin!(cut.cancelled())).await {
        open.shut_down();
        let _ = tokio::time::timeout(Duration::from_secs(1), connections.wait()).await;
    }
    Ok(())
}

// `None` when it fails, takes longer than the head of a request may, or is given up for a newcomer
// or because the application stops: nothing has been asked yet that would need an answer.
#[cfg(feature = "tls")]
async fn shake_hands(
    tls: &crate::tls::Acceptor,
    socket: Socket,
    state: &Connection,
    tasks: &Tasks,
) -> Option<(tokio_rustls::server::TlsStream<Socket>, crate::tls::Shown)> {
    let given_up = pin!(state.given_up().cancelled_owned());
    let stopping = pin!(tasks.stopping());
    let done = tokio::time::timeout(state.limits().head, tls.accept(socket));
    match select(select(given_up, stopping), pin!(done)).await {
        Either::Left(_) => None,
        Either::Right((done, _)) => done.ok().flatten(),
    }
}

// Serves one connection until it closes, is given up for a newcomer, has been idle too long
// or is cut. `stream` is its socket, or TLS over that.
fn connection<S, R>(
    http: &http1::Builder,
    stream: S,
    (state, client): (Arc<Connection>, SocketAddr),
    router: R,
    tasks: Tasks,
    cut: CancellationToken,
) -> impl Future<Output = ()> + Send + 'static + use<S, R>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    R: tower::Service<Request<Arriving>, Response = Response, Error = Infallible>
        + Clone
        + Send
        + 'static,
    R::Future: Send,
{
    use tower::Layer;

    let stopping = tasks.stopping();
    let aborted = Aborted(tasks.abort_token());
    let extensions = (Extension(ConnectInfo(client)), Extension(aborted));
    let service = extensions.layer(router);
    let service = TowerToHyperService::new(service);
    let requests = state.clone();
    let service = service_fn(move |request: Request<Incoming>| {
        let tunnel = request.method() == Method::CONNECT;
        let run = requests.request().map(|in_flight| {
            let request = request.map(|body| Arriving::new(body, &requests));
            (in_flight, service.call(request))
        });
        async move {
            // Given up for a newcomer: the request is not run, and nothing answers it.
            let Some((in_flight, response)) = run else {
                return std::future::pending().await;
            };
            Ok::<_, Infallible>(in_flight.until_answered(response.await?, tunnel))
        }
    });
    let connection = http
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades();

    async move {
        let mut connection = pin!(connection);
        let mut stopping = pin!(stopping);
        let mut given_up = pin!(state.given_up().cancelled_owned());
        let mut cut = pin!(cut.cancelled_owned());
        let mut alarm = pin!(sleep(Duration::ZERO));
        let mut draining = false;
        poll_fn(|cx| {
            if !draining && stopping.as_mut().poll(cx).is_ready() {
                draining = true;
                connection.as_mut().graceful_shutdown();
            }
            // Errors are the client's connection failing: there is no one left to answer.
            if connection.as_mut().poll(cx).is_ready()
                || given_up.as_mut().poll(cx).is_ready()
                // Cancelled only after `stopping`, and shared, so not looked at before.
                || (draining && cut.as_mut().poll(cx).is_ready())
            {
                return Poll::Ready(());
            }
            let Some(at) = state.close_at() else {
                return Poll::Pending;
            };
            if alarm.deadline() != at {
                alarm.as_mut().reset(at);
            }
            alarm.as_mut().poll(cx)
        })
        .await;
    }
}

// The `abort_token` of the request's connection.
#[derive(Clone)]
struct Aborted(CancellationToken);

// Drops the handlers still running when the grace period ends.
fn abortable(router: Router, tasks: Tasks, format: &ErrorFormat) -> Router {
    let format = format.clone();
    // `from_fn` would copy the route and allocate twice more for each request.
    router.layer(layer_fn(move |mut route: Route| {
        let (tasks, format) = (tasks.clone(), format.clone());
        tower::service_fn(move |mut request: Request| {
            // A layer in front may have made the request anew, without its extensions.
            let aborted = match request.extensions_mut().remove() {
                Some(Aborted(token)) => token,
                None => tasks.abort_token(),
            };
            let format = format.clone();
            let response = route.call(request);
            async move {
                match select(pin!(aborted.cancelled()), pin!(response)).await {
                    Either::Left(_) => {
                        let error = ApiError::new(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "the server is shutting down",
                        );
                        Ok(Reply::error(&format, &error).into_response())
                    }
                    Either::Right((response, _)) => response,
                }
            }
        })
    }))
}

pub(crate) fn with_fallbacks(router: Router, format: &ErrorFormat) -> Router {
    let own = format.clone();
    with_method_fallback(router, format)
        .fallback(async move || Reply::error(&own, &ApiError::not_found()).into_response())
}

// The 405 of each route there is, which stays with it when the router is merged into another.
pub(crate) fn with_method_fallback(router: Router, format: &ErrorFormat) -> Router {
    let format = format.clone();
    router.method_not_allowed_fallback(async move || {
        let error = ApiError::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "this path does not take that method",
        );
        Reply::error(&format, &error).into_response()
    })
}

impl IntoResponse for Reply {
    fn into_response(self) -> axum::response::Response {
        Reply::into_response(self)
    }
}

async fn shutdown_signal() {
    let interrupt = pin!(async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    });
    #[cfg(unix)]
    let terminate = pin!(async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut signals) => {
                signals.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    });
    #[cfg(not(unix))]
    let terminate = pin!(std::future::pending::<()>());
    select(interrupt, terminate).await;
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::io::{Read, Write};
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use axum::Router;
    use axum::body::{Body, Bytes};
    use axum::routing::{get, post};
    use futures_util::stream;
    use hyper::server::conn::http1;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpSocket, TcpStream};
    use tokio::runtime::Handle;
    use tokio::sync::oneshot;
    use tokio::time::{Instant, sleep, timeout};
    use tokio_util::sync::CancellationToken;

    use crate::app::listen::tests::{AFTER_SHORT_READ, with_a_port};
    use crate::app::listen::{Limits, Listening, Rest};
    use crate::app::open::lock;
    use crate::http::{Method, StatusCode};
    use crate::prelude::*;
    use crate::services::Tasks;

    // Far more than the two ends of a connection hold for a client that does not read.
    const BIG: usize = 32 << 20;
    const CHUNK: usize = 64 << 10;

    // Serves `/big`, an endless `/stream` and the same in small pieces at `/crumbs`, holding
    // clients to the write rate over a time short enough for a test.
    async fn serve(max_connections: usize) -> (SocketAddr, oneshot::Sender<()>) {
        let write = Duration::from_secs(1);
        let limits = Limits {
            write,
            ..Limits::default()
        };
        serve_within(max_connections, limits).await
    }

    async fn serve_within(
        max_connections: usize,
        limits: Limits,
    ) -> (SocketAddr, oneshot::Sender<()>) {
        let endless = |piece: usize| async move {
            let pieces = stream::repeat_with(move || Ok::<_, Infallible>(vec![b'x'; piece]));
            Body::from_stream(pieces)
        };
        let mut app = App::new()
            .without_discovery()
            .route(Method::GET, "/big", |_| get(|| async { vec![b'x'; BIG] }))
            .route(Method::GET, "/stream", move |_| get(move || endless(CHUNK)))
            .route(Method::GET, "/crumbs", move |_| get(move || endless(100)))
            .shutdown_grace(Duration::from_millis(100))
            .max_connections(max_connections)
            .max_connections_per_address(usize::MAX);
        app.limits = limits;
        start(app).await
    }

    async fn start(app: App) -> (SocketAddr, oneshot::Sender<()>) {
        let listener = with_a_port(|| TcpListener::bind("127.0.0.1:0")).await;
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        tokio::spawn(app.serve_listener(listener, async {
            let _ = stopped.await;
        }));
        (address, stop)
    }

    // With a receive buffer that stays small, so that the server sees it being read.
    async fn ask(address: SocketAddr, path: &str) -> TcpStream {
        let mut client = with_a_port(|| async move {
            let socket = TcpSocket::new_v4()?;
            socket.set_recv_buffer_size(128 << 10)?;
            socket.connect(address).await
        })
        .await;
        let request = format!("GET {path} HTTP/1.1\r\nhost: test\r\n\r\n");
        client.write_all(request.as_bytes()).await.unwrap();
        client
    }

    // The rest of a body arrives between the read that took its start and whatever the server
    // does next with the socket.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_body_whose_rest_arrives_right_after_a_short_read_is_answered_at_once() {
        let app = App::new()
            .without_discovery()
            .route(Method::POST, "/echo", |_| {
                post(|body: Bytes| async move { body })
            });
        let (address, _stop) = start(app).await;

        let client = with_a_port(|| TcpStream::connect(address)).await;
        let mut client = client.into_std().unwrap();
        client.set_nonblocking(false).unwrap();
        let mut rest = client.try_clone().unwrap();
        let send_the_rest = Box::new(move || {
            rest.write_all(b"world").unwrap();
            // Another thread takes this one's work over, and the runtime notes what arrived.
            tokio::task::block_in_place(|| {
                Handle::current().block_on(sleep(Duration::from_millis(200)));
            });
        });
        *lock(&AFTER_SHORT_READ) = Some((client.local_addr().unwrap(), send_the_rest));
        let start_of_it = "POST /echo HTTP/1.1\r\nhost: test\r\nconnection: close\r\n\
                           content-length: 10\r\n\r\nhello";
        client.write_all(start_of_it.as_bytes()).unwrap();

        // The clock of a body gives up after 30 seconds.
        let soon = Some(Duration::from_secs(10));
        client.set_read_timeout(soon).unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).expect("not answered");
        assert!(lock(&AFTER_SHORT_READ).is_none(), "no short read");
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.ends_with("helloworld"), "{answer}");
    }

    #[tokio::test]
    async fn clients_that_never_read_are_cut_and_make_room() {
        let (address, _stop) = serve(2).await;
        let stalled = [ask(address, "/big").await, ask(address, "/crumbs").await];
        sleep(Duration::from_millis(200)).await;

        let mut newcomer = ask(address, "/nowhere").await;
        let mut got = [0; 12];
        let answer = timeout(Duration::from_secs(20), newcomer.read_exact(&mut got));
        answer.await.expect("shut out").unwrap();
        assert_eq!(&got, b"HTTP/1.1 404");

        // Both are let go with nothing left queued, and no reading to find that out: it would
        // make them readers.
        for client in &stalled {
            let gone = async {
                while holds(address, client) {
                    sleep(Duration::from_millis(50)).await;
                }
            };
            timeout(Duration::from_secs(20), gone)
                .await
                .expect("left open");
        }
    }

    // The limits are kept on the socket, under whatever TLS holds back of its own.
    #[cfg(feature = "tls-aws-lc-rs")]
    #[tokio::test]
    async fn a_client_that_never_reads_is_cut_with_tls_too() {
        use tokio_rustls::TlsConnector;
        use tokio_rustls::rustls::crypto::aws_lc_rs::default_provider;
        use tokio_rustls::rustls::pki_types::ServerName;
        use tokio_rustls::rustls::{ClientConfig, RootCertStore};

        let own = rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(own.cert.der().clone()).unwrap();
        let config = ClientConfig::builder_with_provider(Arc::new(default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let write = Duration::from_secs(1);
        let mut app = App::new()
            .without_discovery()
            .route(Method::GET, "/big", |_| get(|| async { vec![b'x'; BIG] }))
            .tls(crate::Tls::new(
                own.cert.pem(),
                own.signing_key.serialize_pem(),
            ));
        app.limits = Limits {
            write,
            ..Limits::default()
        };
        let (address, _stop) = start(app).await;

        let tcp = with_a_port(|| TcpStream::connect(address)).await;
        let name = ServerName::try_from("localhost").unwrap();
        let mut client = TlsConnector::from(Arc::new(config))
            .connect(name, tcp)
            .await
            .unwrap();
        let from = Instant::now();
        let request = b"GET /big HTTP/1.1\r\nhost: localhost\r\n\r\n";
        client.write_all(request).await.unwrap();
        while holds(address, client.get_ref().0) {
            assert!(from.elapsed() < write * 15, "left open");
            sleep(Duration::from_millis(50)).await;
        }
        assert!(from.elapsed() >= write, "cut after {:?}", from.elapsed());
    }

    // Whether the server still has its end of the client's connection, in any state. The system
    // is asked where it can be: a busy one can lose the reset that would tell the client.
    #[cfg(target_os = "linux")]
    fn holds(server: SocketAddr, client: &TcpStream) -> bool {
        let end = |address: SocketAddr| format!("0100007F:{:04X}", address.port());
        let pair = format!("{} {}", end(server), end(client.local_addr().unwrap()));
        let sockets = std::fs::read_to_string("/proc/net/tcp").unwrap();
        sockets.contains(&pair)
    }

    #[cfg(not(target_os = "linux"))]
    fn holds(_: SocketAddr, client: &TcpStream) -> bool {
        client.take_error().unwrap().is_none()
    }

    // Reads the endless stream for several of the times it is measured over, `most` bytes
    // at a time and resting `pause` after each.
    async fn keeps_its_stream(path: &str, most: usize, pause: Duration) {
        let (address, _stop) = serve(2).await;
        let mut client = ask(address, path).await;
        let mut chunk = vec![0; most];
        let from = Instant::now();
        while from.elapsed() < Duration::from_secs(3) {
            let read = timeout(Duration::from_secs(2), client.read(&mut chunk));
            let read = read.await.expect("the stream stalled").expect("cut");
            assert!(read > 0, "cut after {:?}", from.elapsed());
            sleep(pause).await;
        }
    }

    #[tokio::test]
    async fn a_stream_that_is_read_at_once_is_not_cut() {
        keeps_its_stream("/stream", 4 * CHUNK, Duration::ZERO).await;
    }

    // Far slower than the server writes, so that it waits for this client all along, and
    // too slow for the system to report room within one measure.
    #[tokio::test]
    async fn a_stream_that_is_read_steadily_is_not_cut() {
        keeps_its_stream("/stream", CHUNK, Duration::from_millis(100)).await;
    }

    #[tokio::test]
    async fn a_stream_in_small_pieces_that_is_read_steadily_is_not_cut() {
        keeps_its_stream("/crumbs", CHUNK, Duration::from_millis(100)).await;
    }

    // The defaults with the least rate and the time scaled down together, so that what a client's
    // system holds back before it makes room takes as much of the time, or less.
    fn scaled(write: Duration) -> Limits {
        Limits {
            write,
            rate: f64::from(64 << 10),
            ..Limits::default()
        }
    }

    // The client keeps the buffers its system gives it, and takes twice the least rate, for
    // far longer than one time, of a response many times the size of those buffers.
    #[tokio::test]
    async fn a_reader_at_twice_the_least_rate_is_never_cut() {
        let (address, _stop) = serve_within(2, scaled(Duration::from_secs(4))).await;
        let mut client = with_a_port(|| TcpStream::connect(address)).await;
        let request = b"GET /big HTTP/1.1\r\nhost: test\r\n\r\n";
        client.write_all(request).await.unwrap();

        let from = Instant::now();
        let mut chunk = vec![0; 64 << 10];
        let mut taken = 0;
        while from.elapsed() < Duration::from_secs(12) {
            let due = (from.elapsed().as_secs_f64() * f64::from(128 << 10)) as usize;
            let wanted = due.saturating_sub(taken).min(chunk.len());
            if wanted > 0 {
                let read = timeout(Duration::from_secs(5), client.read(&mut chunk[..wanted]));
                let read = read.await.expect("stalled").expect("cut");
                assert!(read > 0, "cut after {:?}", from.elapsed());
                taken += read;
            }
            sleep(Duration::from_millis(20)).await;
        }
        assert!(taken < BIG / 2, "the response did not last: {taken}");
    }

    #[tokio::test]
    async fn a_reader_at_nothing_is_cut_within_the_time_it_has() {
        let write = Duration::from_secs(3);
        let (address, _stop) = serve_within(2, scaled(write)).await;
        let from = Instant::now();
        let client = ask(address, "/big").await;
        while holds(address, &client) {
            assert!(from.elapsed() < write * 2, "left open");
            sleep(Duration::from_millis(50)).await;
        }
        assert!(from.elapsed() >= write, "cut after {:?}", from.elapsed());
    }

    #[tokio::test]
    async fn a_download_is_given_up_for_no_one_until_it_is_taken() {
        // Longer than the test takes: nothing is cut.
        let limits = Limits {
            write: Duration::from_secs(60),
            ..Limits::default()
        };
        let (address, _stop) = serve_within(1, limits).await;
        let mut download = ask(address, "/big").await;
        sleep(Duration::from_millis(500)).await;

        let mut newcomer = ask(address, "/nowhere").await;
        let mut got = [0; 12];
        let early = timeout(Duration::from_millis(500), newcomer.read_exact(&mut got));
        assert!(early.await.is_err(), "given up while it was being sent");

        let mut chunk = vec![0; 1 << 20];
        let mut taken = 0;
        // The head of the response, and all of its body.
        while taken < BIG {
            let read = timeout(Duration::from_secs(5), download.read(&mut chunk));
            let read = read.await.expect("stalled").expect("cut");
            assert!(read > 0, "cut after {taken}");
            taken += read;
        }
        let late = timeout(Duration::from_secs(5), newcomer.read_exact(&mut got));
        late.await.expect("never given up").unwrap();
        assert_eq!(&got, b"HTTP/1.1 404");
    }

    #[tokio::test]
    async fn a_request_on_a_connection_given_up_for_a_newcomer_is_not_run() {
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = runs.clone();
        let router = Router::new().route(
            "/",
            get(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                async {}
            }),
        );
        let listener = with_a_port(|| TcpListener::bind("127.0.0.1:0")).await;
        let address = listener.local_addr().unwrap();
        let mut client = with_a_port(|| TcpStream::connect(address)).await;
        client
            .write_all(b"GET / HTTP/1.1\r\nhost: test\r\n\r\n")
            .await
            .unwrap();
        let mut listening = Listening::new(listener, 1, Limits::default());
        let (socket, from) = listening.accept().await;
        // Time for the runtime to hear that the request is there.
        sleep(Duration::from_millis(100)).await;

        listening.open().close_idlest(Duration::ZERO).unwrap();
        let (tasks, cut) = (Tasks::default(), CancellationToken::new());
        let http = http1::Builder::new();
        let peer = (socket.connection(), from);
        super::connection(&http, socket, peer, router, tasks, cut).await;
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    // Refuses a body at `/refuse` without reading it, and reads one at `/take`.
    fn refusing(rest: Rest) -> App {
        let refuse = || async { StatusCode::UNSUPPORTED_MEDIA_TYPE };
        let take = |body: Bytes| async move { body.len().to_string() };
        let mut app = App::new()
            .without_discovery()
            .route(Method::POST, "/refuse", move |_| post(refuse))
            .route(Method::POST, "/take", move |_| post(take))
            .max_connections_per_address(usize::MAX);
        app.limits.rest = rest;
        app
    }

    // Longer and more than any of these tests takes.
    const NO_END: Rest = Rest {
        time: Duration::from_secs(60),
        silence: Duration::from_secs(60),
        bytes: usize::MAX,
    };

    // Sends the head of a request whose body is to be `length` bytes long.
    async fn upload(address: SocketAddr, path: &str, length: usize) -> TcpStream {
        let mut client = with_a_port(|| TcpStream::connect(address)).await;
        let head =
            format!("POST {path} HTTP/1.1\r\nhost: test\r\ncontent-length: {length}\r\n\r\n");
        client.write_all(head.as_bytes()).await.unwrap();
        client
    }

    // All that the server says until it ends its side of the connection.
    async fn all_said(client: &mut TcpStream) -> String {
        let mut said = String::new();
        let read = timeout(Duration::from_secs(10), client.read_to_string(&mut said)).await;
        read.expect("still open").expect("the answer was lost");
        said
    }

    // A client that has its answer, with a body it has not begun to send.
    async fn refused(address: SocketAddr) -> TcpStream {
        let mut client = upload(address, "/refuse", usize::MAX >> 1).await;
        let said = all_said(&mut client).await;
        assert!(said.starts_with("HTTP/1.1 415"), "{said}");
        client
    }

    // How long the server takes what is sent, `piece` bytes at a time and resting `pause` after
    // each, and how much that was.
    async fn taken_from(
        client: &mut TcpStream,
        piece: usize,
        pause: Duration,
    ) -> (Duration, usize) {
        let piece = vec![b'x'; piece];
        let from = Instant::now();
        let mut sent = 0;
        while let Ok(more) = client.write(&piece).await {
            sent += more;
            assert!(from.elapsed() < Duration::from_secs(15), "never cut");
            sleep(pause).await;
        }
        (from.elapsed(), sent)
    }

    #[tokio::test]
    async fn a_refusal_reaches_a_client_that_sends_its_whole_body_first() {
        let (address, _stop) = start(refusing(Limits::default().rest)).await;
        let mut client = upload(address, "/refuse", BIG).await;
        let body = vec![b'x'; BIG];
        let sent = timeout(Duration::from_secs(20), client.write_all(&body)).await;
        sent.expect("stalled").expect("cut while sending");
        let said = all_said(&mut client).await;
        assert!(said.starts_with("HTTP/1.1 415"), "{said}");
    }

    #[tokio::test]
    async fn a_refused_client_that_goes_on_sending_is_cut_when_its_time_is_up() {
        let time = Duration::from_secs(1);
        let (address, _stop) = start(refusing(Rest { time, ..NO_END })).await;
        let mut client = refused(address).await;
        let (lasted, _) = taken_from(&mut client, 1, Duration::from_millis(20)).await;
        // Its time began a moment before it had its answer.
        assert!(lasted > time / 2, "cut after {lasted:?}");
        assert!(lasted < time * 5, "cut only after {lasted:?}");
    }

    // From a thread of its own, which leaves the server never done with reading.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_client_that_floods_the_server_is_cut_when_its_time_is_up() {
        let time = Duration::from_secs(1);
        let (address, _stop) = start(refusing(Rest { time, ..NO_END })).await;
        let mut client = refused(address).await.into_std().unwrap();
        client.set_nonblocking(false).unwrap();
        let flood = move || {
            let piece = vec![b'x'; 1 << 20];
            let from = Instant::now();
            while client.write_all(&piece).is_ok() && from.elapsed() < time * 5 {}
            from.elapsed()
        };
        let lasted = tokio::task::spawn_blocking(flood).await.unwrap();
        assert!(lasted > time / 2, "cut after {lasted:?}");
        assert!(lasted < time * 5, "never cut");
    }

    #[tokio::test]
    async fn a_refused_client_is_cut_when_it_has_sent_its_share() {
        let bytes = 4 << 20;
        let (address, _stop) = start(refusing(Rest { bytes, ..NO_END })).await;
        let mut client = refused(address).await;
        let (_, sent) = taken_from(&mut client, CHUNK, Duration::ZERO).await;
        assert!(sent >= bytes, "cut after {sent}");
    }

    #[tokio::test]
    async fn a_refused_client_is_waited_for_until_it_falls_silent() {
        let silence = Duration::from_millis(500);
        let (address, _stop) = start(refusing(Rest { silence, ..NO_END })).await;
        let mut client = refused(address).await;
        for _ in 0..15 {
            sleep(silence / 5).await;
            client.write_all(b"x").await.expect("cut while it sent");
        }
        sleep(silence * 3).await;
        let (lasted, _) = taken_from(&mut client, 1, Duration::from_millis(20)).await;
        assert!(lasted < silence, "still read from after {lasted:?}");
    }

    // Whether or not its length was given, which is what tells that nothing more will come.
    #[tokio::test]
    async fn a_client_whose_body_was_read_is_not_waited_for() {
        let (address, _stop) = start(refusing(NO_END)).await;
        for body in [
            "content-length: 5\r\n\r\nhello",
            "transfer-encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
        ] {
            let mut client = with_a_port(|| TcpStream::connect(address)).await;
            let request =
                format!("POST /take HTTP/1.1\r\nhost: test\r\nconnection: close\r\n{body}");
            client.write_all(request.as_bytes()).await.unwrap();
            let said = all_said(&mut client).await;
            assert!(said.ends_with("\r\n\r\n5"), "{said}");
            let (lasted, _) = taken_from(&mut client, 1, Duration::from_millis(20)).await;
            assert!(lasted < Duration::from_secs(5), "{lasted:?}: {body}");
        }
    }

    #[tokio::test]
    async fn a_refused_client_that_is_still_sending_makes_room_for_a_newcomer() {
        let (address, _stop) = start(refusing(NO_END).max_connections(1)).await;
        let _refused = refused(address).await;
        let next = timeout(Duration::from_secs(5), refused(address)).await;
        next.expect("shut out");
    }

    #[tokio::test]
    async fn a_refused_client_that_is_still_sending_holds_no_shutdown_past_its_grace() {
        let listener = with_a_port(|| TcpListener::bind("127.0.0.1:0")).await;
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let app = refusing(NO_END).shutdown_grace(Duration::from_millis(200));
        let serving = tokio::spawn(app.serve_listener(listener, async {
            let _ = stopped.await;
        }));
        let _refused = refused(address).await;
        stop.send(()).unwrap();
        let ended = timeout(Duration::from_secs(10), serving).await;
        ended.expect("held up").unwrap().unwrap();
    }

    // With room for a few hundred only, the last of these are not answered for many seconds.
    #[tokio::test]
    async fn connections_wait_to_be_accepted_by_the_thousand() {
        let listener = super::bind(&["127.0.0.1:0".parse().unwrap()]).unwrap();
        let address = listener.local_addr().unwrap();
        let mut waiting = Vec::new();
        // macOS lets 128 wait, whatever is asked for, unless `kern.ipc.somaxconn` is raised.
        let count = if cfg!(target_os = "macos") { 100 } else { 600 };
        for n in 0..count {
            let connect = with_a_port(|| TcpStream::connect(address));
            let connected = timeout(Duration::from_secs(5), connect).await;
            waiting.push(connected.unwrap_or_else(|_| panic!("{n} wait, and no more")));
        }
    }

    #[tokio::test]
    async fn an_address_is_held_to_a_tenth_of_the_places_unless_a_proxy_is_trusted() {
        for trusting in [false, true] {
            let mut app = App::new()
                .without_discovery()
                .shutdown_grace(Duration::from_millis(100))
                .max_connections(20);
            if trusting {
                app = app.trust_forwarded_for();
            }
            let (address, _stop) = start(app).await;
            let held = [
                with_a_port(|| TcpStream::connect(address)).await,
                with_a_port(|| TcpStream::connect(address)).await,
            ];
            let mut third = ask(address, "/nowhere").await;
            let mut got = [0; 12];
            let answer = timeout(Duration::from_secs(5), third.read_exact(&mut got));
            let answered = answer.await.expect("neither answered nor refused").is_ok();
            assert_eq!(answered, trusting, "{}", held.len());
        }
    }

    // A one-shot command assembles the application and never starts it.
    #[test]
    fn assembling_does_not_read_the_address() {
        let mut app = App::new().without_discovery();
        app.address = Some(Env("HWORKS_LISTEN_TEST_UNSET").into());
        assert!(app.assemble().problems().is_empty());
    }
}
