use std::fmt;
use std::num::NonZeroUsize;
use std::sync::LazyLock;
use std::thread::available_parallelism;
use std::time::Duration;

use argon2::password_hash::{Error, PasswordHasher, PasswordVerifier, phc};
use argon2::{Algorithm, Argon2, Params, Version};
use axum::http::header::RETRY_AFTER;
use axum::http::{HeaderValue, StatusCode};
use sea_orm::DeriveValueType;
use tokio::sync::Semaphore;
use tokio::task::spawn_blocking;
use tokio::time::timeout;

use crate::errors::{ApiError, Result};
use crate::log;

// OWASP's least for Argon2id: 19 MiB, two passes, one lane.
const MEMORY_KIB: u32 = 19 * 1024;
const PASSES: u32 = 2;
const PARAMS: Params = match Params::new(MEMORY_KIB, PASSES, 1, None) {
    Ok(params) => params,
    Err(_) => panic!("Argon2 does not take these parameters"),
};

const MIN_LENGTH: usize = 8;
const MAX_LENGTH: usize = 128;

// Each hash takes 19 MiB and a core for as long as it runs.
static AT_ONCE: LazyLock<usize> = LazyLock::new(|| {
    let cores = available_parallelism().map_or(1, NonZeroUsize::get);
    cores.min(8)
});

static SLOTS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(*AT_ONCE));

// How long a request waits for its turn before it is told that the server is busy.
const WAIT: Duration = Duration::from_secs(2);

// The hash of no password that anyone can find: it is all zeros. Checking a password against it
// costs what checking one against a real hash does.
const NO_ACCOUNT: &str = "$argon2id$v=19$m=19456,t=2,p=1$YzFZiUiz9KDdpb9jy4D6Hg$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

// Not `Serialize`: a hash is never part of a response.
#[derive(Clone, PartialEq, Eq, DeriveValueType)]
pub struct PasswordHash(String);

