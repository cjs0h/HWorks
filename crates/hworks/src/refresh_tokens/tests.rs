use std::time::Instant;

use futures_util::future::BoxFuture;

use super::store::{Begun, PER_USER};
use super::*;
use crate::StartOptions;
use crate::testing::TestApp;

const SECRET: &str = "a-test-secret-that-is-long-enough-for-hs256";

fn app(refresh: Duration) -> App {
    let settings = RefreshTokens::new()
        .access_valid_for(Duration::from_secs(60))
        .refresh_valid_for(refresh);
    App::new()
        .without_discovery()
        .jwt(Jwt::hs256(SECRET))
        .refresh_tokens(settings)
}

#[tokio::test]
async fn a_token_is_32_random_bytes_and_only_its_sha_256_is_stored() {
    // The published SHA-256 of "abc".
    let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let hex: String = hash("abc").iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(hex, abc);

    let app = TestApp::new(app(Duration::from_secs(60))).await;
    let tokens = app.services().get::<Tokens>().unwrap();
    let memory = app.services().get::<Arc<MemoryStore>>().unwrap();

    let mut issued = Vec::new();
    for n in 0..64 {
        let user = Principal::new(n);
        let token = tokens.issue(&user).await.unwrap().refresh_token;
        assert!(memory.hashes().contains(&hash(&token)));
        let bytes: Vec<u8> = (0..token.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&token[at..at + 2], 16).unwrap())
            .collect();
        assert_eq!(bytes.len(), 32);
        assert!(!issued.contains(&bytes));
        issued.push(bytes);
    }
    // Every one of the 32 bytes is random: 64 random bytes repeat only a few times.
    for at in 0..32 {
        let mut seen: Vec<u8> = issued.iter().map(|bytes| bytes[at]).collect();
        seen.sort_unstable();
        seen.dedup();
        assert!(seen.len() > 32, "byte {at} took {} values", seen.len());
    }
}

// As a database whose text comparison ignores case would.
struct IgnoresCase(MemoryStore);

impl TokenStore for IgnoresCase {
    fn save<'a>(
        &'a self,
        new: Hashes,
        user_id: &'a str,
        lifetime: Duration,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        self.0.save(new, user_id, lifetime)
    }

    fn begin<'a>(
        &'a self,
        hash: TokenHash,
        user_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Begun>, ApiError>> {
        Box::pin(async move { self.0.begin(hash, &user_id.to_lowercase()).await })
    }

    fn find<'a>(
        &'a self,
        hash: TokenHash,
        user_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, ApiError>> {
        Box::pin(async move { self.0.find(hash, &user_id.to_lowercase()).await })
    }

    fn replace<'a>(
        &'a self,
        old: TokenHash,
        new: Hashes,
        lifetime: Lifetime,
    ) -> BoxFuture<'a, Result<bool, ApiError>> {
        self.0.replace(old, new, lifetime)
    }

    fn end_if_used<'a>(
        &'a self,
        used: Hashes,
        user_id: &'a str,
    ) -> BoxFuture<'a, Result<bool, ApiError>> {
        Box::pin(async move { self.0.end_if_used(used, &user_id.to_lowercase()).await })
    }

    fn end<'a>(&'a self, of: Hashes, user_id: &'a str) -> BoxFuture<'a, Result<bool, ApiError>> {
        Box::pin(async move { self.0.end(of, &user_id.to_lowercase()).await })
    }

    fn lives<'a>(
        &'a self,
        family: TokenHash,
        user_id: &'a str,
    ) -> BoxFuture<'a, Result<bool, ApiError>> {
        Box::pin(async move { self.0.lives(family, &user_id.to_lowercase()).await })
    }

    fn revoke<'a>(&'a self, user_id: &'a str) -> BoxFuture<'a, Result<(), ApiError>> {
        self.0.revoke(user_id)
    }

    fn sweep(&self) -> BoxFuture<'_, Result<(), ApiError>> {
        self.0.sweep()
    }
}

#[tokio::test]
async fn a_renewal_names_the_user_as_stored() {
    let tokens = Tokens {
        jwt: Jwt::hs256(SECRET),
        store: Arc::new(IgnoresCase(MemoryStore::default())),
        access: Duration::from_secs(60),
        refresh: lasting(secs(60)),
        at_once: false,
    };
    let pair = tokens.issue(&Principal::new("ann")).await.unwrap();
    let request = TokenRequest {
        user_id: "ANN".into(),
        refresh_token: pair.refresh_token,
    };
    let renewal = tokens.redeem(&request).await.unwrap();
    assert_eq!(renewal.user_id(), "ann");
    // Signing out too ends the records of the user as stored.
    assert!(tokens.sign_out(&request).await.unwrap());
    assert!(renewal.issue(&Principal::new("ann")).await.is_err());
}

#[tokio::test]
async fn expired_records_go_away_with_no_request_to_clear_them() {
    let running = app(Duration::from_secs(1))
        .assemble()
        .start(StartOptions::default())
        .await
        .unwrap();
    let tokens = running.services().get::<Tokens>().unwrap();
    let memory = running.services().get::<Arc<MemoryStore>>().unwrap();
    let _ = tokens.issue(&Principal::new("ann")).await.unwrap();
    assert_eq!(memory.hashes().len(), 1);

    let started = Instant::now();
    while !memory.hashes().is_empty() {
        assert!(started.elapsed() < Duration::from_secs(10), "not swept");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    running.shutdown().await;
}

// The harness is also loaded by the database layer's own tests.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
#[allow(clippy::duplicate_mod)]
#[path = "../../tests/databases/mod.rs"]
mod databases;

#[cfg(all(
    target_os = "linux",
    any(feature = "sqlite", feature = "postgres", feature = "mysql")
))]
#[allow(clippy::duplicate_mod)]
#[path = "../../tests/preload/mod.rs"]
mod preload;

