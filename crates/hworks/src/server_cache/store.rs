// Where the cache keeps what it holds: in memory unless the application brings its own store.

use std::fmt;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::body::Bytes;
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use moka::Expiry;
use tokio::time::Instant;

use crate::bus::json_fault;
use crate::errors::{ApiError, Result};
use crate::log;

const MAX_SIZE: usize = 64 * 1024 * 1024;
const MAX_ENTRY_SIZE: usize = 1024 * 1024;
// What the memory store holds beside the key and the value of an entry, roughly.
const OVERHEAD: usize = 256;
// The longest the store is waited for: a cache that does not answer is worse than none.
const ANSWER_WITHIN: Duration = Duration::from_secs(2);
const SAID_EVERY: Duration = Duration::from_secs(60);

// Bytes under keys, each for no longer than the lifetime it was set with.
pub trait CacheStore: Send + Sync + 'static {
    // `None` when there is no value under the key, or its lifetime has passed.
    fn get(&self, key: &str) -> impl Future<Output = Result<Option<Bytes>>> + Send;

    // In place of what was under the key.
    fn set(
        &self,
        key: &str,
        value: Bytes,
        ttl: Duration,
    ) -> impl Future<Output = Result<()>> + Send;

    fn remove(&self, key: &str) -> impl Future<Output = Result<()>> + Send;
}

// `CacheStore` in a form that can be boxed.
trait DynCacheStore: Send + Sync {
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<Bytes>>>;

    fn set<'a>(&'a self, key: &'a str, value: Bytes, ttl: Duration) -> BoxFuture<'a, Result<()>>;

    fn remove<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<()>>;
}

impl<S: CacheStore> DynCacheStore for S {
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<Bytes>>> {
        Box::pin(CacheStore::get(self, key))
    }

    fn set<'a>(&'a self, key: &'a str, value: Bytes, ttl: Duration) -> BoxFuture<'a, Result<()>> {
        Box::pin(CacheStore::set(self, key, value, ttl))
    }

    fn remove<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(CacheStore::remove(self, key))
    }
}

#[derive(Clone, Default)]
pub struct CacheStorage {
    // `None` is the memory store.
    store: Option<Arc<dyn DynCacheStore>>,
    max_size: Option<usize>,
    max_entry_size: Option<usize>,
}

impl fmt::Debug for CacheStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CacheStorage(..)")
    }
}

impl CacheStorage {
    pub fn memory() -> Self {
        Self::default()
    }

    pub fn custom(store: impl CacheStore) -> Self {
        Self {
            store: Some(Arc::new(store)),
            ..Self::default()
        }
    }

    // The most bytes the memory store holds, keys and values together. 64 MiB unless set.
    pub fn max_size(mut self, bytes: usize) -> Self {
        self.max_size = Some(bytes);
        self
    }

    // The most bytes of one value or answer, its key included. 1 MiB unless set.
    pub fn max_entry_size(mut self, bytes: usize) -> Self {
        self.max_entry_size = Some(bytes);
        self
    }

    pub(super) fn check(&self, problems: &mut Vec<String>) {
        if self.store.is_some() && self.max_size.is_some() {
            problems.push(
                "App::cache_storage: max_size bounds the memory store, and a custom store has its \
                 own bound: remove max_size"
                    .to_owned(),
            );
        }
        let sizes = [
            ("max_size", self.max_size),
            ("max_entry_size", self.max_entry_size),
        ];
        for (name, size) in sizes {
            if size == Some(0) {
                problems.push(format!(
                    "App::cache_storage: {name}(0) would keep nothing: give it a size in bytes"
                ));
            }
        }
    }

    // The most bytes one entry may have.
    pub(super) fn entry_limit(&self) -> usize {
        let limit = self.max_entry_size.unwrap_or(MAX_ENTRY_SIZE);
        match self.store {
            Some(_) => limit,
            None => limit.min(self.max_size.unwrap_or(MAX_SIZE)),
        }
    }

    pub(super) fn open(&self) -> Store {
        let memory = || Arc::new(Memory::new(self.max_size.unwrap_or(MAX_SIZE))) as _;
        Store {
            store: self.store.clone().unwrap_or_else(memory),
            custom: self.store.is_some(),
            failures: Said::default(),
        }
    }
}

