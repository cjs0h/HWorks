// What the server keeps: values through the `Cache` service, and whole responses of the
// endpoints that ask for it.

mod flight;
mod output;
mod store;
#[cfg(test)]
mod tests;

use std::any::{TypeId, type_name};
use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::app::{App, Model, Phase};
use crate::bus::json_fault_in;
use crate::errors::{ApiError, BoxError, Result};
use crate::log;
use crate::services::walk::short_name;

use flight::{Flights, Turn, received};
pub use output::OutputCache;
pub(crate) use output::{stores, vary_by_headers};
pub use store::{CacheStorage, CacheStore};
use store::{Said, Store};

// 10 years: a longer lifetime is as good as none.
const LONGEST: Duration = Duration::from_secs(10 * 365 * 24 * 60 * 60);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

tokio::task_local! {
    // The keys whose `load` this task is inside, by `Seat::id`.
    static LOADING: Vec<usize>;
}

// Keys given to `Cache`, stored responses and tag versions never meet.
const VALUE: &str = "value:";
const RESPONSE: &str = "response:";
const TAG: &str = "tag:";

type Version = [u8; 16];

#[derive(Clone)]
pub struct Cache {
    core: Arc<Core>,
    // What `set` and `get_or_set` tag a value with.
    tags: Arc<[String]>,
}

struct Core {
    store: Store,
    entry_limit: usize,
    flights: Arc<Flights>,
    too_large: Said,
    unreadable: Said,
    // The `shared()` endpoints already reported for asking who calls.
    reported: Mutex<HashSet<TypeId>>,
}

impl fmt::Debug for Cache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Cache")
    }
}

impl Cache {
    fn new(storage: &CacheStorage) -> Self {
        let core = Core {
            store: storage.open(),
            entry_limit: storage.entry_limit(),
            flights: Arc::default(),
            too_large: Said::default(),
            unreadable: Said::default(),
            reported: Mutex::default(),
        };
        Self {
            core: Arc::new(core),
            tags: Arc::default(),
        }
    }