const HOUR: Duration = Duration::from_secs(3600);

fn secs(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

// Of tokens whose sign-in may be renewed for good.
fn lasting(token: Duration) -> Lifetime {
    Lifetime {
        token,
        sign_in: None,
    }
}

// A store whose records can be made older, as if the time had passed.
trait Aging: TokenStore {
    async fn age(&self, time: Duration);
}

impl Aging for MemoryStore {
    async fn age(&self, time: Duration) {
        self.pass(time);
    }
}

fn numbered(n: usize) -> TokenHash {
    let mut hash = [0; 32];
    hash[..8].copy_from_slice(&n.to_le_bytes());
    hash
}

fn of_family(n: usize, family: usize) -> Hashes {
    Hashes {
        token: numbered(n),
        family: numbered(family),
    }
}

// The first token of a sign-in, whose family goes by its number.
async fn save(store: &dyn TokenStore, user: &str, n: usize, lifetime: Duration) {
    store.save(of_family(n, n), user, lifetime).await.unwrap();
}

async fn begin(store: &dyn TokenStore, user: &str, n: usize) -> bool {
    let begun = store.begin(numbered(n), user).await.unwrap();
    begun.is_some()
}

async fn replace(store: &dyn TokenStore, old: usize, new: usize) -> bool {
    store
        .replace(numbered(old), of_family(new, old), lasting(HOUR))
        .await
        .unwrap()
}

// A user at the cap, one of the records a refresh in flight, logs in once more: one goes.
// The seconds on either side of the minute are spelled out, to pin its length.
async fn evicts(store: &impl Aging, user: &str, base: usize, expired: bool, old: bool) {
    let [dead, left, flying, new] = [base, base + 1, base + 2, base + 3];
    let actives: Vec<usize> = (base + 10..base + 10 + PER_USER)
        .take(PER_USER - 1 - usize::from(expired) - usize::from(old))
        .collect();
    if expired {
        save(store, user, dead, Duration::ZERO).await;
    }
    for (at, &n) in actives.iter().enumerate() {
        save(store, user, n, HOUR + secs(at as u64)).await;
    }
    if old {
        // It expires after every active one, so only being left redeeming puts it first.
        save(store, user, left, 2 * HOUR).await;
        assert!(begin(store, user, left).await);
    }
    store.age(secs(4)).await;
    save(store, user, flying, HOUR).await;
    assert!(begin(store, user, flying).await);
    store.age(secs(58)).await;

    save(store, user, new, HOUR).await;

    assert!(replace(store, flying, base + 4).await, "in flight");
    assert!(begin(store, user, new).await, "the new one");
    if old {
        assert_eq!(
            replace(store, left, base + 5).await,
            expired,
            "expired goes first, then left redeeming"
        );
    }
    assert_eq!(
        begin(store, user, actives[0]).await,
        expired || old,
        "the oldest active"
    );
    for &n in &actives[1..] {
        assert!(begin(store, user, n).await, "{n}");
    }
}

// Refreshes in flight are never evicted, so a user with `PER_USER` of them gets no more.
async fn refuses_over_flights(store: &impl Aging) {
    for n in 4000..4000 + PER_USER {
        save(store, "dot", n, HOUR).await;
    }
    for n in 4001..4000 + PER_USER {
        assert!(begin(store, "dot", n).await);
    }
    // One of them active: it makes way.
    save(store, "dot", 4500, HOUR).await;
    assert!(!begin(store, "dot", 4000).await, "evicted");
    assert!(begin(store, "dot", 4500).await);

    store.age(secs(50)).await;
    let refused = store
        .save(of_family(4501, 4501), "dot", HOUR)
        .await
        .unwrap_err();
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(!begin(store, "dot", 4501).await, "not written");
    assert!(replace(store, 4001, 4502).await, "still there");
    assert!(begin(store, "dot", 4502).await);
    save(store, "fay", 4600, HOUR).await;

    // A minute on they count as left redeeming.
    store.age(secs(11)).await;
    save(store, "dot", 4503, HOUR).await;
    assert!(begin(store, "dot", 4503).await);
}

// A record is good for its lifetime, from when it was written or last replaced, and no sweep
// takes it before that.
async fn keeps_records_for_their_lifetime(store: &impl Aging) {
    let almost = HOUR - secs(5);
    save(store, "gus", 5000, HOUR).await;
    save(store, "gus", 5001, HOUR).await;
    store.age(almost).await;
    store.sweep().await.unwrap();
    assert!(begin(store, "gus", 5000).await);
    assert!(replace(store, 5000, 5002).await);
    store.age(secs(5)).await;
    assert!(!begin(store, "gus", 5001).await, "expired");
    store.age(almost - secs(5)).await;
    store.sweep().await.unwrap();
    assert!(begin(store, "gus", 5002).await, "a lifetime of its own");

    save(store, "gus", 5003, Duration::MAX).await;
    assert!(begin(store, "gus", 5003).await, "the longest lifetime");
}

async fn find(store: &dyn TokenStore, user: &str, n: usize) -> Option<String> {
    store.find(numbered(n), user).await.unwrap()
}

// A record is found until it expires or is replaced, redeeming or not.
async fn finds_live_records(store: &impl Aging) {
    let hal = Some("hal".to_owned());
    save(store, "hal", 6000, HOUR).await;
    assert_eq!(find(store, "hal", 6000).await, hal);
    for other in ["ann", "HAL", "hal "] {
        assert_eq!(find(store, other, 6000).await, None, "{other}");
    }
    assert!(begin(store, "hal", 6000).await, "finding changes nothing");
    assert_eq!(find(store, "hal", 6000).await, hal, "redeeming");
    assert!(replace(store, 6000, 6001).await);
    assert_eq!(find(store, "hal", 6000).await, None, "replaced");
    assert_eq!(find(store, "hal", 6001).await, hal);
    store.age(HOUR).await;
    assert_eq!(find(store, "hal", 6001).await, None, "expired");
}

// The seconds on either side of the ten are spelled out, to pin their number.
async fn ends_a_sign_in_whose_used_token_comes_back(store: &impl Aging) {
    let comes_back = async |n: usize, family: usize| {
        let ended = store.end_if_used(of_family(n, family), "ivy").await;
        ended.unwrap()
    };
    let renew = async |old: usize, new: usize, family: usize| {
        assert!(begin(store, "ivy", old).await);
        let new = of_family(new, family);
        let replaced = store.replace(numbered(old), new, lasting(HOUR)).await;
        assert!(replaced.unwrap());
    };
    save(store, "ivy", 7900, HOUR).await;

    // The last one used, which has the ten seconds from when it was replaced.
    save(store, "ivy", 7000, HOUR).await;
    assert!(!comes_back(7000, 7000).await, "not used yet");
    assert!(!comes_back(7999, 7000).await, "never issued");
    store.age(secs(11)).await;
    renew(7000, 7001, 7000).await;
    store.age(secs(8)).await;
    assert!(!comes_back(7000, 7000).await, "used a moment ago");
    store.age(secs(3)).await;
    assert!(!comes_back(7001, 7000).await, "not used yet");
    assert!(comes_back(7000, 7000).await);
    assert!(!begin(store, "ivy", 7001).await, "ended");
    assert!(!comes_back(7000, 7000).await, "already ended");

    // One that is being redeemed.
    save(store, "ivy", 7100, HOUR).await;
    assert!(begin(store, "ivy", 7100).await);
    store.age(secs(8)).await;
    assert!(!comes_back(7100, 7100).await, "used a moment ago");
    store.age(secs(3)).await;
    assert!(comes_back(7100, 7100).await);
    assert!(!replace(store, 7100, 7101).await, "ended");

    // An older one, which has no such time.
    save(store, "ivy", 7200, HOUR).await;
    renew(7200, 7201, 7200).await;
    renew(7201, 7202, 7200).await;
    let as_another = store.end_if_used(of_family(7200, 7200), "IVY").await;
    assert!(!as_another.unwrap());
    assert!(!comes_back(7201, 7200).await, "used a moment ago");
    assert!(comes_back(7200, 7200).await);
    assert!(!begin(store, "ivy", 7202).await, "ended");

    assert!(begin(store, "ivy", 7900).await, "another sign-in");
}

// Renewed every half an hour, with tokens that last an hour, for two hours in all.
async fn ends_a_sign_in_on_time(store: &impl Aging) {
    let half = HOUR / 2;
    let two_hours = Lifetime {
        token: HOUR,
        sign_in: Some(2 * HOUR),
    };
    let renew = async |old: usize, lifetime: Lifetime| {
        let begun = store.begin(numbered(old), "jan").await.unwrap().unwrap();
        let new = of_family(old + 1, old / 100 * 100);
        let replaced = store.replace(numbered(old), new, lifetime).await;
        assert!(replaced.unwrap());
        begun.age.unwrap()
    };
    save(store, "jan", 8000, HOUR).await;
    for renewed in 0..3 {
        store.age(half).await;
        let age = renew(8000 + renewed, two_hours).await;
        let expected = half * (renewed as u32 + 1);
        assert!(age >= expected && age < expected + secs(60), "{age:?}");
    }
    // An hour and a half in: the token would last longer than the sign-in.
    store.age(half - secs(60)).await;
    assert!(find(store, "jan", 8003).await.is_some());
    store.age(secs(60)).await;
    assert!(!begin(store, "jan", 8003).await, "the sign-in is over");

    // A setting that is shorter than the sign-in has lasted ends it at once.
    save(store, "jan", 8100, HOUR).await;
    store.age(half).await;
    let shorter = Lifetime {
        token: secs(60),
        sign_in: Some(secs(60)),
    };
    renew(8100, shorter).await;
    assert_eq!(find(store, "jan", 8101).await, None);

    save(store, "jan", 8200, HOUR).await;
    let longest = Lifetime {
        token: Duration::MAX,
        sign_in: Some(Duration::MAX),
    };
    renew(8200, longest).await;
    assert!(begin(store, "jan", 8201).await, "the longest lifetimes");
}

// A sign-in goes on through its renewals, and `end` takes it and no other.
async fn knows_which_sign_ins_go_on(store: &impl Aging) {
    let lives = async |family: usize| store.lives(numbered(family), "kim").await.unwrap();
    let end = async |n: usize, family: usize, user: &str| {
        let ended = store.end(of_family(n, family), user).await;
        ended.unwrap()
    };
    for n in [9000, 9100, 9200, 9300] {
        save(store, "kim", n, HOUR).await;
    }
    assert!(!store.lives(numbered(9000), "KIM").await.unwrap());
    assert!(!lives(9400).await, "never made");
    assert!(begin(store, "kim", 9000).await);
    assert!(lives(9000).await, "redeeming");
    assert!(replace(store, 9000, 9001).await);
    assert!(lives(9000).await, "renewed");

    assert!(!end(9001, 9000, "KIM").await, "someone else's");
    assert!(!end(9400, 9400, "kim").await, "never made");
    // By a token that was replaced since, while the new one is redeemed, and by the only one.
    assert!(begin(store, "kim", 9001).await);
    assert!(end(9000, 9000, "kim").await);
    assert!(!replace(store, 9001, 9002).await, "ended");
    assert!(end(9100, 9100, "kim").await);
    assert!(!end(9100, 9100, "kim").await, "already ended");
    for (family, goes_on) in [(9000, false), (9100, false), (9200, true)] {
        assert_eq!(lives(family).await, goes_on, "{family}");
    }

    store.age(HOUR).await;
    assert!(!lives(9200).await, "expired");
    assert!(!end(9200, 9200, "kim").await, "expired");
    save(store, "kim", 9500, HOUR).await;
    store.revoke("kim").await.unwrap();
    assert!(!lives(9500).await, "revoked");
}

async fn keeps_the_contract(store: &impl Aging) {
    save(store, "eve", 1, HOUR).await;
    assert!(!replace(store, 1, 2).await, "not begun");
    assert!(begin(store, "eve", 1).await);
    assert!(!begin(store, "eve", 1).await, "begun once");
    assert!(replace(store, 1, 2).await);
    assert!(!replace(store, 1, 3).await, "gone");
    assert!(!replace(store, 2, 3).await, "active again");

    evicts(store, "ann", 1000, true, true).await;
    evicts(store, "ben", 2000, false, true).await;
    evicts(store, "cat", 3000, false, false).await;
    refuses_over_flights(store).await;
    keeps_records_for_their_lifetime(store).await;
    finds_live_records(store).await;
    ends_a_sign_in_whose_used_token_comes_back(store).await;
    ends_a_sign_in_on_time(store).await;
    knows_which_sign_ins_go_on(store).await;
}

#[tokio::test]
async fn the_tokens_of_one_sign_in_share_their_first_half_and_no_more() {
    let app = TestApp::new(app(Duration::from_secs(60))).await;
    let tokens = app.services().get::<Tokens>().unwrap();
    let ann = Principal::new("ann");
    let mut seen = vec![tokens.issue(&ann).await.unwrap().refresh_token];
    for _ in 0..8 {
        let request = TokenRequest {
            user_id: "ann".into(),
            refresh_token: seen.last().unwrap().clone(),
        };
        let renewal = tokens.redeem(&request).await.unwrap();
        seen.push(renewal.issue(&ann).await.unwrap().refresh_token);
    }
    let elsewhere = tokens.issue(&ann).await.unwrap().refresh_token;
    assert_ne!(elsewhere[..32], seen[0][..32]);
    for (at, token) in seen.iter().enumerate() {
        assert_eq!(token.len(), 64);
        assert_eq!(token[..32], seen[0][..32]);
        assert!(seen[..at].iter().all(|other| other[32..] != token[32..]));
    }
}

#[tokio::test]
async fn a_sign_in_ends_however_often_its_tokens_are_renewed() {
    // How long each token that a client gets is said to last, renewing it every fifty minutes.
    async fn lifetimes(settings: RefreshTokens) -> Vec<u64> {
        let app = TestApp::new(app(HOUR).refresh_tokens(settings)).await;
        let tokens = app.services().get::<Tokens>().unwrap();
        let memory = app.services().get::<Arc<MemoryStore>>().unwrap();
        let ann = Principal::new("ann");
        let mut pair = tokens.issue(&ann).await.unwrap();
        let mut lifetimes = vec![pair.refresh_expires_in];
        while lifetimes.len() < 10 {
            memory.pass(secs(50 * 60));
            let request = TokenRequest {
                user_id: "ann".into(),
                refresh_token: pair.refresh_token,
            };
            let Ok(renewal) = tokens.redeem(&request).await else {
                break;
            };
            pair = renewal.issue(&ann).await.unwrap();
            lifetimes.push(pair.refresh_expires_in);
        }
        lifetimes
    }

    let settings = RefreshTokens::new()
        .access_valid_for(secs(60))
        .refresh_valid_for(HOUR);
    assert_eq!(lifetimes(settings).await, [3600; 10]);

    // After 150 minutes, half an hour is left of the three hours.
    let limited = lifetimes(settings.sign_in_valid_for(3 * HOUR)).await;
    assert_eq!(limited[..3], [3600; 3]);
    assert_eq!(limited.len(), 4, "{limited:?}");
    assert!((1790..=1800).contains(&limited[3]), "{limited:?}");
}

#[tokio::test]
async fn the_memory_store_keeps_the_contract() {
    keeps_the_contract(&MemoryStore::default()).await;
}

#[tokio::test]
async fn a_user_id_over_255_bytes_is_refused_before_anything_is_written() {
    let memory = Arc::new(MemoryStore::default());
    let tokens = Tokens {
        jwt: Jwt::hs256(SECRET),
        store: memory.clone(),
        access: Duration::from_secs(60),
        refresh: lasting(secs(60)),
        at_once: false,
    };
    // 256 bytes each, the second of 128 characters.
    for id in ["a".repeat(256), "\u{e9}".repeat(128)] {
        assert!(tokens.issue(&Principal::new(&id)).await.is_err());
        assert!(tokens.revoke(&id).await.is_err());
        assert!(memory.hashes().is_empty());

        // Refused even where a store holds such a record.
        memory.save(hashes("planted"), &id, HOUR).await.unwrap();
        let request = TokenRequest {
            user_id: id,
            refresh_token: "planted".into(),
        };
        assert!(tokens.redeem(&request).await.is_err());
        assert!(!tokens.end_sign_in(&request).await.unwrap());
        memory.revoke(&request.user_id).await.unwrap();
    }
}

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
mod in_a_database {
    use sea_orm::sea_query::{Expr, ExprTrait};
    use sea_orm::{ConnectionTrait, EntityTrait, PaginatorTrait, Set};

    use super::super::database::DatabaseStore;
    use super::super::database::entity::{ActiveModel, Column, Entity};
    use super::super::store::millis;
    use super::*;
    use crate::database::Db;

    // Every time in the table goes back, which is the same as the database's clock going on.
    impl Aging for DatabaseStore {
        async fn age(&self, time: Duration) {
            let back = |column| Expr::col(column).sub(millis(time));
            Entity::update_many()
                .col_expr(Column::ExpiresAt, back(Column::ExpiresAt))
                .col_expr(Column::RedeemingSince, back(Column::RedeemingSince))
                .col_expr(Column::ReplacedAt, back(Column::ReplacedAt))
                .col_expr(Column::SignedInAt, back(Column::SignedInAt))
                .exec(&self.0)
                .await
                .unwrap();
        }
    }

    async fn table(url: String) -> (TestApp, DatabaseStore) {
        let app = TestApp::new(app(Duration::from_secs(60)).database(url)).await;
        let db = app.services().get::<Db>().unwrap();
        (app, DatabaseStore(db))
    }

    async fn the_database_store_keeps_the_contract(url: String) {
        let (_app, store) = table(url).await;
        keeps_the_contract(&store).await;
    }
    super::databases::on_every_database!(the_database_store_keeps_the_contract);

    // The table as 0.1.0 made it.
    mod released {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "hworks_refresh_tokens")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i64,
            #[sea_orm(unique, column_type = "VarBinary(StringLen::N(32))")]
            pub hash: Vec<u8>,
            #[sea_orm(indexed, column_type = "VarBinary(StringLen::N(255))")]
            pub user_id: Vec<u8>,
            #[sea_orm(indexed)]
            pub expires_at: i64,
            pub redeeming_since: Option<i64>,
        }

        impl ActiveModelBehavior for ActiveModel {}
    }

    async fn the_table_and_tokens_of_0_1_0_go_on_working(url: String) {
        let db = sea_orm::Database::connect(url.as_str()).await.unwrap();
        let schema = sea_orm::Schema::new(db.get_database_backend());
        let table = schema.create_table_from_entity(released::Entity);
        db.execute(&table).await.unwrap();
        for index in schema.create_index_from_entity(released::Entity) {
            db.execute(&index).await.unwrap();
        }
        let old = "5a".repeat(32);
        let elsewhere = "a5".repeat(32);
        let records = [&old, &elsewhere].map(|token| released::ActiveModel {
            hash: Set(hash(token).to_vec()),
            user_id: Set("ann".into()),
            expires_at: Set(i64::MAX / 2),
            ..Default::default()
        });
        released::Entity::insert_many(records)
            .exec(&db)
            .await
            .unwrap();

        // As `serve` starts it.
        let start = |app: App| {
            app.assemble().start(StartOptions {
                background: false,
                testing: false,
            })
        };
        let app = || app(HOUR).database(url.as_str());
        let error = start(app()).await.err().unwrap().to_string();
        assert!(error.contains("cargo hworks migrate"), "{error}");
        let running = start(app().migrate_on_start()).await.unwrap();
        let tokens = running.services().get::<Tokens>().unwrap();
        let store = DatabaseStore(running.services().get::<Db>().unwrap());

        let ann = Principal::new("ann");
        let holding = |token: &str| TokenRequest {
            user_id: "ann".into(),
            refresh_token: token.into(),
        };
        // Its family was not written down, so only the token itself tells which sign-in it is.
        assert!(tokens.end_sign_in(&holding(&elsewhere)).await.unwrap());
        assert!(tokens.redeem(&holding(&elsewhere)).await.is_err());
        let renewal = tokens.redeem(&holding(&old)).await.unwrap();
        let new = renewal.issue(&ann).await.unwrap().refresh_token;
        store.age(secs(11)).await;
        assert!(tokens.redeem(&holding(&old)).await.is_err());
        assert!(tokens.redeem(&holding(&new)).await.is_err(), "ended");
    }
    super::databases::on_every_database!(the_table_and_tokens_of_0_1_0_go_on_working);

    async fn a_sign_in_whose_time_is_not_known_is_counted_from_its_next_renewal(url: String) {
        let (_app, store) = table(url).await;
        let lifetime = Lifetime {
            token: HOUR,
            sign_in: Some(HOUR + secs(60)),
        };
        save(&store, "ann", 1, 2 * HOUR).await;
        // As 0.1.1 wrote it.
        Entity::update_many()
            .col_expr(Column::SignedInAt, Expr::value(None::<i64>))
            .exec(&store.0)
            .await
            .unwrap();
        store.age(HOUR + secs(90)).await;

        let begun = store.begin(numbered(1), "ann").await.unwrap().unwrap();
        assert_eq!(begun.age, None);
        let replaced = store.replace(numbered(1), of_family(2, 1), lifetime).await;
        assert!(replaced.unwrap());
        store.age(HOUR - secs(60)).await;
        let begun = store.begin(numbered(2), "ann").await.unwrap().unwrap();
        assert!(begun.age.unwrap() >= HOUR - secs(60), "{:?}", begun.age);
        let replaced = store.replace(numbered(2), of_family(3, 1), lifetime).await;
        assert!(replaced.unwrap());
        store.age(secs(120)).await;
        assert_eq!(find(&store, "ann", 3).await, None, "the sign-in is over");
    }
    super::databases::on_every_database!(
        a_sign_in_whose_time_is_not_known_is_counted_from_its_next_renewal
    );

    async fn the_cap_leaves_a_record_renewed_after_it_was_chosen(url: String) {
        let (_app, store) = table(url).await;
        // Stands for the record a login has just added.
        let new = numbered(9999);
        // The oldest active record.
        for n in 0..PER_USER {
            save(&store, "ann", n, HOUR + secs(n as u64)).await;
        }
        let victims = store.victims("ann", new).await.unwrap();
        assert_eq!(victims, [(numbered(0).to_vec(), false)]);
        assert!(begin(&store, "ann", 0).await);
        assert!(replace(&store, 0, 500).await);
        store.evict(victims).await.unwrap();
        assert!(begin(&store, "ann", 500).await, "renewed");

        // One begun since it was chosen is a refresh in flight.
        for n in 0..PER_USER {
            save(&store, "ben", 1000 + n, HOUR + secs(n as u64)).await;
        }
        let victims = store.victims("ben", new).await.unwrap();
        assert!(begin(&store, "ben", 1000).await);
        store.evict(victims).await.unwrap();
        assert!(replace(&store, 1000, 1500).await, "begun");

        // One left redeeming, which its client then finishes after all.
        save(&store, "cat", 2000, HOUR).await;
        assert!(begin(&store, "cat", 2000).await);
        store.age(secs(61)).await;
        for n in 1..PER_USER {
            save(&store, "cat", 2000 + n, HOUR).await;
        }
        let victims = store.victims("cat", new).await.unwrap();
        assert_eq!(victims, [(numbered(2000).to_vec(), true)]);
        assert!(replace(&store, 2000, 2500).await);
        store.evict(victims).await.unwrap();
        assert!(begin(&store, "cat", 2500).await, "renewed");
    }
    super::databases::on_every_database!(the_cap_leaves_a_record_renewed_after_it_was_chosen);

    async fn more_records_than_one_statement_can_name_are_evicted(url: String) {
        let (_app, store) = table(url).await;
        // Past what a statement binds: 32,766 parameters on SQLite, 65,535 on the servers.
        for batch in 0..70 {
            let planted = (batch * 1000..(batch + 1) * 1000).map(|n| ActiveModel {
                hash: Set(numbered(n).to_vec()),
                user_id: Set("ann".into()),
                expires_at: Set(i64::MAX / 2),
                redeeming_since: Set(None),
                ..Default::default()
            });
            Entity::insert_many(planted).exec(&store.0).await.unwrap();
        }
        save(&store, "ann", 100_000, HOUR).await;
        assert_eq!(Entity::find().count(&store.0).await.unwrap(), 100);
    }
    super::databases::on_every_database!(more_records_than_one_statement_can_name_are_evicted);

    async fn the_sweep_leaves_a_record_renewed_after_it_was_read(url: String) {
        let (_app, store) = table(url).await;
        save(&store, "ann", 1, secs(10)).await;
        save(&store, "ann", 2, secs(10)).await;
        assert!(begin(&store, "ann", 1).await);
        store.age(secs(10)).await;
        let expired = store.expired().await.unwrap();
        assert_eq!(expired.len(), 2);
        assert!(replace(&store, 1, 3).await);
        store.remove_expired(&expired).await.unwrap();
        assert_eq!(Entity::find().count(&store.0).await.unwrap(), 1);
        assert!(begin(&store, "ann", 3).await, "renewed");
    }
    super::databases::on_every_database!(the_sweep_leaves_a_record_renewed_after_it_was_read);

    // Two instances whose wall clocks are hours apart. This process has the true one; the other
    // is this test binary again, run with a library that moves its clock. (SQLite's own clock
    // is the machine's, which is not moved.)
    #[cfg(target_os = "linux")]
    mod two_instances_with_clocks_hours_apart {
        use std::collections::VecDeque;
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
        use std::time::{SystemTime, UNIX_EPOCH};

        use sea_orm::sea_query::{Alias, Query};
        use sea_orm::{ColumnTrait, ConnectionTrait, QueryFilter};

        use super::super::databases;
        use super::super::preload::Preload;
        use super::*;
        use crate::database::clock::now_millis;

        // Set for the second process: the URL of the database.
        const DATABASE: &str = "HWORKS_TEST_REFRESH_CLOCK_DATABASE";
        const LIFETIME: Duration = Duration::from_secs(600);
        const HOURS: i64 = 5 * 60 * 60;

        const CLOCK: &str = r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <time.h>

int clock_gettime(clockid_t clock, struct timespec *time) {
    static int (*real)(clockid_t, struct timespec *);
    if (!real) real = dlsym(RTLD_NEXT, "clock_gettime");
    int result = real(clock, time);
    if (result == 0 && (clock == CLOCK_REALTIME || clock == CLOCK_REALTIME_COARSE))
        time->tv_sec += SHIFT;
    return result;
}
"#;

        fn seconds_since_1970() -> i64 {
            let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            since.as_secs() as i64
        }

        // A library that moves a process's clock by `shift` seconds.
        fn moved_clock(shift: i64) -> Preload {
            Preload::build(CLOCK, &[&format!("-DSHIFT=({shift})")])
        }

        // What one instance does when told to: the new token, or the status of the refusal.
        // `held` keeps the refreshes it has under way, the oldest first.
        async fn obey(tokens: &Tokens, held: &mut VecDeque<Renewal>, command: &str) -> String {
            let words: Vec<&str> = command.split(' ').collect();
            let done = match words[..] {
                ["issue", user] => {
                    let pair = tokens.issue(&Principal::new(user)).await;
                    pair.map(|pair| pair.refresh_token)
                }
                ["refresh" | "hold", user, token] => {
                    let request = TokenRequest {
                        user_id: user.into(),
                        refresh_token: token.into(),
                    };
                    match tokens.redeem(&request).await {
                        Ok(renewal) if words[0] == "refresh" => {
                            let pair = renewal.issue(&Principal::new(user)).await;
                            pair.map(|pair| pair.refresh_token)
                        }
                        Ok(renewal) => {
                            held.push_back(renewal);
                            Ok("held".into())
                        }
                        Err(error) => Err(error),
                    }
                }
                ["finish", user] => {
                    let renewal = held.pop_front().unwrap();
                    let pair = renewal.issue(&Principal::new(user)).await;
                    pair.map(|pair| pair.refresh_token)
                }
                ["sweep"] => tokens.store.sweep().await.map(|()| "swept".into()),
                _ => panic!("{command}"),
            };
            done.unwrap_or_else(|error| error.status().as_u16().to_string())
        }

        // The second process: it says what time it has, then does as it is told.
        async fn other(url: String) {
            let app = TestApp::new(app(LIFETIME).database(url)).await;
            let tokens = app.services().get::<Tokens>().unwrap();
            println!("@@ {}", seconds_since_1970());
            let mut held = VecDeque::new();
            for command in std::io::stdin().lines() {
                let answer = obey(&tokens, &mut held, &command.unwrap()).await;
                println!("@@ {answer}");
            }
        }

        struct Other {
            process: Child,
            to: ChildStdin,
            from: BufReader<ChildStdout>,
        }

        impl Other {
            fn start(url: &str, library: &Preload) -> Self {
                // The same test, which finds that it is the second process.
                let test = std::thread::current().name().unwrap().to_owned();
                let mut command = Command::new(std::env::current_exe().unwrap());
                command
                    .args(["--exact", &test, "--include-ignored", "--nocapture"])
                    .env(DATABASE, url)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped());
                let mut process = library.load(&mut command).spawn().unwrap();
                let to = process.stdin.take().unwrap();
                let from = BufReader::new(process.stdout.take().unwrap());
                Self { process, to, from }
            }

            fn tell(&mut self, command: &str) {
                writeln!(self.to, "{command}").unwrap();
            }

            fn answer(&mut self) -> String {
                let mut line = String::new();
                loop {
                    line.clear();
                    let read = self.from.read_line(&mut line).unwrap();
                    assert!(read > 0, "the other instance stopped");
                    if let Some((_, answer)) = line.split_once("@@ ") {
                        return answer.trim().to_owned();
                    }
                }
            }

            fn ask(&mut self, command: &str) -> String {
                self.tell(command);
                self.answer()
            }

            fn stop(mut self) {
                drop(self.to);
                std::io::copy(&mut self.from, &mut std::io::sink()).unwrap();
                assert!(self.process.wait().unwrap().success());
            }
        }

        // The database's time, in milliseconds.
        async fn database_time(db: &Db) -> i64 {
            let select = Query::select()
                .expr_as(now_millis(db.get_database_backend()), Alias::new("now"))
                .to_owned();
            let row = db.query_one(&select).await.unwrap().unwrap();
            row.try_get("", "now").unwrap()
        }

        async fn expiry_of(db: &Db, token: &str) -> i64 {
            let record = Entity::find().filter(Column::Hash.eq(hash(token).as_slice()));
            record.one(db).await.unwrap().unwrap().expires_at
        }

        fn is_token(answer: &str) -> bool {
            answer.len() == 64
        }

        async fn this(url: String) {
            let app = TestApp::new(app(LIFETIME).database(url.as_str())).await;
            let tokens = app.services().get::<Tokens>().unwrap();
            let db = app.services().get::<Db>().unwrap();
            let store = DatabaseStore(db.clone());

            let mut held = VecDeque::new();
            for shift in [HOURS, -HOURS] {
                let library = moved_clock(shift);
                let mut other = Other::start(&url, &library);
                let theirs: i64 = other.answer().parse().unwrap();
                let apart = theirs - seconds_since_1970();
                assert!((apart - shift).abs() < 60, "the clocks are {apart} s apart");

                // Issued by one, a token is good for the other for its lifetime.
                for issued_there in [false, true] {
                    let before = database_time(&db).await;
                    let token = if issued_there {
                        other.ask("issue ann")
                    } else {
                        obey(&tokens, &mut held, "issue ann").await
                    };
                    let after = database_time(&db).await;
                    let expires_at = expiry_of(&db, &token).await;
                    assert!(before + millis(LIFETIME) <= expires_at);
                    assert!(expires_at <= after + millis(LIFETIME));

                    // With ten seconds left neither sweeps it away, and the other redeems it.
                    store.age(LIFETIME - secs(10)).await;
                    assert_eq!(other.ask("sweep"), "swept");
                    assert_eq!(obey(&tokens, &mut held, "sweep").await, "swept");
                    let command = format!("refresh ann {token}");
                    let renewed = if issued_there {
                        obey(&tokens, &mut held, &command).await
                    } else {
                        other.ask(&command)
                    };
                    assert!(is_token(&renewed), "{renewed}");

                    // Once the lifetime is over, neither takes it.
                    store.age(LIFETIME).await;
                    let command = format!("refresh ann {renewed}");
                    assert_eq!(other.ask(&command), "400");
                    assert_eq!(obey(&tokens, &mut held, &command).await, "400");
                }

                // Redeemed by both together, it works once.
                let mut won_there = 0;
                for round in 0..25 {
                    let token = obey(&tokens, &mut held, "issue ann").await;
                    let command = format!("refresh ann {token}");
                    // From the other starting well ahead to this one doing so.
                    let ahead = |by: i64| Duration::from_millis(3 * u64::try_from(by).unwrap_or(0));
                    let (here, ()) = tokio::join!(
                        async {
                            tokio::time::sleep(ahead(round - 12)).await;
                            obey(&tokens, &mut held, &command).await
                        },
                        async {
                            tokio::time::sleep(ahead(12 - round)).await;
                            other.tell(&command);
                        },
                    );
                    let there = other.answer();
                    assert!(is_token(&here) != is_token(&there), "{here} {there}");
                    won_there += u32::from(is_token(&there));
                }
                assert!((1..25).contains(&won_there), "{won_there}");

                // A refresh under way on one counts as such on the other, both ways round.
                for held_there in [false, true] {
                    tokens.revoke("cap").await.unwrap();
                    let (mut holder, mut login): (Vec<String>, Vec<String>) = Default::default();
                    for _ in 1..PER_USER {
                        holder.push("issue cap".into());
                        holder.push("hold cap $".into());
                    }
                    // The second login drops the record of the first, not a refresh under way.
                    login.extend(["issue cap".into(), "issue cap".into()]);
                    let steps = [
                        (held_there, holder.clone()),
                        (!held_there, login),
                        (held_there, vec!["finish cap".into()]),
                        // Two more, which make a hundred under way.
                        (held_there, holder[..4].to_vec()),
                    ];
                    let mut last = String::new();
                    for (there, commands) in steps {
                        for command in commands {
                            let command = command.replace('$', &last);
                            last = if there {
                                other.ask(&command)
                            } else {
                                obey(&tokens, &mut held, &command).await
                            };
                            let done = is_token(&last) || last == "held";
                            assert!(done, "{command}: {last}");
                        }
                    }
                    let refused = if held_there {
                        obey(&tokens, &mut held, "issue cap").await
                    } else {
                        other.ask("issue cap")
                    };
                    assert_eq!(refused, "429");
                    held.clear();
                }
                other.stop();
            }
        }

        async fn run(engine: databases::Engine) {
            match std::env::var(DATABASE) {
                Ok(url) => other(url).await,
                Err(_) => databases::run(engine, this).await,
            }
        }

        #[cfg(feature = "sqlite")]
        #[tokio::test]
        #[ignore = "needs `cc` and LD_PRELOAD"]
        async fn sqlite() {
            run(databases::Engine::Sqlite).await;
        }

        #[cfg(feature = "postgres")]
        #[tokio::test]
        #[ignore = "needs `cc`, LD_PRELOAD and a PostgreSQL server: set HWORKS_TEST_POSTGRES_URL"]
        async fn postgres() {
            run(databases::Engine::Postgres).await;
        }

        #[cfg(feature = "mysql")]
        #[tokio::test]
        #[ignore = "needs `cc`, LD_PRELOAD and a MySQL server: set HWORKS_TEST_MYSQL_URL"]
        async fn mysql() {
            run(databases::Engine::Mysql).await;
        }

        #[cfg(feature = "mysql")]
        #[tokio::test]
        #[ignore = "needs `cc`, LD_PRELOAD and a MariaDB server: set HWORKS_TEST_MARIADB_URL"]
        async fn mariadb() {
            run(databases::Engine::MariaDb).await;
        }
    }
}