impl PasswordHash {
    // For a hash made elsewhere, as in an import: Argon2 or bcrypt. A password is not one: see
    // `Passwords::hash`.
    pub fn from_existing(hash: impl Into<String>) -> Self {
        Self(hash.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for PasswordHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PasswordHash(..)")
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Passwords {
    wait: Duration,
}

impl Passwords {
    // A test hashes in an unoptimised build, many at once: it waits for its turn.
    pub(super) fn new(testing: bool) -> Self {
        let wait = if testing {
            Duration::from_secs(60)
        } else {
            WAIT
        };
        Self { wait }
    }

    pub async fn hash(&self, password: String) -> Result<PasswordHash> {
        check_length("password", &password)?;
        self.hash_any(password).await
    }

    // For a password that is in use already, whatever its length.
    pub(super) async fn hash_any(&self, password: String) -> Result<PasswordHash> {
        run(&SLOTS, self.wait, move || {
            let hash = Argon2::new(Algorithm::Argon2id, Version::V0x13, PARAMS)
                .hash_password(password.as_bytes())?;
            Ok(PasswordHash(hash.to_string()))
        })
        .await
    }

    // `None`, for an account that does not exist or has no password, costs what a wrong
    // password does.
    pub async fn verify(&self, password: String, hash: Option<&PasswordHash>) -> Result<bool> {
        check_max_length("password", &password)?;
        let hash = hash.cloned();
        run(&SLOTS, self.wait, move || {
            Ok(matches(password.as_bytes(), hash.as_ref()))
        })
        .await
    }
}

pub(super) fn check_length(field: &str, password: &str) -> Result<()> {
    if password.chars().count() < MIN_LENGTH {
        let why = format!("must be at least {MIN_LENGTH} characters");
        return Err(ApiError::invalid(field, why));
    }
    check_max_length(field, password)
}

pub(super) fn check_max_length(field: &str, password: &str) -> Result<()> {
    if password.chars().count() > MAX_LENGTH {
        let why = format!("must be at most {MAX_LENGTH} characters");
        return Err(ApiError::invalid(field, why));
    }
    Ok(())
}

// `$2a$`, `$2b$`, `$2x$` or `$2y$`, by the application that made it.
fn is_bcrypt(hash: &str) -> bool {
    hash.starts_with("$2")
}

// Whether `hash` was made with less than a new one is, so that a sign-in replaces it. bcrypt is
// at every cost: it needs next to no memory, and reads no more than 72 bytes of a password.
pub(super) fn weak(hash: &PasswordHash) -> bool {
    if is_bcrypt(&hash.0) {
        return true;
    }
    let Ok(read) = phc::PasswordHash::new(&hash.0) else {
        return false;
    };
    let Ok(cost) = Params::try_from(&read) else {
        return false;
    };
    let work = |memory: u32, passes: u32| u64::from(memory) * u64::from(passes);
    read.algorithm.as_str() != "argon2id"
        || read.version != Some(Version::V0x13 as u32)
        // As a whole: more memory can make up for a pass less.
        || work(cost.m_cost(), cost.t_cost()) < work(MEMORY_KIB, PASSES)
        || read
            .hash
            .is_none_or(|output| output.len() < Params::DEFAULT_OUTPUT_LEN)
}

// No "wrong" comes sooner than one check of a new hash: `NO_ACCOUNT` is checked when there is no
// hash that can be read, and after one of less cost.
fn matches(password: &[u8], hash: Option<&PasswordHash>) -> bool {
    match hash.map(|hash| (check(password, &hash.0), hash)) {
        Some((Ok(true), _)) => true,
        Some((Ok(false), hash)) => {
            if weak(hash) {
                let _ = check(password, NO_ACCOUNT);
            }
            false
        }
        unread => {
            let _ = check(password, NO_ACCOUNT);
            if let Some((Err(why), _)) = unread {
                log::error(&format!("a stored password hash cannot be read: {why}"));
            }
            false
        }
    }
}

// `Err` says why `hash` cannot be read.
fn check(password: &[u8], hash: &str) -> std::result::Result<bool, String> {
    if is_bcrypt(hash) {
        // As the application that made it did: what follows the 72nd byte does not count.
        return bcrypt::verify(password, hash).map_err(|why| why.to_string());
    }
    match Argon2::default().verify_password(password, hash) {
        Ok(()) => Ok(true),
        Err(Error::PasswordInvalid) => Ok(false),
        Err(why) => Err(why.to_string()),
    }
}

// Runs `work` off the async threads once a slot is free, and tells a caller who waited too long
// that the server is busy.
async fn run<T: Send + 'static>(
    slots: &'static Semaphore,
    wait: Duration,
    work: impl FnOnce() -> std::result::Result<T, Error> + Send + 'static,
) -> Result<T> {
    let Ok(slot) = timeout(wait, slots.acquire()).await else {
        return Err(busy());
    };
    let slot = slot?;
    let done = spawn_blocking(move || {
        // Held until the work is done, also when the caller has given up.
        let _slot = slot;
        work()
    });
    done.await?.map_err(ApiError::internal)
}

fn busy() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "the server is busy, try again",
    )
    .with_header(RETRY_AFTER, HeaderValue::from_static("1"))
}

// Keeps every password from being hashed or checked while it is held.
#[cfg(test)]
pub(super) async fn every_slot() -> tokio::sync::SemaphorePermit<'static> {
    let every = u32::try_from(*AT_ONCE).unwrap();
    SLOTS.acquire_many(every).await.unwrap()
}

#[cfg(test)]
mod tests {
    use std::marker::PhantomData;
    use std::pin::pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Instant;

    use schemars::JsonSchema;
    use serde::Serialize;
    use tokio::sync::oneshot;
    use tokio::task::yield_now;

    use super::*;

    fn passwords() -> Passwords {
        Passwords::new(true)
    }