    pub async fn get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let json = self.found(&value_key(key)).await.ok().flatten();
        Ok(json.and_then(|json| self.parsed(&json)))
    }

    pub async fn set<T>(&self, key: &str, value: &T, ttl: Duration) -> Result<()>
    where
        T: Serialize + ?Sized,
    {
        let json = to_json(value)?;
        let stamp = self.stamp(&self.tags, ttl).await;
        let seat = self.core.flights.sit(&value_key(key));
        seat.supersede();
        let writing = seat.writing().await;
        let kept = match (&writing, stamp) {
            (None, _) => Err(held_up()),
            (Some(_), Some(stamp)) => self.write(seat.key(), &stamp, &json, ttl).await,
            // Without the versions of its tags it cannot be kept, and what was there is older.
            (Some(_), None) => self.core.store.remove(seat.key()).await,
        };
        // One who began to compute while the older value was still there may have read it.
        seat.supersede();
        kept
    }

    // One caller runs `load` for a missing key while the others wait for its value.
    pub async fn get_or_set<T, F, Fut>(&self, key: &str, ttl: Duration, load: F) -> Result<T>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let key = value_key(key);
        let first = self.found(&key).await;
        if let Ok(Some(json)) = &first
            && let Some(value) = self.parsed(json)
        {
            return Ok(value);
        }
        // A store that did not answer is not asked again in this call.
        let answers = first.is_ok();
        // Read before `load` runs: a value made from data older than an eviction is then not
        // found after it. Without the versions nothing is kept.
        let stamp = match !answers && !self.tags.is_empty() {
            true => None,
            false => self.stamp(&self.tags, ttl).await,
        };
        let Some(stamp) = stamp else {
            return load().await;
        };
        let seat = self.core.flights.sit(&key);
        let written = seat.written();
        let lead = match seat.turn(&stamp) {
            Turn::Lead(lead) => {
                // Another may have stored it since it was looked for.
                if answers
                    && let Ok(Some(json)) = self.found(&key).await
                    && let Some(value) = self.parsed(&json)
                {
                    lead.publish(json);
                    return Ok(value);
                }
                Some(lead)
            }
            Turn::Wait(done) => {
                let id = seat.id();
                if LOADING.try_with(|keys| keys.contains(&id)).unwrap_or(false) {
                    return Err(waits_for_itself());
                }
                if let Some(json) = received(done).await
                    && let Some(value) = self.parsed(&json)
                {
                    return Ok(value);
                }
                None
            }
        };
        let mut keys = LOADING.try_with(Clone::clone).unwrap_or_default();
        keys.push(seat.id());
        let value = LOADING.scope(keys, load()).await?;
        let json = to_json(&value)?;
        if let Some(lead) = &lead {
            lead.publish(json.clone());
        }
        // A `set` or `remove` while `load` ran is newer than what it gave.
        if answers
            && let Some(_writing) = seat.writing().await
            && seat.written() == written
        {
            // The value is the caller's either way, and a failure of the store is logged there.
            let _ = self.write(&key, &stamp, &json, ttl).await;
        }
        Ok(value)
    }

    pub async fn remove(&self, key: &str) -> Result<()> {
        let seat = self.core.flights.sit(&value_key(key));
        seat.supersede();
        let writing = seat.writing().await;
        let removed = match &writing {
            Some(_) => self.core.store.remove(seat.key()).await,
            None => Err(held_up()),
        };
        // One who began to compute while the value was still there may have read it.
        seat.supersede();
        removed
    }

    // Everything tagged with it, values and responses, is made again when it is next wanted.
    pub async fn evict_tag(&self, tag: &str) -> Result<()> {
        let version = Bytes::copy_from_slice(&new_version()?);
        let key = format!("{TAG}{tag}");
        let life = self.version_life(Duration::ZERO);
        self.core.store.set(&key, version, life).await
    }

    // The handle whose `set` and `get_or_set` tag the value, for `evict_tag` to drop it.
    pub fn tagged<S: Into<String>>(&self, tags: impl IntoIterator<Item = S>) -> Self {
        let mut all = self.tags.to_vec();
        all.extend(tags.into_iter().map(Into::into));
        all.sort_unstable();
        all.dedup();
        Self {
            core: self.core.clone(),
            tags: all.into(),
        }
    }

    // The tags with their versions of now. It goes in front of a value and into the key of a
    // response. `None` when the store cannot give the versions: nothing is cached then. `ttl` is
    // how long what it goes with lives.
    async fn stamp(&self, tags: &[String], ttl: Duration) -> Option<Bytes> {
        let mut stamp = u32::try_from(tags.len()).ok()?.to_be_bytes().to_vec();
        for tag in tags {
            let version = self.version(tag, ttl).await?;
            stamp.extend(u32::try_from(tag.len()).ok()?.to_be_bytes());
            stamp.extend(tag.as_bytes());
            stamp.extend(version);
        }
        Some(stamp.into())
    }

    // Made anew when the store has none, so that a lost version can only cause a miss.
    async fn version(&self, tag: &str, ttl: Duration) -> Option<Version> {
        let key = format!("{TAG}{tag}");
        if let Some(version) = as_version(self.core.store.get(&key).await.ok()?) {
            return Some(version);
        }
        // One caller makes it, so that all get the same one.
        let seat = self.core.flights.sit(&key);
        let lead = match seat.turn(&Bytes::new()) {
            Turn::Lead(lead) => lead,
            Turn::Wait(done) => return as_version(received(done).await),
        };
        // Another may have made it since it was looked for.
        let version = match as_version(self.core.store.get(&key).await.ok()?) {
            Some(version) => version,
            None => {
                let version = new_version().ok()?;
                let stored = Bytes::copy_from_slice(&version);
                let life = self.version_life(ttl);
                self.core.store.set(&key, stored, life).await.ok()?;
                version
            }
        };
        lead.publish(Bytes::copy_from_slice(&version));
        Some(version)
    }

    // The JSON of a value, unless one of its tags has been evicted since it was stored. `Err`
    // when the store did not answer.
    async fn found(&self, key: &str) -> Result<Option<Bytes>> {
        let Some(stored) = self.core.store.get(key).await? else {
            return Ok(None);
        };
        let Some((tags, json)) = open(&stored) else {
            return Ok(None);
        };
        for (tag, version) in tags {
            let current = self.core.store.get(&format!("{TAG}{tag}")).await?;
            if as_version(current) != Some(*version) {
                return Ok(None);
            }
        }
        Ok(Some(stored.slice_ref(json)))
    }

    // `None` for a value that was stored as another type.
    fn parsed<T: DeserializeOwned>(&self, json: &[u8]) -> Option<T> {
        serde_json::from_slice(json)
            .inspect_err(|error| {
                if self.core.unreadable.may_say() {
                    let name = short_name(type_name::<T>());
                    let fault = json_fault_in(error).unwrap_or_default();
                    log::warn(&format!(
                        "a cached value cannot be read as `{name}`: JSON {fault}"
                    ));
                }
            })
            .ok()
    }

    // How long a tag's version lives. Clients may pick tags, so the application's own store is
    // not filled with their versions for good. The memory store is bounded, and there a version
    // lives as long as any entry may.
    fn version_life(&self, ttl: Duration) -> Duration {
        match self.core.store.custom {
            true => ttl.clamp(DAY, LONGEST),
            false => LONGEST,
        }
    }

    // Under the key's `writing`. `Ok`: the value is kept, or else the older one is gone.
    // `Err`: the older one may still be there.
    async fn write(&self, key: &str, stamp: &[u8], json: &[u8], ttl: Duration) -> Result<()> {
        let stored = Bytes::from([stamp, json].concat());
        let fits = self.fits(key, &stored);
        if !fits && self.core.too_large.may_say() {
            log::warn(&format!(
                "a value of {} bytes was not cached: it is over CacheStorage::max_entry_size",
                stored.len()
            ));
        }
        let store = &self.core.store;
        if fits && !ttl.is_zero() && store.set(key, stored, ttl.min(LONGEST)).await.is_ok() {
            return Ok(());
        }
        // A value that is not kept takes the older one with it.
        store.remove(key).await
    }

    fn fits(&self, key: &str, stored: &[u8]) -> bool {
        key.len() + stored.len() <= self.core.entry_limit
    }
}

