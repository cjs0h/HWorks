use std::collections::HashMap;
use std::io::{self, ErrorKind, IoSlice};
use std::net::{IpAddr, Shutdown, SocketAddr};
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use futures_util::future::{Either, select};
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, Sleep, sleep_until};
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

use super::open::{Connection, Open, after, lock};
use crate::log;
use crate::rate_limit::network;

// The least a client has to take of what is waiting for it, in bytes a second.
const LEAST_RATE: f64 = 500.0;
// How long what is written may wait for a client that takes none of it. The client's system
// makes room only once much of its own buffer is free, about 128 KiB with the usual settings,
// so this long can pass between one sign of a client at the least rate and the next.
const PATIENCE: Duration = Duration::from_secs(300);
// How often in that time the system is asked for room it has not reported.
const ASKS: u32 = 30;
// What the system holds unsent for a connection. With no limit it buffers megabytes, and
// reports room only once much of that is free.
#[cfg(any(target_os = "linux", target_os = "android"))]
const UNSENT: u32 = 64 << 10;
// Where that cannot be limited, the whole buffer is.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const SEND_BUFFER: usize = 128 << 10;
// Kept from the connections for what else the process has open: its own files, the
// database's connections and the outgoing ones.
const RESERVE: u64 = 128;

// What `serve` holds a connection to.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    // For the head of a request to arrive.
    pub(crate) head: Duration,
    // How long a kept-alive connection may be idle between requests.
    pub(crate) keep_alive: Duration,
    // How long what is written may wait for a client that takes none of it.
    pub(crate) write: Duration,
    // Bytes a second: what a client takes earns it the time that would take at this rate.
    pub(crate) rate: f64,
    // How long a connection is idle before it may be closed for a newcomer, so that one just
    // admitted has the time to send its request.
    pub(crate) eviction: Duration,
    // For what a client still sends of a body when its request has been answered.
    pub(crate) rest: Rest,
}

// How long, and how much of it, is read for a client to come to its answer. A connection closed
// with bytes unread is reset, which fails what the client is sending and can take the answer from it.
#[derive(Clone, Copy)]
pub(crate) struct Rest {
    pub(crate) time: Duration,
    // How long nothing may arrive.
    pub(crate) silence: Duration,
    pub(crate) bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            head: Duration::from_secs(30),
            keep_alive: Duration::from_secs(75),
            write: PATIENCE,
            rate: LEAST_RATE,
            eviction: Duration::from_millis(50),
            rest: Rest {
                time: Duration::from_secs(10),
                silence: Duration::from_secs(2),
                bytes: 64 << 20,
            },
        }
    }
}

// The listener of `serve`, which holds at most `limit` connections open.
pub(super) struct Listening {
    listener: TcpListener,
    free: Arc<Semaphore>,
    limit: usize,
    limits: Limits,
    open: Arc<Open>,
    // Counts the tasks of the connections and their sockets, which upgraded ones keep.
    tracker: TaskTracker,
    // Where the connections of one address are bounded.
    addresses: Option<Arc<Addresses>>,
    // Accepted, and not yet given a place.
    next: Option<(TcpStream, SocketAddr, Option<Held>)>,
    told_full: Option<Instant>,
    told_failing: Option<Instant>,
    told_unprepared: Option<Instant>,
    told_refused: Option<Instant>,
}

// How many connections each address holds.
struct Addresses {
    most: usize,
    held: Mutex<HashMap<IpAddr, usize>>,
}

impl Addresses {
    // `None` if the client's address holds as many as it may.
    fn hold(self: &Arc<Self>, client: IpAddr) -> Option<Held> {
        let address = network(client);
        let mut held = lock(&self.held);
        let count = held.entry(address).or_default();
        if *count >= self.most {
            return None;
        }
        *count += 1;
        Some(Held(self.clone(), address))
    }
}

// A connection counted against its address until this is dropped.
struct Held(Arc<Addresses>, IpAddr);

impl Drop for Held {
    fn drop(&mut self) {
        let mut held = lock(&self.0.held);
        if let Some(count) = held.get_mut(&self.1) {
            *count -= 1;
            if *count == 0 {
                held.remove(&self.1);
            }
        }
    }
}

