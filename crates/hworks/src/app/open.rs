use std::collections::{BTreeMap, HashMap};
use std::net::Shutdown;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use axum::response::Response;
use hyper::body::{Body as HttpBody, Frame, Incoming, SizeHint};
use socket2::SockRef;
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::listen::Limits;

const SHARDS: usize = 64;

// Apart in memory, so that cores at work on different ones do not slow each other down.
#[derive(Default)]
#[repr(align(128))]
struct Shard(Mutex<BTreeMap<(Instant, u64), CancellationToken>>);

// The connections `serve` holds.
pub(super) struct Open {
    streams: Mutex<HashMap<u64, Arc<TcpStream>>>,
    // Those with no request in flight and nothing waiting to be written, the one idle
    // longest first. Every request takes its connection out and puts it back, so there are many
    // of these for the cores to share.
    idle: [Shard; SHARDS],
    // Whether a newcomer waits for a connection to go idle.
    wanted: AtomicBool,
    went_idle: Notify,
    next: AtomicU64,
}

impl Default for Open {
    fn default() -> Self {
        Self {
            streams: Mutex::default(),
            idle: std::array::from_fn(|_| Shard::default()),
            wanted: AtomicBool::new(false),
            went_idle: Notify::new(),
            next: AtomicU64::new(0),
        }
    }
}

impl Open {
    fn idle(&self, id: u64) -> MutexGuard<'_, BTreeMap<(Instant, u64), CancellationToken>> {
        lock(&self.idle[id as usize % SHARDS].0)
    }

    fn put_idle(&self, since: Instant, id: u64, given_up: CancellationToken) {
        self.idle(id).insert((since, id), given_up);
        // `close_idlest` sets it before it looks: one that did not see this is seen here.
        if self.wanted.load(Ordering::Relaxed) {
            self.went_idle.notify_one();
        }
    }

    pub(super) fn add(self: &Arc<Self>, stream: Arc<TcpStream>, limits: Limits) -> Arc<Connection> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();
        let given_up = CancellationToken::new();
        lock(&self.streams).insert(id, stream);
        self.wanted.store(false, Ordering::Relaxed);
        self.put_idle(now, id, given_up.clone());
        let state = State {
            requests: 0,
            writing: false,
            upgraded: false,
            left_unread: false,
            idle_since: Some(now),
            close_at: after(now, limits.head),
            resting: false,
        };
        Arc::new(Connection {
            id,
            open: self.clone(),
            limits,
            given_up,
            state: Mutex::new(state),
        })
    }

    // Closes the connection that has been idle longest, if it has been so for `least`. If it
    // has not, says when it will have been, or nothing while none is idle.
    pub(super) fn close_idlest(&self, least: Duration) -> Result<(), Option<Instant>> {
        self.wanted.store(true, Ordering::Relaxed);
        loop {
            let firsts = self.idle.iter().filter_map(|shard| {
                let idle = lock(&shard.0);
                idle.first_key_value().map(|(first, _)| *first)
            });
            let Some((since, id)) = firsts.min() else {
                return Err(None);
            };
            let from = after(since, least);
            if Instant::now() < from {
                return Err(Some(from));
            }
            // Gone if a request has come on it in the meantime.
            if let Some(given_up) = self.idle(id).remove(&(since, id)) {
                given_up.cancel();
                return Ok(());
            }
        }
    }

    pub(super) async fn went_idle(&self) {
        self.went_idle.notified().await;
    }

    // Ends both directions of every connection, whoever holds its socket.
    pub(super) fn shut_down(&self) {
        for stream in lock(&self.streams).values() {
            // It fails only when the connection is gone already.
            let _ = SockRef::from(&**stream).shutdown(Shutdown::Both);
        }
    }
}

// What the socket of a connection and the requests on it know of it.
pub(super) struct Connection {
    id: u64,
    open: Arc<Open>,
    limits: Limits,
    // Cancelled to close it for a newcomer.
    given_up: CancellationToken,
    state: Mutex<State>,
}

struct State {
    requests: usize,
    // What is written to it is waiting for the client to take it.
    writing: bool,
    upgraded: bool,
    // The body of the last request was not read to its end.
    left_unread: bool,
    idle_since: Option<Instant>,
    // When to close it if it is still idle then, and whether that is still counted from the
    // last response rather than from the first byte of the next request.
    close_at: Instant,
    resting: bool,
}