#[derive(Clone)]
struct Kept {
    value: Bytes,
    ttl: Duration,
}

struct Lifetimes;

impl Expiry<String, Kept> for Lifetimes {
    fn expire_after_create(
        &self,
        _: &String,
        kept: &Kept,
        _: std::time::Instant,
    ) -> Option<Duration> {
        Some(kept.ttl)
    }

    // Without it, a value written over another keeps the older one's end.
    fn expire_after_update(
        &self,
        _: &String,
        kept: &Kept,
        _: std::time::Instant,
        _: Option<Duration>,
    ) -> Option<Duration> {
        Some(kept.ttl)
    }
}

pub(super) struct Memory(moka::future::Cache<String, Kept>);

impl Memory {
    pub(super) fn new(max_size: usize) -> Self {
        let cache = moka::future::Cache::builder()
            .max_capacity(max_size as u64)
            .weigher(|key: &String, kept: &Kept| {
                let bytes = key.len() + kept.value.len() + OVERHEAD;
                u32::try_from(bytes).unwrap_or(u32::MAX)
            })
            .expire_after(Lifetimes)
            .build();
        Self(cache)
    }

    // The bytes held, once what is waiting to be counted has been.
    #[cfg(test)]
    pub(super) async fn size(&self) -> u64 {
        self.0.run_pending_tasks().await;
        self.0.weighted_size()
    }

    // The bytes held now, counted or not.
    #[cfg(test)]
    pub(super) fn held(&self) -> usize {
        let entries = self.0.iter();
        entries
            .map(|(key, kept)| key.len() + kept.value.len() + OVERHEAD)
            .sum()
    }
}

impl CacheStore for Memory {
    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        Ok(self.0.get(key).await.map(|kept| kept.value))
    }

    async fn set(&self, key: &str, value: Bytes, ttl: Duration) -> Result<()> {
        self.0.insert(key.to_owned(), Kept { value, ttl }).await;
        // Left alone, the cache evicts only now and then, and holds far more than its limit.
        self.0.run_pending_tasks().await;
        Ok(())
    }

    async fn remove(&self, key: &str) -> Result<()> {
        self.0.invalidate(key).await;
        self.0.run_pending_tasks().await;
        Ok(())
    }
}

// When something was last logged, so that requests cannot fill the log.
#[derive(Default)]
pub(super) struct Said(Mutex<Option<Instant>>);

impl Said {
    pub(super) fn may_say(&self) -> bool {
        let mut last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let due = last.is_none_or(|at| at.elapsed() >= SAID_EVERY);
        if due {
            *last = Some(Instant::now());
        }
        due
    }
}

// The store as the cache calls it: each call has a time limit, and a failure is logged.
pub(super) struct Store {
    store: Arc<dyn DynCacheStore>,
    // The application's own, not the memory store.
    pub(super) custom: bool,
    failures: Said,
}

impl Store {
    pub(super) async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        self.answer("read", async { self.store.get(key).await })
            .await
    }

    pub(super) async fn set(&self, key: &str, value: Bytes, ttl: Duration) -> Result<()> {
        self.answer("write", async { self.store.set(key, value, ttl).await })
            .await
    }

    pub(super) async fn remove(&self, key: &str) -> Result<()> {
        self.answer("removal", async { self.store.remove(key).await })
            .await
    }

    async fn answer<T>(&self, call: &str, asked: impl Future<Output = Result<T>>) -> Result<T> {
        let asked = AssertUnwindSafe(asked).catch_unwind();
        let error = match tokio::time::timeout(ANSWER_WITHIN, asked).await {
            Ok(Ok(Ok(answer))) => return Ok(answer),
            Ok(Ok(Err(error))) => error,
            Ok(Err(_)) => ApiError::internal("the cache store panicked"),
            Err(_) => ApiError::internal("the cache store did not answer in time"),
        };
        if self.failures.may_say() {
            let status = error.status();
            let why = match (json_fault(&error), error.cause()) {
                (Some(fault), _) => format!("{status}: JSON {fault}"),
                (None, Some(cause)) => format!("{status}: {cause}"),
                (None, None) => status.to_string(),
            };
            log::error(&format!("the cache store failed on a {call}: {why}"));
        }
        Err(error)
    }
}