// Keeps its place among the open connections for as long as the socket lives, which is
// longer than the HTTP connection when a request has upgraded it.
pub(super) struct Socket {
    stream: Arc<TcpStream>,
    connection: Arc<Connection>,
    writing: Writing,
    // Once nothing more is written, while the client may still be sending.
    closing: Option<Closing>,
    _tracked: TaskTrackerToken,
    _place: OwnedSemaphorePermit,
    _held: Option<Held>,
}

struct Writing {
    // Whether the connection has been told that bytes are waiting for the client.
    waiting: bool,
    patience: Patience,
    // When to ask the system whether it has room after all.
    ask: Option<Instant>,
    alarm: Option<Pin<Box<Sleep>>>,
}

struct Closing {
    // When to stop reading whatever arrives, and how much more of it to take.
    until: Instant,
    left: usize,
    alarm: Pin<Box<Sleep>>,
}

// How much longer the client may leave the server waiting to write. What it takes earns it
// time back, as much as that would take at the least rate, and never more than it began with.
struct Patience {
    left: Duration,
    // Since when the system has had no room.
    since: Option<Instant>,
}

impl Patience {
    fn new(limits: Limits) -> Self {
        Self {
            left: limits.write,
            since: None,
        }
    }

    // The system has no room. When the client is to be given up if it has none until then.
    fn wait(&mut self, now: Instant) -> Instant {
        after(*self.since.get_or_insert(now), self.left)
    }

    fn took(&mut self, bytes: usize, now: Instant, limits: Limits) {
        if let Some(since) = self.since.take() {
            self.left = self
                .left
                .saturating_sub(now.saturating_duration_since(since));
        }
        let earned = Duration::from_secs_f64(bytes as f64 / limits.rate);
        self.left = self.left.saturating_add(earned).min(limits.write);
    }
}

impl Listening {
    pub(super) fn new(listener: TcpListener, limit: usize, limits: Limits) -> Self {
        let limit = limit.min(Semaphore::MAX_PERMITS);
        Self {
            listener,
            free: Arc::new(Semaphore::new(limit)),
            limit,
            limits,
            open: Arc::default(),
            tracker: TaskTracker::new(),
            addresses: None,
            next: None,
            told_full: None,
            told_failing: None,
            told_unprepared: None,
            told_refused: None,
        }
    }

    // Holds each client address to `most` connections, if that is given.
    pub(super) fn per_address(mut self, most: Option<usize>) -> Self {
        self.addresses = most.map(|most| {
            Arc::new(Addresses {
                most,
                held: Mutex::default(),
            })
        });
        self
    }

    pub(super) fn open(&self) -> Arc<Open> {
        self.open.clone()
    }

    pub(super) fn tracker(&self) -> TaskTracker {
        self.tracker.clone()
    }

    // May be dropped at any point without losing a connection: one not yet given a place
    // is closed with the listener.
    pub(super) async fn accept(&mut self) -> (Socket, SocketAddr) {
        while self.next.is_none() {
            match self.listener.accept().await {
                Ok((stream, client)) => self.admit(stream, client),
                Err(error) => failed(&error, &mut self.told_failing).await,
            }
        }
        let place = self.place().await;
        let (stream, client, held) = self.next.take().expect("accepted above");
        if let Err(error) = prepare(&stream)
            && due(&mut self.told_unprepared, Duration::from_secs(60))
        {
            log::warn(&format!("cannot set the options of a connection: {error}"));
        }
        let stream = Arc::new(stream);
        let socket = Socket {
            connection: self.open.add(stream.clone(), self.limits),
            stream,
            writing: Writing {
                waiting: false,
                patience: Patience::new(self.limits),
                ask: None,
                alarm: None,
            },
            closing: None,
            _tracked: self.tracker.token(),
            _place: place,
            _held: held,
        };
        (socket, client)
    }

    // Refused before it takes a place or has another closed to make one.
    fn admit(&mut self, stream: TcpStream, client: SocketAddr) {
        let Some(addresses) = &self.addresses else {
            self.next = Some((stream, client, None));
            return;
        };
        if let Some(held) = addresses.hold(client.ip()) {
            self.next = Some((stream, client, Some(held)));
            return;
        }
        // A reset leaves nothing behind for the many that may come.
        let _ = SockRef::from(&stream).set_linger(Some(Duration::ZERO));
        if due(&mut self.told_refused, Duration::from_secs(60)) {
            log::warn(&format!(
                "refusing a connection from {}, which holds {} already \
                 (App::max_connections_per_address; behind a proxy, App::trust_forwarded_for())",
                network(client.ip()),
                addresses.most
            ));
        }
    }

