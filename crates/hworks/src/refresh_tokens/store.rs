use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use futures_util::future::BoxFuture;

use crate::errors::ApiError;

// SHA-256 of a refresh token. A store never sees the token itself.
pub(crate) type TokenHash = [u8; 32];

#[derive(Clone, Copy)]
pub(crate) struct Hashes {
    pub(crate) token: TokenHash,
    // Of the part of the token that all tokens of one sign-in have in common.
    pub(crate) family: TokenHash,
}

// How long tokens are valid, and the sign-in that they are of, however often it is renewed.
#[derive(Clone, Copy)]
pub(crate) struct Lifetime {
    pub(crate) token: Duration,
    pub(crate) sign_in: Option<Duration>,
}

// A record that `begin` has marked.
pub(crate) struct Begun {
    pub(crate) user_id: String,
    // How long ago its user signed in. 0.1.1 wrote no time of that.
    pub(crate) age: Option<Duration>,
}

// A record is active until `begin` marks it as redeeming, and only a redeeming record can be
// replaced. User ids are at most `MAX_USER_ID` bytes: `Tokens` refuses longer ones. Each change
// is one atomic step, so that in SQL it is one statement with a row count. Only the store says
// what time it is, and it is given lengths of time: instances that share a database go by its
// clock, never by their own.
pub(crate) trait TokenStore: Send + Sync {
    // Adds an active record that expires `lifetime` from now, leaving the user at most
    // `PER_USER`: expired ones go first, then those left redeeming, then the oldest active
    // ones. Refreshes in flight count but never go, and when `PER_USER` of the records are
    // such, writes nothing and fails with `full`.
    fn save<'a>(
        &'a self,
        new: Hashes,
        user_id: &'a str,
        lifetime: Duration,
    ) -> BoxFuture<'a, Result<(), ApiError>>;

    // Marks the record as redeeming where `hash` and `user_id` match, it is active and has not
    // expired: of two calls at once, one succeeds. Gives the user id as stored, which a
    // database may match more loosely than byte for byte.
    fn begin<'a>(
        &'a self,
        hash: TokenHash,
        user_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Begun>, ApiError>>;

    // The user id as stored, where `hash` and `user_id` match and the record has not expired,
    // whether or not it is redeeming. Changes nothing.
    fn find<'a>(
        &'a self,
        hash: TokenHash,
        user_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, ApiError>>;

    // Turns the redeeming record `old` into an active one for `new` that expires when the token
    // or the sign-in does, whichever is first, and remembers `old` as used now. False if there is
    // none, as after `revoke`.
    fn replace<'a>(
        &'a self,
        old: TokenHash,
        new: Hashes,
        lifetime: Lifetime,
    ) -> BoxFuture<'a, Result<bool, ApiError>>;

    // Deletes the user's record of the family of `used` if that token was used before, unless
    // it was the last one used and that is no longer than `GRACE` ago. A record that was never
    // replaced knows of no other token than its own. True if there was such a record.
    fn end_if_used<'a>(
        &'a self,
        used: Hashes,
        user_id: &'a str,
    ) -> BoxFuture<'a, Result<bool, ApiError>>;

    // Deletes the user's record of the sign-in that the token of `of` is or was of, unless it has
    // expired, whether or not it is redeeming. One that 0.1.0 wrote has no family, and is known by
    // its own token alone. True if there was such a record.
    fn end<'a>(&'a self, of: Hashes, user_id: &'a str) -> BoxFuture<'a, Result<bool, ApiError>>;

    // Whether the user has a record of this family that has not expired. Changes nothing.
    fn lives<'a>(
        &'a self,
        family: TokenHash,
        user_id: &'a str,
    ) -> BoxFuture<'a, Result<bool, ApiError>>;

    // Deletes the user's records, active and redeeming.
    fn revoke<'a>(&'a self, user_id: &'a str) -> BoxFuture<'a, Result<(), ApiError>>;

    // Deletes the expired records, without holding a lock for long.
    fn sweep(&self) -> BoxFuture<'_, Result<(), ApiError>>;
}

pub(crate) const PER_USER: usize = 100;

// A record that has been redeeming for no longer than this belongs to a refresh in flight.
pub(super) const IN_FLIGHT: i64 = 60_000;

// A token that comes back this soon is one its client sent twice, as two requests at once do.
// That holds only for the last one used: were it so for the older ones, who renews every few
// seconds would never be found out.
pub(super) const GRACE: i64 = 10_000;

