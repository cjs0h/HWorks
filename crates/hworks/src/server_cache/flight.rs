// One caller works out a missing value while the others wait for it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::body::Bytes;
use tokio::sync::watch;
use tokio::time::timeout;

// The longest another's computation or write is waited for, so that computations that need each
// other, or one that hangs, hold no one for good.
const WAITED: Duration = Duration::from_secs(30);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// The keys someone is working on, and how many are.
#[derive(Default)]
pub(super) struct Flights(Mutex<HashMap<String, (usize, Arc<Flight>)>>);

#[derive(Default)]
struct Flight {
    // Held while the key is written, so that a computation that ends cannot write over a
    // removal that is under way.
    writing: tokio::sync::Mutex<()>,
    // How often the key has been set or removed.
    written: AtomicU64,
    // The computation that others may wait for.
    leader: Mutex<Option<Leading>>,
}

struct Leading {
    // The versions of the tags it computes under.
    stamp: Bytes,
    done: watch::Receiver<Option<Bytes>>,
}

// Held while working on a key.
pub(super) struct Seat {
    flights: Arc<Flights>,
    key: String,
    flight: Arc<Flight>,
}

pub(super) enum Turn {
    // This caller computes the value.
    Lead(Lead),
    // Another is computing it: see `received`.
    Wait(watch::Receiver<Option<Bytes>>),
}

impl Flights {
    pub(super) fn sit(self: &Arc<Self>, key: &str) -> Seat {
        let mut flights = lock(&self.0);
        let (seats, flight) = flights.entry(key.to_owned()).or_default();
        *seats += 1;
        Seat {
            flights: self.clone(),
            key: key.to_owned(),
            flight: flight.clone(),
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        lock(&self.0).len()
    }
}

impl Seat {
    pub(super) fn key(&self) -> &str {
        &self.key
    }

    // Tells the key apart from every other, of this cache or another, while the seat is held.
    pub(super) fn id(&self) -> usize {
        Arc::as_ptr(&self.flight).addr()
    }

    pub(super) fn written(&self) -> u64 {
        self.flight.written.load(Ordering::SeqCst)
    }

    // Before the key is set or removed: what is being computed now is older than that.
    pub(super) fn supersede(&self) {
        self.flight.written.fetch_add(1, Ordering::SeqCst);
        *lock(&self.flight.leader) = None;
    }

    pub(super) async fn writing(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        timeout(WAITED, self.flight.writing.lock()).await.ok()
    }

    pub(super) fn turn(&self, stamp: &Bytes) -> Turn {
        let mut leader = lock(&self.flight.leader);
        if let Some(leading) = leader.as_ref().filter(|leading| leading.stamp == *stamp) {
            return Turn::Wait(leading.done.clone());
        }
        let (done, receiver) = watch::channel(None);
        *leader = Some(Leading {
            stamp: stamp.clone(),
            done: receiver,
        });
        Turn::Lead(Lead {
            flight: self.flight.clone(),
            done,
        })
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        let mut flights = lock(&self.flights.0);
        if let Some((seats, _)) = flights.get_mut(&self.key) {
            *seats -= 1;
            if *seats == 0 {
                flights.remove(&self.key);
            }
        }
    }
}

pub(super) struct Lead {
    flight: Arc<Flight>,
    done: watch::Sender<Option<Bytes>>,
}

impl Lead {
    // For those who wait, and those who come until this is dropped.
    pub(super) fn publish(&self, value: Bytes) {
        self.done.send_replace(Some(value));
    }
}

// Dropped without a value, it lets all who wait compute their own at once.
impl Drop for Lead {
    fn drop(&mut self) {
        let mut leader = lock(&self.flight.leader);
        let own = self.done.subscribe();
        if leader
            .as_ref()
            .is_some_and(|leading| leading.done.same_channel(&own))
        {
            *leader = None;
        }
    }
}

// What the leader published, or `None` when it gave up, had nothing to share or took too long.
pub(super) async fn received(mut done: watch::Receiver<Option<Bytes>>) -> Option<Bytes> {
    let value = timeout(WAITED, done.wait_for(Option::is_some)).await;
    value.ok()?.ok()?.clone()
}