    // A place among the open connections. With none free, the connection idle longest is
    // closed to free one, and the newcomer waits only while none is idle.
    async fn place(&mut self) -> OwnedSemaphorePermit {
        if let Ok(place) = self.free.clone().try_acquire_owned() {
            return place;
        }
        if due(&mut self.told_full, Duration::from_secs(60)) {
            log::warn(&format!(
                "all {} connections are in use: idle ones are closed for new ones, which wait \
                 while none is idle (App::max_connections)",
                self.limit
            ));
        }
        let mut place = pin!(self.free.clone().acquire_owned());
        loop {
            let may = match self.open.close_idlest(self.limits.eviction) {
                Ok(()) => break,
                Err(may) => may,
            };
            let something = async {
                match may {
                    Some(at) => sleep_until(at).await,
                    None => self.open.went_idle().await,
                }
            };
            if let Either::Left((place, _)) = select(place.as_mut(), pin!(something)).await {
                return place.expect("the semaphore is never closed");
            }
        }
        place.await.expect("the semaphore is never closed")
    }
}

impl Socket {
    pub(super) fn connection(&self) -> Arc<Connection> {
        self.connection.clone()
    }

    // `tried` is what writing through the runtime came to, and `direct` writes what the system
    // has room for without waiting to be told that there is some.
    fn keep_pace(
        &mut self,
        cx: &mut Context<'_>,
        tried: Poll<io::Result<usize>>,
        direct: impl FnOnce(SockRef<'_>) -> io::Result<usize>,
    ) -> Poll<io::Result<usize>> {
        match tried {
            // The system had room to report: the client is taking what it is sent.
            Poll::Ready(done) => {
                if let Ok(taken) = done {
                    let limits = self.connection.limits();
                    self.writing.patience.took(taken, Instant::now(), limits);
                    self.writing.ask = None;
                }
                Poll::Ready(done)
            }
            Poll::Pending => self.wait_for_client(cx, direct),
        }
    }

    // Ends the connection of a client that takes too little of what is waiting for it.
    fn wait_for_client(
        &mut self,
        cx: &mut Context<'_>,
        direct: impl FnOnce(SockRef<'_>) -> io::Result<usize>,
    ) -> Poll<io::Result<usize>> {
        if !self.writing.waiting {
            self.writing.waiting = true;
            self.connection.writing(true);
        }
        let limits = self.connection.limits();
        let now = Instant::now();
        let until = self.writing.patience.wait(now);
        let next = || after(now, limits.write / ASKS);
        if now >= until.min(*self.writing.ask.get_or_insert_with(next)) {
            // The system may have room that it has not reported.
            let taken = match direct(SockRef::from(&*self.stream)) {
                Ok(taken) => taken,
                Err(error) if error.kind() == ErrorKind::WouldBlock => 0,
                Err(error) => return Poll::Ready(Err(error)),
            };
            if taken > 0 {
                self.writing.patience.took(taken, now, limits);
                // And for more.
                self.writing.ask = Some(now);
                return Poll::Ready(Ok(taken));
            }
            if now >= until {
                // A reset drops what the system still holds for a client that will not take it.
                let _ = SockRef::from(&*self.stream).set_linger(Some(Duration::ZERO));
                let why = "the client takes too little of what is written to it";
                return Poll::Ready(Err(io::Error::new(ErrorKind::TimedOut, why)));
            }
            self.writing.ask = Some(next());
        }
        let at = self.writing.ask.map_or(until, |ask| ask.min(until));
        let alarm = self
            .writing
            .alarm
            .get_or_insert_with(|| Box::pin(sleep_until(at)));
        if alarm.deadline() != at {
            alarm.as_mut().reset(at);
        }
        if alarm.as_mut().poll(cx).is_ready() {
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    }

    // Reads and drops what still arrives, until the client has closed its end or has had its share.
    fn read_the_rest(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let rest = self.connection.limits().rest;
        let closing = self.closing.get_or_insert_with(|| {
            let now = Instant::now();
            Closing {
                until: after(now, rest.time),
                left: rest.bytes,
                alarm: Box::pin(sleep_until(after(now, rest.silence.min(rest.time)))),
            }
        });
        let mut dropped = [0; 8 << 10];
        let mut heard = false;
        while let Poll::Ready(ready) = self.stream.poll_read_ready(cx) {
            let read = ready.and_then(|()| self.stream.try_read(&mut dropped));
            match read {
                Ok(read) if read > 0 && read < closing.left => {
                    closing.left -= read;
                    heard = true;
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                _ => return Poll::Ready(()),
            }
        }
        if heard {
            // Looked at here too: the alarm does not come to ring while bytes arrive all the time.
            let now = Instant::now();
            if now >= closing.until {
                return Poll::Ready(());
            }
            let silent = after(now, rest.silence);
            closing.alarm.as_mut().reset(silent.min(closing.until));
        }
        closing.alarm.as_mut().poll(cx)
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.connection.closed();
    }
}

// Each is wanted whatever becomes of the others.
fn prepare(stream: &TcpStream) -> io::Result<()> {
    // Without it the end of a response can wait 40 ms and more for the client to
    // acknowledge what was sent before.
    let nodelay = stream.set_nodelay(true);
    let socket = SockRef::from(stream);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let unsent = socket.set_tcp_notsent_lowat(UNSENT);
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let unsent = socket.set_send_buffer_size(SEND_BUFFER);
    nodelay
        .and(unsent)
        .and(socket.set_tcp_keepalive(&keepalive()))
}

// A peer that has gone is found out after a minute of quiet and another of probes. It does not
// reach one that vanishes with bytes on their way, which the system gives up in its own time:
// the limit that would is also applied to a client that is merely slow to make room.
fn keepalive() -> TcpKeepalive {
    #[allow(unused_mut)]
    let mut keepalive = TcpKeepalive::new().with_time(Duration::from_secs(60));
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_vendor = "apple",
        windows
    ))]
    {
        keepalive = keepalive
            .with_interval(Duration::from_secs(10))
            .with_retries(6);
    }
    keepalive
}

// What `TcpStream` does through `AsyncWrite`, which needs it to be owned alone.
fn write_to(
    stream: &TcpStream,
    cx: &mut Context<'_>,
    write: impl Fn(&TcpStream) -> io::Result<usize>,
) -> Poll<io::Result<usize>> {
    loop {
        ready!(stream.poll_write_ready(cx))?;
        match write(stream) {
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            done => return Poll::Ready(done),
        }
    }
}

// How many connections `serve` takes at once: as many as asked for, if the process may hold
// open two files for each, once the system's limit is raised as far as it goes.
pub(super) fn cap(asked: Option<usize>) -> usize {
    let wanted = asked.unwrap_or(10_000);
    // A connection that is being sent a file holds that open too.
    let needed = (wanted as u64).saturating_mul(2).saturating_add(RESERVE);
    let Some(files) = open_files(needed) else {
        return wanted;
    };
    // A small limit is shared evenly with the application.
    let room = (files - RESERVE.min(files / 2)) / 2;
    let room = usize::try_from(room.max(1)).unwrap_or(usize::MAX);
    if wanted <= room {
        return wanted;
    }
    let message = format!(
        "at most {room} connections are served at once, not {wanted}: the process may open \
         {files} files, and a connection can need two. Raise the limit on open files to \
         {needed} (ulimit -n, or LimitNOFILE= for a service) or set App::max_connections"
    );
    match asked {
        Some(_) => log::warn(&message),
        None => log::info(&message),
    }
    room
}

// Raises the soft limit on open files to the hard one. `None` if there is no limit.
#[cfg(unix)]
fn open_files(needed: u64) -> Option<u64> {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    let limit = getrlimit(Resource::Nofile);
    let now = limit.current?;
    // Some systems refuse "no limit", so what is needed is asked for next.
    let enough = limit.maximum.map_or(needed, |maximum| maximum.min(needed));
    for current in [limit.maximum, Some(enough)] {
        if current.is_some_and(|current| current <= now) {
            continue;
        }
        let raised = Rlimit {
            current,
            maximum: limit.maximum,
        };
        if setrlimit(Resource::Nofile, raised).is_ok() {
            return current;
        }
    }
    Some(now)
}

#[cfg(not(unix))]
fn open_files(_: u64) -> Option<u64> {
    None
}

// An error of the one connection being accepted does not come back, so the next is taken at
// once. Others, such as having no file descriptors or memory left, do until something is
// freed: waiting for that keeps the loop from spinning.
async fn failed(error: &io::Error, told: &mut Option<Instant>) {
    if matches!(
        error.kind(),
        ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
            | ErrorKind::HostUnreachable
            | ErrorKind::Interrupted
            | ErrorKind::NetworkDown
            | ErrorKind::NetworkUnreachable
    ) {
        return;
    }
    if due(told, Duration::from_secs(1)) {
        log::warn(&format!("cannot accept connections, trying again: {error}"));
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
}

// Whether it has been long enough since this was last logged.
fn due(last: &mut Option<Instant>, apart: Duration) -> bool {
    if last.is_some_and(|last| last.elapsed() < apart) {
        return false;
    }
    *last = Some(Instant::now());
    true
}

impl AsyncRead for Socket {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            ready!(self.stream.poll_read_ready(cx))?;
            match self.stream.try_read_buf(buf) {
                // A short read clears no readiness: with it would go the report of bytes that
                // have arrived since, which nothing would make again.
                Ok(read) => {
                    if read > 0 {
                        self.connection.received();
                        #[cfg(test)]
                        tests::after_read(&self.stream, buf.remaining());
                    }
                    return Poll::Ready(Ok(()));
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) => return Poll::Ready(Err(error)),
            }
        }
    }
}