pub(super) fn full() -> ApiError {
    ApiError::new(
        StatusCode::TOO_MANY_REQUESTS,
        "too many token refreshes are under way: try again in a minute",
    )
}

// In milliseconds, and short enough that a time plus this does not overflow.
pub(super) fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis())
        .unwrap_or(i64::MAX)
        .min(i64::MAX / 2)
}

pub(super) fn duration(millis: i64) -> Duration {
    Duration::from_millis(u64::try_from(millis).unwrap_or_default())
}

// The most expired records removed at once.
pub(super) const BATCH: usize = 1000;

// Its times are milliseconds on a clock of its own, which changes to the machine's do not move.
pub(crate) struct MemoryStore {
    held: Mutex<Held>,
    started: Instant,
}

impl Default for MemoryStore {
    fn default() -> Self {
        Self {
            held: Mutex::default(),
            started: Instant::now(),
        }
    }
}

#[derive(Default)]
struct Held {
    records: HashMap<TokenHash, Record>,
    // Each user's records, the oldest first.
    users: HashMap<String, VecDeque<TokenHash>>,
    // All records, the next to expire first.
    expiries: BTreeSet<(i64, TokenHash)>,
    // How far tests have moved the clock on.
    #[cfg(test)]
    passed: i64,
}

struct Record {
    user_id: String,
    signed_in_at: i64,
    expires_at: i64,
    redeeming_since: Option<i64>,
    family: TokenHash,
    // The token this one replaced, and when.
    previous: Option<(TokenHash, i64)>,
}

impl Held {
    fn insert(&mut self, hash: TokenHash, record: Record) {
        self.users
            .entry(record.user_id.clone())
            .or_default()
            .push_back(hash);
        self.expiries.insert((record.expires_at, hash));
        self.records.insert(hash, record);
    }

    // Leaves the user room for one more record, as `TokenStore::save` says.
    fn make_room(&mut self, user_id: &str, now: i64) -> Result<(), ApiError> {
        let Some(hashes) = self.users.get(user_id) else {
            return Ok(());
        };
        let over = (hashes.len() + 1).saturating_sub(PER_USER);
        let mut flying = 0;
        let mut evictable: Vec<(u8, i64, TokenHash)> = hashes
            .iter()
            .filter_map(|hash| {
                let record = self.records.get(hash)?;
                let rank = match record.redeeming_since {
                    Some(since) if now - since <= IN_FLIGHT => {
                        flying += 1;
                        return None;
                    }
                    _ if record.expires_at <= now => 0,
                    Some(_) => 1,
                    None => 2,
                };
                Some((rank, record.expires_at, *hash))
            })
            .collect();
        if flying >= PER_USER {
            return Err(full());
        }
        // Stable: of two alike, the older goes first.
        evictable.sort_by_key(|&(rank, expires_at, _)| (rank, expires_at));
        for (.., hash) in evictable.into_iter().take(over) {
            self.remove(&hash);
        }
        Ok(())
    }

    // The user's record of this family, unless it has expired.
    fn of_family(&self, family: &TokenHash, user_id: &str, now: i64) -> Option<TokenHash> {
        let mut hashes = self.users.get(user_id)?.iter();
        let found = hashes.find(|hash| {
            let record = self.records.get(*hash);
            record.is_some_and(|record| record.family == *family && record.expires_at > now)
        });
        found.copied()
    }

    fn remove(&mut self, hash: &TokenHash) -> Option<Record> {
        let record = self.records.remove(hash)?;
        self.expiries.remove(&(record.expires_at, *hash));
        if let Some(hashes) = self.users.get_mut(&record.user_id) {
            hashes.retain(|other| other != hash);
            if hashes.is_empty() {
                self.users.remove(&record.user_id);
            }
        }
        Some(record)
    }

    // Says how many expired records it removed, at most `BATCH`.
    fn drop_expired(&mut self, now: i64) -> usize {
        let mut dropped = 0;
        while dropped < BATCH
            && let Some(&(expires_at, hash)) = self.expiries.first()
            && expires_at <= now
        {
            self.remove(&hash);
            dropped += 1;
        }
        dropped
    }
}

impl MemoryStore {
    // The records, and the time now.
    fn held(&self) -> (MutexGuard<'_, Held>, i64) {
        let held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let now = millis(self.started.elapsed());
        #[cfg(test)]
        let now = now + held.passed;
        (held, now)
    }