impl Connection {
    pub(super) fn limits(&self) -> Limits {
        self.limits
    }

    pub(super) fn given_up(&self) -> CancellationToken {
        self.given_up.clone()
    }

    // When to close it for saying nothing, while it is idle.
    pub(super) fn close_at(&self) -> Option<Instant> {
        let state = lock(&self.state);
        state.idle_since.map(|_| state.close_at)
    }

    // Bytes have arrived from the client.
    pub(super) fn received(&self) {
        let mut state = lock(&self.state);
        if state.resting && state.idle_since.is_some() {
            state.resting = false;
            state.close_at = after(Instant::now(), self.limits.head);
        }
    }

    pub(super) fn writing(&self, writing: bool) {
        self.change(|state| state.writing = writing);
    }

    // `None` if the connection has been given up for a newcomer: its request is not to be run.
    pub(super) fn request(self: &Arc<Self>) -> Option<InFlight> {
        let mut state = lock(&self.state);
        if let Some(since) = state.idle_since.take()
            && self.open.idle(self.id).remove(&(since, self.id)).is_none()
        {
            return None;
        }
        state.requests += 1;
        state.left_unread = false;
        Some(InFlight(self.clone()))
    }

    // Whether the client may still be sending a body that nobody reads.
    pub(super) fn left_unread(&self) -> bool {
        let state = lock(&self.state);
        state.left_unread && !state.upgraded
    }

    // Its socket is being dropped.
    pub(super) fn closed(&self) {
        if let Some(since) = lock(&self.state).idle_since.take() {
            self.open.idle(self.id).remove(&(since, self.id));
        }
        lock(&self.open.streams).remove(&self.id);
    }

    fn change(&self, apply: impl FnOnce(&mut State)) {
        let mut state = lock(&self.state);
        apply(&mut state);
        let idle = state.requests == 0 && !state.writing && !state.upgraded;
        match state.idle_since {
            None if idle => {
                let now = Instant::now();
                state.idle_since = Some(now);
                state.close_at = after(now, self.limits.keep_alive);
                state.resting = true;
                self.open.put_idle(now, self.id, self.given_up.clone());
            }
            Some(since) if !idle => {
                state.idle_since = None;
                self.open.idle(self.id).remove(&(since, self.id));
            }
            _ => {}
        }
    }
}

// A request being handled or answered.
pub(super) struct InFlight(Arc<Connection>);

impl InFlight {
    // Keeps the connection from counting as idle until the response has been taken. One
    // that stops being HTTP, as for a WebSocket, never counts as idle again.
    pub(super) fn until_answered(self, response: Response, tunnel: bool) -> Response {
        let status = response.status();
        if status == StatusCode::SWITCHING_PROTOCOLS || (tunnel && status.is_success()) {
            self.0.change(|state| state.upgraded = true);
            return response;
        }
        response.map(|body| {
            Body::new(Answer {
                body,
                _request: self,
            })
        })
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.change(|state| state.requests -= 1);
    }
}

// The body of a request, which tells its connection if it is dropped before its end.
pub(super) struct Arriving {
    body: Incoming,
    // `None` once there is nothing left to read.
    connection: Option<Arc<Connection>>,
}

impl Arriving {
    pub(super) fn new(body: Incoming, connection: &Arc<Connection>) -> Self {
        let connection = (!body.is_end_stream()).then(|| connection.clone());
        Self { body, connection }
    }
}

impl HttpBody for Arriving {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let frame = ready!(Pin::new(&mut self.body).poll_frame(cx));
        // One of a given length ends with its last bytes, and may not be asked for more.
        if frame.is_none() || self.body.is_end_stream() {
            self.connection = None;
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

impl Drop for Arriving {
    fn drop(&mut self) {
        if let Some(connection) = self.connection.take() {
            lock(&connection.state).left_unread = true;
        }
    }
}

struct Answer {
    body: Body,
    _request: InFlight,
}

impl HttpBody for Answer {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

// A limit set to "for ever" must not overflow the clock.
pub(super) fn after(from: Instant, limit: Duration) -> Instant {
    from + limit.min(Duration::from_secs(365 * 24 * 60 * 60))
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