impl AsyncWrite for Socket {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let tried = write_to(&self.stream, cx, |stream| stream.try_write(buf));
        self.keep_pace(cx, tried, |socket| socket.send(buf))
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let tried = write_to(&self.stream, cx, |stream| stream.try_write_vectored(bufs));
        self.keep_pace(cx, tried, |socket| socket.send_vectored(bufs))
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    // Asked for by a writer that has handed over all it had.
    fn poll_flush(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        if std::mem::take(&mut self.writing.waiting) {
            self.connection.writing(false);
        }
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.closing.is_none() {
            SockRef::from(&*self.stream).shutdown(Shutdown::Write)?;
            if !self.connection.left_unread() {
                return Poll::Ready(Ok(()));
            }
        }
        self.read_the_rest(cx).map(Ok)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use axum::body::Body;
    use axum::http::{Method, Response};
    use futures_util::FutureExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::{sleep, timeout};

    use super::*;

    // Run once, when the server next reads less than it had room for from the client at this
    // address.
    pub(in crate::app) static AFTER_SHORT_READ: Mutex<Option<Pause>> = Mutex::new(None);
    pub(in crate::app) type Pause = (SocketAddr, Box<dyn FnOnce() + Send>);

    pub(super) fn after_read(stream: &TcpStream, room_left: usize) {
        if room_left == 0 {
            return;
        }
        let peer = stream.peer_addr().ok();
        let pause = lock(&AFTER_SHORT_READ).take_if(|(client, _)| peer == Some(*client));
        if let Some((_, run)) = pause {
            run();
        }
    }

    // A busy machine can be out of ports for a while: waits for one.
    pub(in crate::app) async fn with_a_port<T, F>(mut attempt: impl FnMut() -> F) -> T
    where
        F: Future<Output = io::Result<T>>,
    {
        let until = Instant::now() + Duration::from_secs(120);
        loop {
            match attempt().await {
                Ok(done) => return done,
                Err(error) => {
                    let none_free = matches!(
                        error.kind(),
                        ErrorKind::AddrInUse | ErrorKind::AddrNotAvailable
                    );
                    assert!(none_free && Instant::now() < until, "{error}");
                }
            }
            sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn at_the_limit_nothing_is_accepted_and_that_is_said_once_a_minute() {
        let listener = with_a_port(|| TcpListener::bind("127.0.0.1:0")).await;
        let address = listener.local_addr().unwrap();
        let _clients = [
            with_a_port(|| TcpStream::connect(address)).await,
            with_a_port(|| TcpStream::connect(address)).await,
        ];
        // Nothing is closed for the second in the time this takes.
        let limits = Limits {
            eviction: Duration::from_secs(60),
            ..Limits::default()
        };
        let mut listening = Listening::new(listener, 1, limits);
        let soon = Duration::from_millis(50);

        let first = listening.accept().await;
        assert_eq!(listening.told_full, None);
        assert!(timeout(soon, listening.accept()).await.is_err());
        let just_admitted = first.0.connection().given_up();
        assert!(!just_admitted.is_cancelled(), "given up at once");
        let told = listening.told_full.expect("not said");
        assert!(timeout(soon, listening.accept()).await.is_err());
        assert_eq!(listening.told_full, Some(told), "said again at once");

        drop(first);
        listening.accept().await;
    }

    // One connection at the other end of a listener that has admitted it.
    async fn admitted() -> (Listening, Socket, TcpStream) {
        let listener = with_a_port(|| TcpListener::bind("127.0.0.1:0")).await;
        let address = listener.local_addr().unwrap();
        let client = with_a_port(|| TcpStream::connect(address)).await;
        let mut listening = Listening::new(listener, 1, Limits::default());
        let (socket, _) = listening.accept().await;
        (listening, socket, client)
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_admitted_connection_keeps_little_unsent_and_probes_a_quiet_peer() {
        let (_listening, socket, _client) = admitted().await;
        let options = SockRef::from(&*socket.stream);
        assert!(options.tcp_nodelay().unwrap());
        assert_eq!(options.tcp_notsent_lowat().unwrap(), UNSENT);
        assert!(options.keepalive().unwrap());
        let quiet = options.tcp_keepalive_time().unwrap();
        let apart = options.tcp_keepalive_interval().unwrap();
        let probes = options.tcp_keepalive_retries().unwrap();
        assert_eq!(quiet + apart * probes, Duration::from_secs(120));
    }

    #[tokio::test]
    async fn shutting_a_socket_down_ends_what_the_client_reads() {
        let (_listening, mut socket, mut client) = admitted().await;
        socket.shutdown().await.unwrap();
        let mut byte = [0; 1];
        let read = timeout(Duration::from_secs(5), client.read(&mut byte));
        assert_eq!(read.await.expect("still open").unwrap(), 0);
    }

    #[tokio::test]
    async fn a_connection_that_has_stopped_being_http_is_never_the_idle_one() {
        for (status, method) in [(101, Method::GET), (200, Method::CONNECT)] {
            let (listening, socket, _client) = admitted().await;
            let request = socket.connection().request().unwrap();
            let response = Response::builder().status(status).body(Body::empty());
            request.until_answered(response.unwrap(), method == Method::CONNECT);
            let idlest = listening.open().close_idlest(Duration::ZERO);
            assert_eq!(idlest, Err(None), "{status} {method}");
        }
    }

    #[tokio::test]
    async fn the_connection_idle_longest_is_given_up_whichever_it_is() {
        let listener = with_a_port(|| TcpListener::bind("127.0.0.1:0")).await;
        let address = listener.local_addr().unwrap();
        let mut listening = Listening::new(listener, 200, Limits::default());
        let mut held = Vec::new();
        for _ in 0..150 {
            let client = with_a_port(|| TcpStream::connect(address)).await;
            let (socket, _) = listening.accept().await;
            held.push((socket.connection(), socket, client));
        }
        // The first of all has just been used, and the second is in use.
        drop(held[0].0.request().unwrap());
        let _busy = held[1].0.request().unwrap();

        let order = (2..150).chain([0]);
        for next in order {
            listening.open().close_idlest(Duration::ZERO).unwrap();
            assert!(held[next].0.given_up().is_cancelled(), "not {next}");
            assert!(held[next].0.request().is_none(), "{next} is still used");
        }
        assert_eq!(listening.open().close_idlest(Duration::ZERO), Err(None));
        assert!(!held[1].0.given_up().is_cancelled());
    }

    // The connection goes idle while the newcomer looks for one and settles down to wait.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_newcomer_never_misses_a_connection_that_goes_idle() {
        let (_listening, socket, _client) = admitted().await;
        let open = Arc::new(Open::default());
        for _ in 0..5_000 {
            let connection = open.add(socket.stream.clone(), Limits::default());
            let request = connection.request().unwrap();
            let done = tokio::spawn(async move { drop(request) });
            let found = async {
                while open.close_idlest(Duration::ZERO).is_err() {
                    open.went_idle().await;
                }
            };
            let found = timeout(Duration::from_secs(5), found).await;
            found.expect("never told of it");
            done.await.unwrap();
        }
    }

    #[tokio::test]
    async fn as_many_places_as_can_be_asked_for_are_no_panic() {
        let listener = with_a_port(|| TcpListener::bind("127.0.0.1:0")).await;
        Listening::new(listener, usize::MAX, Limits::default());
    }

    #[test]
    fn an_address_holds_no_more_than_it_may_with_ipv6_counted_by_its_64() {
        let addresses = Arc::new(Addresses {
            most: 2,
            held: Mutex::default(),
        });
        let hold = |address: &str| addresses.hold(address.parse().unwrap());
        let first = hold("2001:db8::1").unwrap();
        let second = hold("2001:db8::ffff:2").unwrap();
        assert!(hold("2001:db8::3").is_none());
        assert!(hold("2001:db8:0:1::1").is_some());
        let mapped = hold("::ffff:192.0.2.1").unwrap();
        let plain = hold("192.0.2.1").unwrap();
        assert!(hold("192.0.2.1").is_none());
        assert!(hold("192.0.2.2").is_some());

        drop(first);
        assert!(hold("2001:db8::3").is_some());
        drop((second, mapped, plain));
        assert!(lock(&addresses.held).is_empty(), "addresses are kept");
    }

    #[tokio::test]
    async fn a_connection_over_the_share_of_its_address_is_refused_at_once() {
        let listener = with_a_port(|| TcpListener::bind("127.0.0.1:0")).await;
        let address = listener.local_addr().unwrap();
        let mut listening = Listening::new(listener, 10, Limits::default()).per_address(Some(1));
        let soon = Duration::from_millis(100);

        let held = with_a_port(|| TcpStream::connect(address)).await;
        let first = listening.accept().await;
        let mut over = with_a_port(|| TcpStream::connect(address)).await;
        assert!(timeout(soon, listening.accept()).await.is_err(), "taken");
        let read = timeout(Duration::from_secs(5), over.read(&mut [0; 1])).await;
        assert!(matches!(read.expect("left open"), Ok(0) | Err(_)));

        drop((first, held));
        let _next = with_a_port(|| TcpStream::connect(address)).await;
        let next = timeout(Duration::from_secs(5), listening.accept()).await;
        next.expect("the place of the one that left is not given back");
    }

    // How many times a client that takes `step` bytes each time, at `rate` bytes a second, is
    // seen before it is given up, if it is in a hundred.
    fn seen_before_given_up(rate: f64, step: usize) -> Option<usize> {
        let limits = Limits::default();
        let mut patience = Patience::new(limits);
        let mut now = Instant::now();
        (0..100).find(|_| {
            let until = patience.wait(now);
            now += Duration::from_secs_f64(step as f64 / rate);
            if now >= until {
                return true;
            }
            patience.took(step, now, limits);
            false
        })
    }

    #[test]
    fn five_hundred_bytes_a_second_keep_a_place_and_less_loses_it() {
        // More than a client's system was seen to hold back before it made room again.
        let step = 140_000;
        assert_eq!(seen_before_given_up(500.0, step), None);
        assert_eq!(seen_before_given_up(5_000.0, step), None);
        assert!(seen_before_given_up(450.0, step).is_some());
        let mut silent = Patience::new(Limits::default());
        let now = Instant::now();
        assert_eq!(silent.wait(now), now + Duration::from_secs(300));
    }

    #[tokio::test]
    async fn only_an_error_of_one_connection_is_retried_at_once() {
        let mut told = None;
        for kind in [ErrorKind::ConnectionAborted, ErrorKind::ConnectionReset] {
            let error = io::Error::from(kind);
            assert!(failed(&error, &mut told).now_or_never().is_some());
        }
        assert_eq!(told, None);

        // EMFILE and ENFILE, then no memory, then anything not known.
        let others = [
            io::Error::from_raw_os_error(24),
            io::Error::from_raw_os_error(23),
            io::Error::from(ErrorKind::OutOfMemory),
            io::Error::other("no buffer space"),
        ];
        for error in &others {
            let from = Instant::now();
            failed(error, &mut told).await;
            assert!(from.elapsed() >= Duration::from_millis(100), "{error}");
        }
    }
}