    async fn hashed(password: &str) -> PasswordHash {
        passwords().hash(password.to_owned()).await.unwrap()
    }

    #[tokio::test]
    async fn only_the_password_of_an_account_matches_it() {
        let hash = hashed("correct horse").await;

        for (password, hash, matches) in [
            ("correct horse", Some(&hash), true),
            ("wrong horse", Some(&hash), false),
            ("correct horse", None, false),
            ("correct horse", Some(&PasswordHash(String::new())), false),
            (
                "correct horse",
                Some(&PasswordHash("$2b$12$abc".to_owned())),
                false,
            ),
        ] {
            let verified = passwords().verify(password.to_owned(), hash).await;
            assert_eq!(verified.unwrap(), matches, "{password}");
        }
    }

    // Made by libcrypt and by PHP, not by the crate that reads them here.
    #[tokio::test]
    async fn a_bcrypt_hash_of_another_application_verifies() {
        let made = "abcdefghijklmnopqrstuujydOTSfIH/d5oUHpsygqV5X9xJLQc6e";
        let mut hashes = ["2a", "2b", "2x", "2y"]
            .map(|version| ("correct horse".to_owned(), format!("${version}$04${made}")))
            .to_vec();
        for (password, hash) in [
            (
                "correct horse".to_owned(),
                "$2y$05$oj6ynSfRzLTytnQuurZ7ceeKsKalke1Mg1uZj2iImVXSjMCIo7rdG",
            ),
            (
                "pässwörd ☃".to_owned(),
                "$2y$04$abcdefghijklmnopqrstuu4SmA3hVMbWKmJVGcHRDZ6Y7bUU/SMZe",
            ),
            (
                "x".repeat(100),
                "$2b$04$abcdefghijklmnopqrstuubzadhGtS2zEF.gu0yd0opP6cVzb.e0i",
            ),
        ] {
            hashes.push((password, hash.to_owned()));
        }
        for (password, hash) in hashes {
            let hash = PasswordHash::from_existing(hash);
            assert!(weak(&hash));
            for (password, matches) in [(password, true), ("wrong horse".to_owned(), false)] {
                let verified = passwords().verify(password.clone(), Some(&hash)).await;
                assert_eq!(verified.unwrap(), matches, "{password}: {}", hash.as_str());
            }
        }
        // One that is cut short, or at a cost that bcrypt does not have, is no one's.
        for broken in [format!("$2b$04${}", &made[..40]), format!("$2b$03${made}")] {
            let broken = PasswordHash::from_existing(broken);
            let verified = passwords()
                .verify("correct horse".to_owned(), Some(&broken))
                .await;
            assert!(!verified.unwrap(), "{}", broken.as_str());
        }
    }

    #[tokio::test]
    async fn a_new_hash_is_argon2id_at_full_cost_with_a_salt_of_its_own() {
        let (first, second) = (hashed("correct horse").await, hashed("correct horse").await);
        assert!(!weak(&first));
        let first = phc::PasswordHash::new(first.as_str()).unwrap();
        let second = phc::PasswordHash::new(second.as_str()).unwrap();

        assert_ne!(first.salt, second.salt);
        assert_eq!(first.algorithm.as_str(), "argon2id");
        assert_eq!(first.version, Some(19));
        let cost = Params::try_from(&first).unwrap();
        assert!(cost.m_cost() >= 19456 && cost.t_cost() >= 2, "{cost:?}");

        // What an unknown account is checked against costs the same, and is no one's password.
        let unknown = phc::PasswordHash::new(NO_ACCOUNT).unwrap();
        assert_eq!(unknown.algorithm, first.algorithm);
        assert_eq!(unknown.version, first.version);
        assert_eq!(unknown.params.to_string(), first.params.to_string());
        let output = unknown.hash.unwrap();
        assert!(output.as_bytes().iter().all(|byte| *byte == 0));
    }

