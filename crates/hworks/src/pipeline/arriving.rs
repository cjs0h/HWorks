use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};

use axum::http::header::{CONNECTION, RETRY_AFTER};
use axum::http::{HeaderValue, StatusCode};

use crate::errors::ApiError;
use crate::log;

// The start of every body is not counted, so that small requests are served whatever large ones
// do. How many there can be of those is limited by the connections.
const FREE: usize = 64 * 1024;
// A client address may take a tenth: as much as eight bodies of the largest size, or 64 MiB.
const DEFAULT: usize = 640 * 1024 * 1024;
const LARGEST_BODIES: usize = 80;

// The memory of the bodies that are still arriving, which a client can make last for as long as it
// likes to take.
pub(crate) struct Arriving {
    total: usize,
    per_client: usize,
    taken: Mutex<Taken>,
    refusals: log::Minutely,
}

#[derive(Default)]
struct Taken {
    all: usize,
    // Only those that have taken some.
    holders: HashMap<Holder, usize>,
}

// Whose bodies are counted together.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Holder {
    Client(Option<IpAddr>),
    // The applications that hold the key of the `RemoteServer`, which may take half of the room.
    #[cfg(feature = "remote")]
    Remote,
}

impl Arriving {
    // `largest` is the most that one body may be, for which there is always room.
    pub(crate) fn new(total: Option<usize>, largest: usize) -> Self {
        let total = total.unwrap_or(DEFAULT.max(largest.saturating_mul(LARGEST_BODIES)));
        let per_client = (total / 10).max(largest);
        Self {
            total: total.max(per_client),
            per_client,
            taken: Mutex::default(),
            refusals: log::Minutely::default(),
        }
    }

    pub(crate) fn body(&self, holder: Holder) -> Part<'_> {
        Part {
            arriving: self,
            holder,
            bytes: 0,
        }
    }

    // Who the limit is about, and the most that they may take.
    fn share(&self, holder: Holder) -> (&'static str, usize) {
        match holder {
            Holder::Client(_) => ("one client address", self.per_client),
            #[cfg(feature = "remote")]
            Holder::Remote => ("remote callers", self.per_client.max(self.total / 2)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Taken> {
        self.taken.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take(&self, holder: Holder, bytes: usize) -> Result<(), ApiError> {
        let mut taken = self.lock();
        let own = taken.holders.get(&holder).copied().unwrap_or_default();
        let share = self.share(holder);
        let (whose, most) = if bytes > share.1.saturating_sub(own) {
            share
        } else if bytes > self.total.saturating_sub(taken.all) {
            ("all clients", self.total)
        } else {
            taken.all += bytes;
            taken.holders.insert(holder, own + bytes);
            return Ok(());
        };
        drop(taken);
        if self.refusals.due() {
            log::warn(&format!(
                "refusing a request body: those still arriving from {whose} take the {most} bytes \
                 of memory they may (App::max_body_memory; behind a proxy, \
                 App::trust_forwarded_for())"
            ));
        }
        Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "too many large request bodies are arriving at once",
        )
        .with_header(RETRY_AFTER, HeaderValue::from_static("1"))
        .with_header(CONNECTION, HeaderValue::from_static("close"))
        .already_logged())
    }
}

// What one body has taken, until it has arrived or is given up.
pub(crate) struct Part<'a> {
    arriving: &'a Arriving,
    holder: Holder,
    bytes: usize,
}

impl Part<'_> {
    pub(crate) fn grow_to(&mut self, length: usize) -> Result<(), ApiError> {
        let counted = length.saturating_sub(FREE);
        if counted > self.bytes {
            self.arriving.take(self.holder, counted - self.bytes)?;
            self.bytes = counted;
        }
        Ok(())
    }
}

impl Drop for Part<'_> {
    fn drop(&mut self) {
        if self.bytes == 0 {
            return;
        }
        let mut taken = self.arriving.lock();
        taken.all -= self.bytes;
        if let Some(own) = taken.holders.get_mut(&self.holder) {
            *own -= self.bytes;
            if *own == 0 {
                taken.holders.remove(&self.holder);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: usize = 1024 * 1024;

    #[test]
    fn one_body_of_the_largest_size_always_fits() {
        for (total, largest, expected) in [
            (None, 2 * MIB, (640 * MIB, 64 * MIB)),
            (None, 100 * MIB, (8000 * MIB, 800 * MIB)),
            (None, usize::MAX, (usize::MAX, usize::MAX)),
            (Some(200 * MIB), 2 * MIB, (200 * MIB, 20 * MIB)),
            (Some(10 * MIB), 2 * MIB, (10 * MIB, 2 * MIB)),
            (Some(0), 2 * MIB, (2 * MIB, 2 * MIB)),
        ] {
            let client = Holder::Client(None);
            let arriving = Arriving::new(total, largest);
            assert_eq!((arriving.total, arriving.per_client), expected);
            assert!(arriving.body(client).grow_to(largest).is_ok());
            let taken = arriving.lock();
            assert_eq!((taken.all, taken.holders.len()), (0, 0), "given back");
        }
    }
}
