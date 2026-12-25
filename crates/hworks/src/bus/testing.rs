use std::any::{Any, TypeId, type_name};
use std::sync::{Arc, Mutex, PoisonError};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::registry::ByName;
use super::seams::{send_json, stream_json};
use super::{AnyCommand, Bus, Command, Core, Event, Fake, StreamCommand, fault, write};
use crate::errors::Result;
use crate::testing::TestApp;

pub(super) type FakeFn<C> = Arc<dyn Fn(C) -> Result<<C as Command>::Output> + Send + Sync>;

pub(super) type FakeStreamFn<C> =
    Arc<dyn Fn(C) -> Result<Vec<<C as StreamCommand>::Item>> + Send + Sync>;

// What was sent and published, as JSON, or why it could not be written.
#[derive(Default)]
pub(super) struct Records {
    sent: Entries,
    published: Entries,
}

type Entries = Vec<(TypeId, Written)>;

type Written = std::result::Result<Value, String>;

impl Core {
    fn record<T: Serialize + 'static>(&self, value: &T, list: fn(&mut Records) -> &mut Entries) {
        if let Some(records) = &self.records {
            let mut records = records.lock().unwrap_or_else(PoisonError::into_inner);
            let written = serde_json::to_value(value).map_err(|error| fault(&error));
            let entry = (TypeId::of::<T>(), written);
            list(&mut records).push(entry);
        }
    }

    pub(super) fn record_sent<C: AnyCommand>(&self, command: &C) {
        self.record(command, |records| &mut records.sent);
    }

    pub(super) fn record_published<E: Event>(&self, event: &E) {
        self.record(event, |records| &mut records.published);
    }
}

fn of_type<T: DeserializeOwned + 'static>(entries: &[(TypeId, Written)]) -> Vec<T> {
    let read = |written: &Written| {
        let value = written.clone()?;
        serde_json::from_value(value).map_err(|error| fault(&error))
    };
    entries
        .iter()
        .filter(|(id, _)| *id == TypeId::of::<T>())
        .map(|(_, written)| {
            read(written).unwrap_or_else(|why| {
                panic!("`{}` cannot be carried as JSON: {why}", type_name::<T>())
            })
        })
        .collect()
}

impl TestApp {
    pub fn bus(&self) -> Bus {
        self.services().get().expect("every application has a bus")
    }

    // The commands of type `C` sent or streamed so far, in order.
    pub fn sent<C: AnyCommand>(&self) -> Vec<C> {
        self.records(|records| of_type(&records.sent))
    }

    pub fn published<E: Event>(&self) -> Vec<E> {
        self.records(|records| of_type(&records.published))
    }

    // Replaces the handler of `C`, or the remote service that handles it.
    pub fn fake_handler<C: Command>(
        &self,
        fake: impl Fn(C) -> Result<C::Output> + Send + Sync + 'static,
    ) {
        let fake: FakeFn<C> = Arc::new(fake);
        self.fake::<C>(Box::new(fake), ByName::Send(send_json::<C>));
    }

    // The same for a streaming command: `fake` gives all the items at once.
    pub fn fake_stream_handler<C: StreamCommand>(
        &self,
        fake: impl Fn(C) -> Result<Vec<C::Item>> + Send + Sync + 'static,
    ) {
        let fake: FakeStreamFn<C> = Arc::new(fake);
        self.fake::<C>(Box::new(fake), ByName::Stream(stream_json::<C>));
    }

    fn fake<C: AnyCommand>(&self, call: Box<dyn Any + Send + Sync>, by_name: ByName) {
        let core = self.bus().core().expect("the application is running");
        if let Err(why) = core.claim::<C>("command", C::NAME) {
            panic!("{why}");
        }
        let fake = Fake {
            name: C::NAME,
            call,
            by_name,
        };
        write(&core.fakes).insert(TypeId::of::<C>(), fake);
    }

    fn records<T>(&self, read: impl FnOnce(&Records) -> T) -> T {
        let core = self.bus().core().expect("the application is running");
        let records: &Mutex<Records> = core.records.as_ref().expect("a TestApp keeps records");
        read(&records.lock().unwrap_or_else(PoisonError::into_inner))
    }
}