    #[test]
    fn a_hash_of_less_cost_than_a_new_one_is_weak() {
        let made = |algorithm, version, memory, passes, output| {
            let params = Params::new(memory, passes, 1, Some(output)).unwrap();
            let hash = Argon2::new(algorithm, version, params)
                .hash_password(b"correct horse")
                .unwrap();
            PasswordHash(hash.to_string())
        };
        let (id, v19) = (Algorithm::Argon2id, Version::V0x13);

        assert!(!weak(&made(id, v19, MEMORY_KIB, PASSES, 32)));
        assert!(!weak(&made(id, v19, MEMORY_KIB * 2, PASSES + 1, 64)));
        // The same work in more memory, or in more passes.
        assert!(!weak(&made(id, v19, MEMORY_KIB * 2, PASSES - 1, 32)));
        assert!(!weak(&made(id, v19, MEMORY_KIB / 2, PASSES * 2, 32)));
        // 2 GiB and one pass, which is not made here: far more work than a new hash takes.
        let large = NO_ACCOUNT.replace("m=19456,t=2", "m=2097152,t=1");
        assert!(!weak(&PasswordHash::from_existing(large)));
        for less in [
            made(Algorithm::Argon2i, v19, MEMORY_KIB, PASSES, 32),
            made(Algorithm::Argon2d, v19, MEMORY_KIB, PASSES, 32),
            made(id, Version::V0x10, MEMORY_KIB, PASSES, 32),
            made(id, v19, MEMORY_KIB - 1, PASSES, 32),
            made(id, v19, MEMORY_KIB, PASSES - 1, 32),
            made(id, v19, MEMORY_KIB, PASSES, 31),
        ] {
            assert!(weak(&less), "{}", less.as_str());
        }
    }

    #[tokio::test]
    async fn a_password_has_8_to_128_characters() {
        for (password, taken) in [
            ("1234567".to_owned(), false),
            ("12345678".to_owned(), true),
            ("ä".repeat(128), true),
            ("x".repeat(129), false),
        ] {
            let hashed = passwords().hash(password.clone()).await;
            match hashed {
                Ok(_) => assert!(taken, "{password}"),
                Err(error) => {
                    assert!(!taken, "{password}: {error:?}");
                    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
                    assert!(error.errors().get("password").is_some());
                }
            }
        }
        // A password that may be older than the rule is checked all the same, unless too long.
        let short = passwords().verify("1".to_owned(), None).await;
        assert!(!short.unwrap());
        let long = passwords().verify("x".repeat(129), None).await;
        assert_eq!(long.unwrap_err().status(), StatusCode::BAD_REQUEST);
    }

    // Says whether `T` has a `Serialize` and a `JsonSchema` impl: the inherent methods win
    // over the trait's where their bounds hold.
    struct Probe<T>(PhantomData<T>);

    trait Without {
        fn serialized(&self) -> bool {
            false
        }

        fn described(&self) -> bool {
            false
        }

        fn made_of_any_text(&self) -> bool {
            false
        }
    }

    impl<T> Without for Probe<T> {}

    impl<T: From<String>> Probe<T> {
        fn made_of_any_text(&self) -> bool {
            true
        }
    }

    impl<T: Serialize> Probe<T> {
        fn serialized(&self) -> bool {
            true
        }
    }

    impl<T: JsonSchema> Probe<T> {
        fn described(&self) -> bool {
            true
        }
    }

    #[test]
    fn a_hash_shows_in_no_debug_text_and_cannot_be_part_of_a_response() {
        let hash = PasswordHash("$argon2id$secret".to_owned());

        assert_eq!(format!("{hash:?}"), "PasswordHash(..)");
        assert_eq!(format!("{:?}", Some(hash)), "Some(PasswordHash(..))");
        let probe = Probe::<PasswordHash>(PhantomData);
        assert!(!probe.serialized() && !probe.described());
        let control = Probe::<String>(PhantomData);
        assert!(control.serialized() && control.described());
    }

