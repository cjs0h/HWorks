use std::any::{TypeId, type_name};
use std::marker::PhantomData;

use axum::body::BodyDataStream;
use axum::http::header::CONTENT_TYPE;
use futures_util::StreamExt;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::{TestApp, call};
use crate::endpoint::Endpoint;
use crate::event_stream::Events;
use crate::response::Respond;

pub struct TestEvents<T> {
    body: BodyDataStream,
    received: Vec<u8>,
    item: PhantomData<fn() -> T>,
}

impl TestApp {
    pub async fn stream<E: Endpoint>(
        &self,
        request: E::Request,
    ) -> TestEvents<<E::Response as Respond>::Body>
    where
        E::Request: Serialize,
        E::Response: Events,
    {
        let id = TypeId::of::<E>();
        let Some(meta) = self.model().endpoints().iter().find(|m| m.type_id == id) else {
            panic!(
                "`{}` is not an endpoint of this application",
                type_name::<E>()
            );
        };
        let response = call::request(self, meta, &request).open().await;
        let status = response.status();
        let is_stream = response
            .headers()
            .get(CONTENT_TYPE)
            .is_some_and(|value| value == "text/event-stream");
        let body = response.into_body();
        if !status.is_success() || !is_stream {
            let body = axum::body::to_bytes(body, usize::MAX)
                .await
                .unwrap_or_default();
            panic!(
                "the {status} response is not an event stream: {}",
                String::from_utf8_lossy(&body)
            );
        }
        TestEvents {
            body: body.into_data_stream(),
            received: Vec::new(),
            item: PhantomData,
        }
    }
}

impl<T: DeserializeOwned> TestEvents<T> {
    // `None` once the stream has closed. Dropping this is the client leaving.
    pub async fn next(&mut self) -> Option<T> {
        loop {
            if let Some(end) = self.received.windows(2).position(|pair| pair == b"\n\n") {
                let event: Vec<u8> = self.received.drain(..end + 2).collect();
                let event = String::from_utf8_lossy(&event);
                let data: Vec<&str> = event
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .collect();
                // A keep-alive comment carries no data.
                if data.is_empty() {
                    continue;
                }
                let data = data.join("\n");
                return Some(serde_json::from_str(&data).unwrap_or_else(|error| {
                    panic!("the event is not what was expected ({error}): {data}")
                }));
            }
            let chunk = self.body.next().await?;
            let chunk = chunk.expect("the event stream could not be read");
            self.received.extend_from_slice(&chunk);
        }
    }
}
