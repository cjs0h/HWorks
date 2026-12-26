use std::convert::Infallible;
use std::fmt::{self, Display};
use std::future::pending;
use std::marker::PhantomData;
use std::panic::AssertUnwindSafe;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header::X_CONTENT_TYPE_OPTIONS};
use axum::response::IntoResponse;
use axum::response::sse::{Event, KeepAlive, Sse};
use futures_util::future::{BoxFuture, Either, select};
use futures_util::{FutureExt, Stream, StreamExt, stream};
use schemars::JsonSchema;
use serde::Serialize;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

use crate::auth::RequestHead;
use crate::errors::ApiError;
use crate::log;
use crate::response::{Reply, Respond, ResponseDoc};
use crate::services::Tasks;

const KEEP_ALIVE: Duration = Duration::from_secs(15);
// Events waiting for the client. `send` waits while the queue is full.
const QUEUE: usize = 16;
// How long a producer has to end by itself once its client has left.
const GRACE: Duration = Duration::from_secs(5);
// How long it has once shutdown begins, unless a `send` has already failed it.
const WIND_DOWN: Duration = Duration::from_secs(1);
// A producer that ignores a failed `send` must neither spin nor escape its time limit.
const FAILED_SEND_PAUSE: Duration = Duration::from_millis(10);

type Producer<T> =
    Box<dyn FnOnce(EventSender<T>) -> BoxFuture<'static, Result<(), ApiError>> + Send>;

/// Server-sent events as a response.
///
/// Who may listen is checked when the stream opens, not afterwards: a caller who signs out or is
/// disabled meanwhile goes on listening. End the stream yourself where that matters.
pub struct EventStream<T> {
    name: String,
    produce: Producer<T>,
}

impl<T: Serialize + Send + 'static> EventStream<T> {
    pub fn new<F, Fut>(name: impl Into<String>, produce: F) -> Self
    where
        F: FnOnce(EventSender<T>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), ApiError>> + Send + 'static,
    {
        Self {
            name: one_line(&name.into()),
            produce: Box::new(|out| Box::pin(produce(out))),
        }
    }

    pub fn from_stream(
        name: impl Into<String>,
        items: impl Stream<Item = T> + Send + 'static,
    ) -> Self {
        Self::new(name, |out| async move {
            let mut items = pin!(items);
            while let Some(item) = items.next().await {
                out.send(item).await?;
            }
            Ok(())
        })
    }
}

pub struct EventSender<T> {
    name: String,
    queue: mpsc::Sender<Event>,
    tasks: Option<Tasks>,
    closed: Arc<AtomicBool>,
    item: PhantomData<fn(T)>,
}

impl<T: Serialize> EventSender<T> {
    pub async fn send(&self, item: T) -> Result<(), ApiError> {
        self.push(Event::default(), item).await
    }

    pub async fn send_with_id(&self, id: impl Display + Send, item: T) -> Result<(), ApiError> {
        let id = one_line(&id.to_string());
        self.push(Event::default().id(id), item).await
    }

    async fn push(&self, event: Event, item: T) -> Result<(), ApiError> {
        let sent = self.deliver(event, item).await;
        if sent.is_err() {
            sleep(FAILED_SEND_PAUSE).await;
        }
        sent
    }

    async fn deliver(&self, event: Event, item: T) -> Result<(), ApiError> {
        let data = serde_json::to_string(&item).map_err(ApiError::internal)?;
        let event = event.event(&self.name).data(data);
        // A full queue of a client that reads nothing would outlast the start of shutdown.
        let stopping = pin!(stopping(self.tasks.clone()));
        match select(stopping, pin!(self.queue.send(event))).await {
            Either::Right((Ok(()), _)) => Ok(()),
            _ => {
                self.closed.store(true, Ordering::Relaxed);
                Err(ApiError::internal(Closed))
            }
        }
    }
}

async fn stopping(tasks: Option<Tasks>) {
    match tasks {
        Some(tasks) => tasks.stopping().await,
        None => pending().await,
    }
}

// A line break would let a name or an id forge further lines and events.
fn one_line(text: &str) -> String {
    text.replace(['\r', '\n', '\0'], "")
}

// The client has left, or the application is stopping.
#[derive(Debug)]
struct Closed;

impl fmt::Display for Closed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the event stream is closed")
    }
}

impl std::error::Error for Closed {}