    #[test]
    fn a_text_becomes_a_hash_only_by_name() {
        assert!(!Probe::<PasswordHash>(PhantomData).made_of_any_text());
        assert!(Probe::<String>(PhantomData).made_of_any_text());
        let imported = PasswordHash::from_existing("$argon2id$elsewhere");
        assert_eq!(imported.as_str(), "$argon2id$elsewhere");
    }

    // Holds every slot and sees that `work` stands in line for one.
    async fn waits_for_a_slot<T>(work: impl Future<Output = Result<T>>) {
        let mut all = every_slot().await;
        assert!(SLOTS.try_acquire().is_err(), "more slots than `AT_ONCE`");
        let mut work = pin!(work);
        // Polled once, it is in line: a slot that is freed now goes to it.
        tokio::select! {
            biased;
            _ = &mut work => panic!("done without a slot"),
            () = std::future::ready(()) => {}
        }
        drop(all.split(1));
        assert!(SLOTS.try_acquire().is_err(), "it did not wait for a slot");
        drop(all);
        work.await.unwrap();
    }

    #[tokio::test]
    async fn no_password_is_hashed_or_checked_without_a_slot() {
        assert!(*AT_ONCE <= 8);
        let hash = hashed("correct horse").await;

        waits_for_a_slot(passwords().hash("correct horse".to_owned())).await;
        waits_for_a_slot(passwords().verify("correct horse".to_owned(), Some(&hash))).await;
        waits_for_a_slot(passwords().verify("correct horse".to_owned(), None)).await;
        let bcrypt = "$2b$04$abcdefghijklmnopqrstuujydOTSfIH/d5oUHpsygqV5X9xJLQc6e";
        let bcrypt = PasswordHash::from_existing(bcrypt);
        waits_for_a_slot(passwords().verify("correct horse".to_owned(), Some(&bcrypt))).await;
    }

    // The test's runtime has one thread: work on it would let nothing else run meanwhile.
    async fn leaves_the_thread_free<T>(work: impl Future<Output = Result<T>>) {
        let mut work = pin!(work);
        let mut turns = 0;
        loop {
            tokio::select! {
                biased;
                done = &mut work => break done.map(drop).unwrap(),
                () = yield_now() => turns += 1,
            }
        }
        assert!(turns > 10, "{turns}");
    }

    #[tokio::test]
    async fn hashing_and_checking_stay_off_the_async_threads() {
        leaves_the_thread_free(passwords().hash("correct horse".to_owned())).await;
        leaves_the_thread_free(passwords().verify("correct horse".to_owned(), None)).await;
    }

    #[tokio::test]
    async fn a_slot_is_held_until_the_work_is_done_and_the_next_caller_hears_busy() {
        static ONE: Semaphore = Semaphore::const_new(1);
        let (started, running) = oneshot::channel();
        let (finish, finished) = mpsc::channel::<()>();
        let first = tokio::spawn(run(&ONE, WAIT, move || {
            let _ = started.send(());
            // Bounded, so that work done on this thread fails the test instead of hanging it.
            let _ = finished.recv_timeout(Duration::from_secs(15));
            Ok(())
        }));
        running.await.unwrap();
        // The caller gives up, as when a connection closes: the work goes on.
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        assert_eq!(ONE.available_permits(), 0);

        static COMPUTED: AtomicBool = AtomicBool::new(false);
        let asked = Instant::now();
        let second = run(&ONE, Passwords::new(false).wait, || {
            COMPUTED.store(true, Ordering::SeqCst);
            Ok(())
        });
        let second = timeout(Duration::from_secs(10), second).await;
        let refused = second.expect("it waited for good").unwrap_err();

        let waited = asked.elapsed();
        assert!((2..5).contains(&waited.as_secs()), "{waited:?}");
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(refused.headers()[RETRY_AFTER], "1");
        assert!(refused.detail().unwrap().contains("busy"));
        assert!(!COMPUTED.load(Ordering::SeqCst));
        drop(finish);
    }
}