fn value_key(key: &str) -> String {
    format!("{VALUE}{key}")
}

// Without the key, which may be a secret.
fn waits_for_itself() -> ApiError {
    ApiError::internal(
        "a `load` of `Cache::get_or_set` asks for the key it is loading, itself or through the \
         `load` of another key, and would wait for itself",
    )
}

fn held_up() -> ApiError {
    ApiError::internal(
        "gave up writing a cache key: another write of it did not end within 30 seconds",
    )
}

fn new_version() -> Result<Version> {
    let mut version = Version::default();
    aws_lc_rs::rand::fill(&mut version).map_err(ApiError::internal)?;
    Ok(version)
}

fn as_version(stored: Option<Bytes>) -> Option<Version> {
    stored?.as_ref().try_into().ok()
}

fn to_json<T: Serialize + ?Sized>(value: &T) -> Result<Bytes> {
    let json = serde_json::to_vec(value).map_err(|error| {
        let fault = json_fault_in(&error).unwrap_or_default();
        ApiError::internal(format!(
            "a value cannot be cached, as it cannot be written as JSON: {fault}"
        ))
    })?;
    Ok(json.into())
}

// Each tag in front of a stored value, with its version of then.
type Tags<'a> = Vec<(&'a str, &'a Version)>;

// The tags and the JSON after them.
fn open(stored: &[u8]) -> Option<(Tags<'_>, &[u8])> {
    let (count, mut rest) = stored.split_first_chunk()?;
    let mut tags = Vec::new();
    for _ in 0..u32::from_be_bytes(*count) {
        let (length, after) = rest.split_first_chunk()?;
        let (tag, after) = after.split_at_checked(u32::from_be_bytes(*length) as usize)?;
        let (version, after) = after.split_first_chunk()?;
        tags.push((std::str::from_utf8(tag).ok()?, version));
        rest = after;
    }
    Some((tags, rest))
}

impl App {
    /// Where stored answers and the values of [`Cache`] are kept. Unless this gives a
    /// [`CacheStore`] shared by the instances, each has a cache of its own in memory, and `remove`
    /// and `evict_tag` reach that one only.
    pub fn cache_storage(mut self, storage: CacheStorage) -> Self {
        self.extensions_mut().insert(storage);
        self
    }
}

fn check(model: &Model, problems: &mut Vec<String>) {
    if let Some(storage) = model.extensions().get::<CacheStorage>() {
        storage.check(problems);
    }
    output::check(model, problems);
}

pub(crate) fn install(app: App) -> App {
    app.around(output::StoredResponses).check(check).provide(
        Phase::BeforeServices,
        |startup| async move {
            let storage = startup.model().extensions().get::<CacheStorage>();
            Ok::<_, BoxError>(Cache::new(&storage.cloned().unwrap_or_default()))
        },
    )
}