// What `TestApp::stream` accepts.
pub trait Events: Respond {}

impl<T: Serialize + JsonSchema + Send + 'static> Events for EventStream<T> {}

impl<T: Serialize + JsonSchema + Send + 'static> Respond for EventStream<T> {
    type Body = T;

    fn doc() -> ResponseDoc {
        ResponseDoc {
            content_type: Some("text/event-stream"),
            storable: false,
            ..ResponseDoc::json::<T>(StatusCode::OK)
        }
    }

    fn status(&self) -> StatusCode {
        StatusCode::OK
    }

    async fn respond(self, head: &RequestHead) -> Result<Reply, ApiError> {
        let mut response = if head.method == Method::HEAD {
            // Only the headers are sent, so nothing is made that would run for nobody.
            Sse::new(stream::empty::<Result<Event, Infallible>>()).into_response()
        } else {
            let tasks = head.extensions.get::<Tasks>().cloned();
            let mut events = run(self, tasks.clone());
            // Ends the response when shutdown begins. A client that reads nothing never gets
            // that far and is cut off when the grace period ends.
            let events = stream::poll_fn(move |cx| {
                events
                    .poll_recv(cx)
                    .map(|event| event.map(Ok::<_, Infallible>))
            })
            .take_until(stopping(tasks));
            Sse::new(events)
                .keep_alive(KeepAlive::new().interval(KEEP_ALIVE))
                .into_response()
        };
        let headers = response.headers_mut();
        headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        // Proxies such as nginx otherwise hold events back.
        headers.insert(
            HeaderName::from_static("x-accel-buffering"),
            HeaderValue::from_static("no"),
        );
        Ok(Reply::from_response(response))
    }
}

fn run<T: Send + 'static>(events: EventStream<T>, tasks: Option<Tasks>) -> mpsc::Receiver<Event> {
    let EventStream { name, produce } = events;
    let (queue, receiver) = mpsc::channel(QUEUE);
    let closed = Arc::new(AtomicBool::new(false));
    let out = EventSender {
        name: name.clone(),
        queue: queue.clone(),
        tasks: tasks.clone(),
        closed: closed.clone(),
        item: PhantomData,
    };
    let stop = tasks.clone();
    let supervised = async move {
        let producer = pin!(AssertUnwindSafe(async move { produce(out).await }).catch_unwind());
        match finish(producer, queue, stop, &closed).await {
            Some(Ok(Err(error)))
                if !error.cause().is_some_and(|cause| cause.is::<Closed>())
                    && !crate::bus::refused(&error) =>
            {
                let why = match crate::bus::json_fault(&error) {
                    Some(fault) => format!("JSON {fault}"),
                    None => format!("{error:?}"),
                };
                log::error(&format!("the `{name}` event stream failed: {why}"));
            }
            Some(Err(_)) => log::error(&format!("the `{name}` event stream panicked")),
            _ => {}
        }
    };
    // Tracked, so that shutdown waits for producers and ends them with its grace period.
    match tasks {
        Some(tasks) => drop(tasks.spawn(supervised)),
        None => drop(tokio::spawn(supervised)),
    }
    receiver
}

// Runs the producer to its end, or drops it once its time is up and returns `None`.
async fn finish<F: Future>(
    mut producer: Pin<&mut F>,
    queue: mpsc::Sender<Event>,
    tasks: Option<Tasks>,
    closed: &AtomicBool,
) -> Option<F::Output> {
    let left_the_stream = pin!(queue.closed());
    let shutting_down = pin!(stopping(tasks.clone()));
    let over = select(left_the_stream, shutting_down);
    if let Either::Left((output, _)) = select(producer.as_mut(), over).await {
        return Some(output);
    }
    // A producer waiting for its next item would never notice by itself.
    if !tasks.as_ref().is_some_and(Tasks::is_stopping) {
        // The client has left. Shutdown does not wait for what nobody is reading.
        let shutting_down = pin!(stopping(tasks));
        return match timeout(GRACE, select(producer, shutting_down)).await {
            Ok(Either::Left((output, _))) => Some(output),
            _ => None,
        };
    }
    // Shutdown has ended the response of a client that is still there.
    if let Ok(output) = timeout(WIND_DOWN, producer.as_mut()).await {
        return Some(output);
    }
    if !closed.load(Ordering::Relaxed) {
        return None;
    }
    timeout(GRACE - WIND_DOWN, producer).await.ok()
}