    #[cfg(test)]
    pub(crate) fn hashes(&self) -> Vec<TokenHash> {
        self.held().0.records.keys().copied().collect()
    }

    // As if `time` had passed.
    #[cfg(test)]
    pub(crate) fn pass(&self, time: Duration) {
        self.held().0.passed += millis(time);
    }
}

impl TokenStore for MemoryStore {
    fn save<'a>(
        &'a self,
        new: Hashes,
        user_id: &'a str,
        lifetime: Duration,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            let (mut held, now) = self.held();
            held.drop_expired(now);
            held.make_room(user_id, now)?;
            let record = Record {
                user_id: user_id.to_owned(),
                signed_in_at: now,
                expires_at: now + millis(lifetime),
                redeeming_since: None,
                family: new.family,
                previous: None,
            };
            held.insert(new.token, record);
            Ok(())
        })
    }

    fn begin<'a>(
        &'a self,
        hash: TokenHash,
        user_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Begun>, ApiError>> {
        Box::pin(async move {
            let (mut held, now) = self.held();
            held.drop_expired(now);
            Ok(match held.records.get_mut(&hash) {
                Some(record)
                    if record.redeeming_since.is_none()
                        && record.user_id == user_id
                        && record.expires_at > now =>
                {
                    record.redeeming_since = Some(now);
                    Some(Begun {
                        user_id: record.user_id.clone(),
                        age: Some(duration(now - record.signed_in_at)),
                    })
                }
                _ => None,
            })
        })
    }

    fn find<'a>(
        &'a self,
        hash: TokenHash,
        user_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, ApiError>> {
        Box::pin(async move {
            let (mut held, now) = self.held();
            held.drop_expired(now);
            Ok(held
                .records
                .get(&hash)
                .filter(|record| record.user_id == user_id && record.expires_at > now)
                .map(|record| record.user_id.clone()))
        })
    }

    fn replace<'a>(
        &'a self,
        old: TokenHash,
        new: Hashes,
        lifetime: Lifetime,
    ) -> BoxFuture<'a, Result<bool, ApiError>> {
        Box::pin(async move {
            let (mut held, now) = self.held();
            let redeeming = |record: &Record| record.redeeming_since.is_some();
            if !held.records.get(&old).is_some_and(redeeming) {
                return Ok(false);
            }
            if let Some(record) = held.remove(&old) {
                let signed_in_at = record.signed_in_at;
                let ends = lifetime
                    .sign_in
                    .map(|sign_in| signed_in_at + millis(sign_in));
                let record = Record {
                    user_id: record.user_id,
                    signed_in_at,
                    expires_at: (now + millis(lifetime.token)).min(ends.unwrap_or(i64::MAX)),
                    redeeming_since: None,
                    family: new.family,
                    previous: Some((old, now)),
                };
                held.insert(new.token, record);
            }
            Ok(true)
        })
    }

    fn end_if_used<'a>(
        &'a self,
        used: Hashes,
        user_id: &'a str,
    ) -> BoxFuture<'a, Result<bool, ApiError>> {
        Box::pin(async move {
            let (mut held, now) = self.held();
            let long_ago = |at: i64| now - at > GRACE;
            let ended = held.users.get(user_id).into_iter().flatten().find(|hash| {
                held.records.get(*hash).is_some_and(|record| {
                    record.family == used.family
                        && if **hash == used.token {
                            record.redeeming_since.is_some_and(long_ago)
                        } else {
                            record
                                .previous
                                .is_some_and(|(hash, at)| hash != used.token || long_ago(at))
                        }
                })
            });
            let Some(ended) = ended.copied() else {
                return Ok(false);
            };
            held.remove(&ended);
            Ok(true)
        })
    }

    fn end<'a>(&'a self, of: Hashes, user_id: &'a str) -> BoxFuture<'a, Result<bool, ApiError>> {
        Box::pin(async move {
            let (mut held, now) = self.held();
            let found = held.of_family(&of.family, user_id, now);
            Ok(found.is_some_and(|hash| held.remove(&hash).is_some()))
        })
    }

    fn lives<'a>(
        &'a self,
        family: TokenHash,
        user_id: &'a str,
    ) -> BoxFuture<'a, Result<bool, ApiError>> {
        Box::pin(async move {
            let (held, now) = self.held();
            Ok(held.of_family(&family, user_id, now).is_some())
        })
    }

    fn revoke<'a>(&'a self, user_id: &'a str) -> BoxFuture<'a, Result<(), ApiError>> {
        Box::pin(async move {
            let (mut held, _) = self.held();
            for hash in held.users.remove(user_id).unwrap_or_default() {
                if let Some(record) = held.records.remove(&hash) {
                    held.expiries.remove(&(record.expires_at, hash));
                }
            }
            Ok(())
        })
    }

    // A batch for each hold of the lock, so that a large backlog does not stall requests.
    fn sweep(&self) -> BoxFuture<'_, Result<(), ApiError>> {
        Box::pin(async move {
            loop {
                let dropped = {
                    let (mut held, now) = self.held();
                    held.drop_expired(now)
                };
                if dropped < BATCH {
                    return Ok(());
                }
                tokio::task::yield_now().await;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use futures_util::FutureExt;

    use super::*;

    fn now_of<T>(step: BoxFuture<'_, Result<T, ApiError>>) -> T {
        step.now_or_never().unwrap().unwrap()
    }

    fn numbered(n: usize) -> TokenHash {
        let mut hash = [0; 32];
        hash[..8].copy_from_slice(&n.to_le_bytes());
        hash
    }

    fn alone(token: TokenHash) -> Hashes {
        Hashes {
            token,
            family: token,
        }
    }

    const HOUR: Duration = Duration::from_secs(3600);

    fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    fn lasting(token: Duration) -> Lifetime {
        Lifetime {
            token,
            sign_in: None,
        }
    }

    fn assert_empty(store: &MemoryStore) {
        let held = store.held().0;
        assert!(held.records.is_empty());
        assert!(held.users.is_empty());
        assert!(held.expiries.is_empty());
    }

    #[test]
    fn of_many_threads_beginning_at_once_one_succeeds() {
        const THREADS: usize = 8;
        let store = MemoryStore::default();
        let barrier = Barrier::new(THREADS);
        for round in 0..50 {
            now_of(store.save(alone(numbered(round)), "ann", HOUR));
            let winners: usize = std::thread::scope(|scope| {
                let threads: Vec<_> = (0..THREADS)
                    .map(|_| {
                        scope.spawn(|| {
                            barrier.wait();
                            now_of(store.begin(numbered(round), "ann")).is_some()
                        })
                    })
                    .collect();
                threads
                    .into_iter()
                    .map(|thread| usize::from(thread.join().unwrap()))
                    .sum()
            });
            assert_eq!(winners, 1, "round {round}");
            now_of(store.revoke("ann"));
        }
    }

    #[test]
    fn nothing_is_kept_for_a_record_that_expired_was_replaced_or_was_revoked() {
        let store = MemoryStore::default();
        now_of(store.save(alone([1; 32]), "ann", secs(10)));
        now_of(store.save(alone([2; 32]), "ben", secs(30)));
        now_of(store.save(alone([3; 32]), "cat", secs(30)));

        store.pass(secs(10));
        now_of(store.save(alone([4; 32]), "dan", secs(30)));
        assert!(!store.held().0.users.contains_key("ann"));
        assert_eq!(store.held().0.expiries.len(), 3);

        assert!(now_of(store.begin([2; 32], "ben")).is_some());
        assert!(now_of(store.replace(
            [2; 32],
            alone([5; 32]),
            lasting(secs(30))
        )));
        assert_eq!(store.held().0.records.len(), 3);
        assert!(!now_of(store.replace(
            [2; 32],
            alone([6; 32]),
            lasting(HOUR)
        )));
        assert!(
            !now_of(store.replace([3; 32], alone([6; 32]), lasting(HOUR))),
            "not begun"
        );

        now_of(store.revoke("cat"));
        now_of(store.revoke("ben"));
        assert_eq!(store.held().0.records.len(), 1);
        store.pass(secs(30));
        assert!(now_of(store.begin([4; 32], "dan")).is_none());
        assert_empty(&store);
    }

    #[tokio::test]
    async fn a_sweep_clears_a_backlog_of_more_than_one_batch() {
        let store = MemoryStore::default();
        for n in 0..3 * BATCH {
            let user = n.to_string();
            now_of(store.save(alone(numbered(n)), &user, HOUR));
        }
        store.pass(HOUR);
        store.sweep().await.unwrap();
        assert_empty(&store);
    }
}
