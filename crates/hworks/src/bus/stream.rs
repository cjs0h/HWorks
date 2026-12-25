use std::pin::Pin;
use std::task::{Context, Poll};

use futures_util::stream::{self, BoxStream};
use futures_util::{Stream, StreamExt};
use tokio::sync::mpsc;

use crate::errors::ApiError;

pub(super) const CAPACITY: usize = 16;

pub(super) enum Message<T> {
    Item(T),
    End(Result<(), ApiError>),
}

pub struct Sender<T>(pub(super) mpsc::Sender<Message<T>>);

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: Send> Sender<T> {
    // Waits while the reader is behind, and fails once nobody reads any more. The bus then
    // drops the handler the next time it waits.
    pub async fn send(&self, item: T) -> Result<(), ApiError> {
        if self.0.send(Message::Item(item)).await.is_ok() {
            return Ok(());
        }
        // So that a handler that ignores this cannot keep its thread.
        tokio::task::yield_now().await;
        Err(ApiError::internal("nobody reads the stream any more"))
    }
}

pub(super) fn cut_off() -> ApiError {
    ApiError::internal("cut off while the application was shutting down")
}

// The items of a streaming command. An error is the last one.
pub struct CommandStream<T>(BoxStream<'static, Result<T, ApiError>>);

impl<T: Send + 'static> CommandStream<T> {
    pub(crate) fn new(items: impl Stream<Item = Result<T, ApiError>> + Send + 'static) -> Self {
        Self(items.fuse().boxed())
    }

    pub async fn next(&mut self) -> Option<Result<T, ApiError>> {
        self.0.next().await
    }

    // A channel that closes without saying that it ended was cut off.
    pub(super) fn receive(receiver: mpsc::Receiver<Message<T>>) -> Self {
        Self::new(stream::unfold(Some(receiver), |receiver| async move {
            let mut receiver = receiver?;
            match receiver.recv().await {
                Some(Message::Item(item)) => Some((Ok(item), Some(receiver))),
                Some(Message::End(Ok(()))) => None,
                Some(Message::End(Err(error))) => Some((Err(error), None)),
                None => Some((Err(cut_off()), None)),
            }
        }))
    }
}

impl<T> Stream for CommandStream<T> {
    type Item = Result<T, ApiError>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_next_unpin(context)
    }
}
