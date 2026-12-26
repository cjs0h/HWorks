#![forbid(unsafe_code)]
#![cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]

use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use argon2::password_hash::PasswordHasher;
use argon2::{Algorithm, Argon2, Params, Version};
use hworks::http::{Method, StatusCode};
use hworks::prelude::*;
use hworks::sea_orm::sea_query::{Expr, Table};
use hworks::sea_orm::{ConnectOptions, DbBackend, IntoActiveModel, Schema};
use hworks::serde_json::json;
use hworks::{DatabaseSource, Passwords, StartOptions, UserEntity, Users};
use tokio::sync::Notify;
use tokio::time::timeout;
use tracing::Level;

mod databases;
use databases::on_every_database;
#[path = "databases/logs.rs"]
mod logs;
use logs::Logs;

const SECRET: &str = "a-test-secret-that-is-long-enough-for-hs256";
const PASSWORD: &str = "correct horse battery";
const OTHER: &str = "another long password";

macro_rules! user_impl {
    () => {
        impl hworks::UserEntity for Entity {
            const EMAIL: Column = Column::Email;
            const PASSWORD_HASH: Column = Column::PasswordHash;
            const ROLE: Column = Column::Role;
            const DISABLED: Column = Column::Disabled;
        }
    };
}

mod entities {
    pub mod member {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "member")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            #[sea_orm(unique)]
            pub email: String,
            pub password_hash: Option<hworks::PasswordHash>,
            pub role: String,
            pub disabled: bool,
            #[sea_orm(unique)]
            pub handle: Option<String>,
        }

        impl ActiveModelBehavior for ActiveModel {}
        user_impl!();
    }

    pub mod big {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "big_member")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i64,
            #[sea_orm(unique)]
            pub email: String,
            pub password_hash: Option<hworks::PasswordHash>,
            pub role: String,
            pub disabled: bool,
        }

        impl ActiveModelBehavior for ActiveModel {}
        user_impl!();
    }

    pub mod uuids {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "uuid_member")]
        pub struct Model {
            #[sea_orm(primary_key, auto_increment = false)]
            pub id: Uuid,
            #[sea_orm(unique)]
            pub email: String,
            pub password_hash: Option<hworks::PasswordHash>,
            pub role: String,
            pub disabled: bool,
        }

        impl ActiveModelBehavior for ActiveModel {}
        user_impl!();
    }

    pub mod named {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "named_member")]
        pub struct Model {
            #[sea_orm(primary_key, auto_increment = false)]
            pub id: String,
            #[sea_orm(unique)]
            pub email: String,
            pub password_hash: Option<hworks::PasswordHash>,
            pub role: String,
            pub disabled: bool,
        }

        impl ActiveModelBehavior for ActiveModel {}
        user_impl!();
    }

    pub mod ranked {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, Eq, EnumIter, DeriveActiveEnum)]
        #[sea_orm(rs_type = "String", db_type = "String(StringLen::N(16))")]
        pub enum Role {
            #[sea_orm(string_value = "member")]
            Member,
            #[sea_orm(string_value = "admin")]
            Admin,
        }

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "ranked_member")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            #[sea_orm(unique)]
            pub email: String,
            pub password_hash: Option<hworks::PasswordHash>,
            pub role: Role,
            pub disabled: bool,
        }

        impl ActiveModelBehavior for ActiveModel {}

        impl hworks::UserEntity for Entity {
            const EMAIL: Column = Column::Email;
            const PASSWORD_HASH: Column = Column::PasswordHash;
            const ROLE: Column = Column::Role;
            const DISABLED: Column = Column::Disabled;
        }
    }

    // What runs while the store writes a row, for the races that cannot be had from outside.
    pub mod hooked {
        use hworks::prelude::{Bus, Db, Principal, TokenPair, Tokens};
        use sea_orm::TransactionTrait;
        use sea_orm::entity::prelude::*;
        use sea_orm::sea_query::Expr;
        use std::cell::RefCell;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::Duration;
        use tokio::sync::Notify;
        use tokio::time::sleep;

        // Long enough for a statement to stand in line for the connection.
        const IN_LINE: Duration = Duration::from_millis(200);

        #[derive(Clone)]
        pub enum Meanwhile {
            // A session begins, as when someone signs in with the old password.
            SignsIn(Arc<Tokens>, Arc<Mutex<Vec<TokenPair>>>),
            // Someone else sets the hash.
            ChangesTheHash(&'static str),
            // Someone else disables the account.
            Disables,
            // The pool has one connection. It is taken here, before the row is written, and the
            // statement gets in line for it behind that write: it runs before the row is read
            // back, where that takes a statement of its own.
            BeforeReadingBack(Db, &'static str),
            // The row is written, and the write then fails.
            Fails,
            // The row is written. The write says so and goes no further until it is let.
            Waits(Arc<Notify>, Arc<Notify>),
            // Every write is counted, and tells the bus, whose handler writes again.
            Publishes(Bus, Arc<AtomicUsize>),
        }

        #[hworks::event]
        pub struct Written {
            pub id: i32,
        }

        thread_local! {
            // Every test has a thread and a runtime of its own, so this also reaches a task
            // that writes for the store.
            static MEANWHILE: RefCell<Vec<Meanwhile>> = const { RefCell::new(Vec::new()) };
        }

        pub async fn meanwhile<T>(
            what: impl Into<Vec<Meanwhile>>,
            work: impl Future<Output = T>,
        ) -> T {
            MEANWHILE.set(what.into());
            let done = work.await;
            MEANWHILE.set(Vec::new());
            done
        }

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "hooked_member")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            #[sea_orm(unique)]
            pub email: String,
            pub password_hash: Option<hworks::PasswordHash>,
            pub role: String,
            pub disabled: bool,
        }

        #[async_trait::async_trait]
        impl ActiveModelBehavior for ActiveModel {
            async fn before_save<C: ConnectionTrait>(
                self,
                db: &C,
                insert: bool,
            ) -> Result<Self, DbErr> {
                if insert {
                    return Ok(self);
                }
                let id = self.id.clone().unwrap();
                for meanwhile in MEANWHILE.with_borrow(Vec::clone) {
                    match meanwhile {
                        Meanwhile::SignsIn(tokens, pairs) => {
                            let pair = tokens.issue(&Principal::new(id)).await.unwrap();
                            pairs.lock().unwrap().push(pair);
                        }
                        Meanwhile::ChangesTheHash(hash) => {
                            Entity::update_many()
                                .col_expr(Column::PasswordHash, Expr::value(hash))
                                .filter(Column::Id.eq(id))
                                .exec(db)
                                .await?;
                        }
                        Meanwhile::Disables => {
                            Entity::update_many()
                                .col_expr(Column::Disabled, Expr::value(true))
                                .filter(Column::Id.eq(id))
                                .exec(db)
                                .await?;
                        }
                        Meanwhile::BeforeReadingBack(pool, statement) => {
                            let taken = pool.begin().await?;
                            tokio::spawn(async move {
                                sleep(IN_LINE).await;
                                let next = tokio::spawn(async move {
                                    pool.execute_unprepared(statement).await
                                });
                                sleep(IN_LINE).await;
                                taken.commit().await.unwrap();
                                next.await.unwrap().unwrap();
                            });
                        }
                        // The limit is for the case that the bus does not end the chain.
                        Meanwhile::Publishes(bus, writes) => {
                            if writes.fetch_add(1, Ordering::SeqCst) < 40 {
                                let told = bus.publish(Written { id }).await;
                                told.map_err(|error| DbErr::Custom(error.to_string()))?;
                            }
                        }
                        Meanwhile::Fails | Meanwhile::Waits(..) => {}
                    }
                }
                Ok(self)
            }

            async fn after_save<C: ConnectionTrait>(
                model: Model,
                _: &C,
                insert: bool,
            ) -> Result<Model, DbErr> {
                if insert {
                    return Ok(model);
                }
                for meanwhile in MEANWHILE.with_borrow(Vec::clone) {
                    match meanwhile {
                        Meanwhile::Fails => return Err(DbErr::Custom("it fails here".to_owned())),
                        Meanwhile::Waits(written, release) => {
                            written.notify_one();
                            release.notified().await;
                        }
                        _ => {}
                    }
                }
                Ok(model)
            }
        }
        user_impl!();
    }

    // Entities no store can keep accounts in.
    pub mod shared {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "shared_member")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            pub email: String,
            pub password_hash: Option<hworks::PasswordHash>,
            pub role: String,
            pub disabled: bool,
        }

        impl ActiveModelBehavior for ActiveModel {}
        user_impl!();
    }

    pub mod keyed {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "keyed_member")]
        pub struct Model {
            #[sea_orm(primary_key, auto_increment = false)]
            pub email: String,
            pub password_hash: Option<hworks::PasswordHash>,
            pub role: String,
            pub disabled: bool,
        }

        impl ActiveModelBehavior for ActiveModel {}
        user_impl!();
    }

    pub mod counted {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "counted_member")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            #[sea_orm(unique)]
            pub email: String,
            pub password_hash: Option<hworks::PasswordHash>,
            pub role: String,
            pub disabled: i32,
        }

        impl ActiveModelBehavior for ActiveModel {}
        user_impl!();
    }

    pub mod doubled {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "doubled_member")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            #[sea_orm(unique)]
            pub email: String,
            pub password_hash: Option<hworks::PasswordHash>,
            pub role: String,
            pub disabled: bool,
        }

        impl ActiveModelBehavior for ActiveModel {}

        impl hworks::UserEntity for Entity {
            const EMAIL: Column = Column::Email;
            const PASSWORD_HASH: Column = Column::PasswordHash;
            const ROLE: Column = Column::Email;
            const DISABLED: Column = Column::Disabled;
        }
    }

    pub mod renamed {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "renamed_member")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            #[sea_orm(unique)]
            pub email: String,
            pub password_hash: Option<hworks::PasswordHash>,
            pub role: String,
            pub disabled: bool,
        }

        impl ActiveModelBehavior for ActiveModel {}

        impl hworks::UserEntity for Entity {
            const EMAIL: Column = Column::Email;
            const PASSWORD_HASH: Column = Column::PasswordHash;
            const ROLE: Column = Column::Role;
            const DISABLED: Column = Column::Disabled;

            fn principal(user: &Model, _: hworks::Principal) -> hworks::Principal {
                hworks::Principal::new(&user.email)
            }
        }
    }
}
use entities::{
    big, counted, doubled, hooked, keyed, member, named, ranked, renamed, shared, uuids,
};

#[event_handler]
struct WriteAgain {
    users: Users<hooked::Entity>,
}

impl EventHandler for WriteAgain {
    type Event = hooked::Written;

    async fn handle(&self, event: &hooked::Written) -> Result<()> {
        let user = self.users.find(event.id).await?;
        let user = user.ok_or_else(ApiError::not_found)?;
        self.users.set_role(&user, "admin").await?;
        Ok(())
    }
}

#[request]
struct SignUpRequest {
    #[serde(deserialize_with = "hworks::trimmed_lowercase")]
    #[validate(email)]
    email: String,
    password: String,
}

#[response]
struct SignedUp {
    id: i32,
    email: String,
}

#[service]
struct Accounts {
    users: Users<member::Entity>,
    passwords: Passwords,
}

#[endpoint]
struct SignUp {
    accounts: Accounts,
}

impl Endpoint for SignUp {
    type Request = SignUpRequest;
    type Response = Created<SignedUp>;

    fn configure(c: &mut Config<Self>) {
        c.post("/members").allow_anonymous();
    }

    async fn handle(&self, req: SignUpRequest) -> Result<Created<SignedUp>> {
        let row = member::ActiveModel {
            email: Set(req.email),
            role: Set("user".to_owned()),
            ..Default::default()
        };
        let user = self.accounts.users.create(row, req.password).await?;
        Ok(Created(SignedUp {
            id: user.id,
            email: user.email,
        }))
    }
}

// An endpoint with the store of `$module`, to see what the start says of it.
macro_rules! with_the_store_of {
    ($name:ident, $module:ident, $path:literal) => {
        #[endpoint]
        struct $name {
            users: Users<$module::Entity>,
        }

        impl Endpoint for $name {
            type Request = ();
            type Response = NoContent;

            fn configure(c: &mut Config<Self>) {
                c.get($path).allow_anonymous();
            }

            async fn handle(&self, _: ()) -> Result<NoContent> {
                let _ = &self.users;
                Ok(NoContent)
            }
        }
    };
}
with_the_store_of!(AsShared, shared, "/shared");
with_the_store_of!(AsKeyed, keyed, "/keyed");
with_the_store_of!(AsCounted, counted, "/counted");
with_the_store_of!(AsDoubled, doubled, "/doubled");

fn settings() -> RefreshTokens {
    RefreshTokens::new()
        .access_valid_for(Duration::from_secs(5 * 60))
        .refresh_valid_for(Duration::from_secs(4 * 60 * 60))
}

// An application whose tables are those of one module of `entities`.
fn app(database: impl Into<DatabaseSource>, module: &str) -> App {
    App::new()
        .without_discovery()
        .database(database)
        .sync_schema(format!("users::entities::{module}"))
        .jwt(Jwt::hs256(SECRET))
        .refresh_tokens(settings())
}

struct Running {
    app: TestApp,
    db: Db,
    users: Users<member::Entity>,
    tokens: Tokens,
}

async fn start(url: &str) -> Running {
    let app = TestApp::new(app(url, "member").endpoint::<SignUp>()).await;
    Running {
        db: app.service(),
        users: Users::from_services(app.services()).unwrap(),
        tokens: app.service(),
        app,
    }
}

fn row(email: &str) -> member::ActiveModel {
    member::ActiveModel {
        email: Set(email.to_owned()),
        role: Set("user".to_owned()),
        ..Default::default()
    }
}

fn hooked_row(email: &str) -> hooked::ActiveModel {
    hooked::ActiveModel {
        email: Set(email.to_owned()),
        role: Set("user".to_owned()),
        ..Default::default()
    }
}

async fn register(users: &Users<member::Entity>, email: &str) -> member::Model {
    users.create(row(email), PASSWORD.to_owned()).await.unwrap()
}

async fn verified(users: &Users<member::Entity>, email: &str, password: &str) -> bool {
    let found = users.verify(email, password.to_owned()).await.unwrap();
    found.is_some()
}

async fn stored(db: &Db, id: i32) -> member::Model {
    member::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap()
        .unwrap()
}

fn renewal(pair: &TokenPair) -> TokenRequest {
    TokenRequest {
        user_id: pair.user_id.clone(),
        refresh_token: pair.refresh_token.clone(),
    }
}

// Whether the session of `pair` still lives. This spends its refresh token.
async fn lives(tokens: &Tokens, pair: &TokenPair) -> bool {
    tokens.redeem(&renewal(pair)).await.is_ok()
}

// A hash of less cost than a new one.
fn weak_hash(password: &str) -> String {
    let params = Params::new(8 * 1024, 1, 1, None).unwrap();
    let hash = Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password(password.as_bytes())
        .unwrap();
    hash.to_string()
}

async fn set_hash(db: &Db, id: i32, hash: Option<&str>) {
    member::Entity::update_many()
        .col_expr(member::Column::PasswordHash, Expr::value(hash))
        .filter(member::Column::Id.eq(id))
        .exec(db)
        .await
        .unwrap();
}

// Makes every such write to `member` fail, in words that quote the row's address and hash.
async fn refuse_writes(db: &Db, events: &[&str]) {
    let backend = db.get_database_backend();
    if backend == DbBackend::Postgres {
        let function = "CREATE FUNCTION quoting() RETURNS trigger AS $$ BEGIN \
                        RAISE EXCEPTION 'row % %', NEW.email, NEW.password_hash; END \
                        $$ LANGUAGE plpgsql";
        db.execute_unprepared(function).await.unwrap();
    }
    for event in events {
        let body = match backend {
            DbBackend::Sqlite => {
                "BEGIN SELECT RAISE(ABORT, NEW.email || ' ' || coalesce(NEW.password_hash, '')); \
                 END"
            }
            DbBackend::Postgres => "FOR EACH ROW EXECUTE FUNCTION quoting()",
            _ => {
                "FOR EACH ROW BEGIN DECLARE said VARCHAR(128); SET said = \
                 LEFT(CONCAT(NEW.email, ' ', COALESCE(NEW.password_hash, '')), 128); \
                 SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = said; END"
            }
        };
        let trigger = format!("CREATE TRIGGER refuse_{event} BEFORE {event} ON member {body}");
        db.execute_unprepared(&trigger).await.unwrap();
    }
}

fn conflicts_on_email(error: &ApiError) -> bool {
    error.status() == StatusCode::CONFLICT && error.errors().get("email").is_some()
}

fn refuses_field(error: &ApiError, field: &str) -> bool {
    error.status() == StatusCode::BAD_REQUEST && error.errors().get(field).is_some()
}

// Everything a store does, for any kind of key.
async fn accounts_work<E>(users: &Users<E>, tokens: &Tokens, new: E::ActiveModel)
where
    E: UserEntity,
    E::Model: IntoActiveModel<E::ActiveModel> + Sync,
    E::ActiveModel: Send,
{
    let email = "ann@example.com";
    let user = users.create(new, PASSWORD.to_owned()).await.unwrap();
    let id = users.principal(&user).unwrap().id().to_owned();
    assert!(users.find(&id).await.unwrap().is_some());
    assert!(users.find("no such id").await.unwrap().is_none());
    assert!(users.find_by_email(email).await.unwrap().is_some());

    let found = users.verify(email, PASSWORD.to_owned()).await.unwrap();
    let pair = users.issue(tokens, &found.unwrap()).await.unwrap();
    assert_eq!(pair.user_id, id);
    let pair = users.refresh(tokens, &renewal(&pair)).await.unwrap();

    let changed = users.change_password(&user, PASSWORD.to_owned(), OTHER.to_owned());
    let user = changed.await.unwrap();
    assert!(!lives(tokens, &pair).await);
    let pair = users.issue(tokens, &user).await.unwrap();
    let user = users.set_role(&user, "admin").await.unwrap();
    assert_eq!(users.principal(&user).unwrap().roles(), ["admin"]);
    assert!(!lives(tokens, &pair).await);
    let user = users
        .set_password(&user, PASSWORD.to_owned())
        .await
        .unwrap();
    let user = users.set_email(&user, "ben@example.com").await.unwrap();
    assert!(users.find_by_email(email).await.unwrap().is_none());

    let user = users.disable(&user).await.unwrap();
    let off = users.verify("ben@example.com", PASSWORD.to_owned()).await;
    assert!(off.unwrap().is_none());
    let user = users.enable(&user).await.unwrap();
    let on = users.verify("ben@example.com", PASSWORD.to_owned()).await;
    assert!(on.unwrap().is_some());
    let pair = users.issue(tokens, &user).await.unwrap();
    users.delete(&user).await.unwrap();
    assert!(users.find(&id).await.unwrap().is_none());
    assert!(!lives(tokens, &pair).await);
}

async fn every_kind_of_key_holds_accounts(url: String) {
    let run = start(&url).await;
    accounts_work(&run.users, &run.tokens, row("ann@example.com")).await;

    let app = TestApp::new(app(&url, "big")).await;
    let new = big::ActiveModel {
        email: Set("ann@example.com".to_owned()),
        role: Set("user".to_owned()),
        ..Default::default()
    };
    let users = Users::<big::Entity>::from_services(app.services()).unwrap();
    accounts_work(&users, &app.service(), new).await;

    let app = TestApp::new(self::app(&url, "uuids")).await;
    let new = uuids::ActiveModel {
        id: Set(hworks::uuid::Uuid::new_v4()),
        email: Set("ann@example.com".to_owned()),
        role: Set("user".to_owned()),
        ..Default::default()
    };
    let users = Users::<uuids::Entity>::from_services(app.services()).unwrap();
    accounts_work(&users, &app.service(), new).await;

    let app = TestApp::new(self::app(&url, "named")).await;
    let new = named::ActiveModel {
        id: Set("ann".to_owned()),
        email: Set("ann@example.com".to_owned()),
        role: Set("user".to_owned()),
        ..Default::default()
    };
    let users = Users::<named::Entity>::from_services(app.services()).unwrap();
    users
        .create(new.clone(), PASSWORD.to_owned())
        .await
        .unwrap();
    // MySQL and MariaDB compare text without regard to case.
    assert!(users.find("ANN").await.unwrap().is_none());
    let ann = users.find("ann").await.unwrap().unwrap();
    users.delete(&ann).await.unwrap();
    accounts_work(&users, &app.service(), new).await;
}
on_every_database!(every_kind_of_key_holds_accounts);

async fn an_endpoint_takes_the_store_and_answers_for_it(url: String) {
    let run = start(&url).await;
    let sign_up = async |email: &str, password: &str| {
        let body = json!({ "email": email, "password": password });
        let request = run.app.request(Method::POST, "/members").json(&body);
        request.send().await
    };

    let created = sign_up("  Ann@Example.com ", PASSWORD).await;
    assert_eq!(created.status(), 201);
    assert_eq!(created.json()["email"], "ann@example.com");
    let again = sign_up("ANN@example.com", PASSWORD).await;
    assert_eq!(again.status(), 409);
    let problem = again.json();
    assert_eq!(problem["errors"]["email"][0], "is already registered");
    let short = sign_up("ben@example.com", "short").await;
    assert_eq!(short.status(), 400);
    assert!(short.json()["errors"]["password"].is_array());

    let accounts = run.app.service::<Accounts>();
    let hash = accounts.passwords.hash(PASSWORD.to_owned()).await.unwrap();
    let right = accounts.passwords.verify(PASSWORD.to_owned(), Some(&hash));
    assert!(right.await.unwrap());
}
on_every_database!(an_endpoint_takes_the_store_and_answers_for_it);

async fn an_address_is_trimmed_and_lower_cased_for_every_operation(url: String) {
    let Running { users, .. } = start(&url).await;
    let ann = register(&users, "  Ann@Example.COM\t").await;
    assert_eq!(ann.email, "ann@example.com");

    let found = users.find_by_email(" ANN@EXAMPLE.com ").await.unwrap();
    assert_eq!(found.unwrap().id, ann.id);
    assert!(verified(&users, "Ann@example.com ", PASSWORD).await);
    let again = users.create(row("aNN@example.com"), PASSWORD.to_owned());
    assert!(conflicts_on_email(&again.await.unwrap_err()));

    let ben = register(&users, "ben@example.com").await;
    let taken = users.set_email(&ben, " ANN@example.com").await;
    assert!(conflicts_on_email(&taken.unwrap_err()));
    let ben = users.set_email(&ben, " Bob@Example.com").await.unwrap();
    assert_eq!(ben.email, "bob@example.com");
    let same = users.set_email(&ben, "BOB@example.com").await.unwrap();
    assert_eq!(same.email, "bob@example.com");

    for unusable in ["", "  ", &format!("{}@example.com", "a".repeat(250))] {
        let created = users.create(row(unusable), PASSWORD.to_owned()).await;
        assert!(refuses_field(&created.unwrap_err(), "email"), "{unusable}");
        let changed = users.set_email(&ben, unusable).await;
        assert!(refuses_field(&changed.unwrap_err(), "email"), "{unusable}");
    }
}
on_every_database!(an_address_is_trimmed_and_lower_cased_for_every_operation);

async fn an_address_the_database_takes_for_another_is_not_that_account(url: String) {
    let run = start(&url).await;
    let Running { db, users, .. } = &run;
    let backend = db.get_database_backend();
    if backend == DbBackend::Sqlite {
        // To compare as MySQL and MariaDB do, at least in the case of letters.
        let schema = Schema::new(backend);
        let mut table = Table::create();
        table.table(member::Entity);
        for column in schema
            .create_table_from_entity(member::Entity)
            .get_columns()
        {
            let mut column = column.clone();
            if column.get_column_name() == "email" {
                column.extra("COLLATE NOCASE");
            }
            table.col(column);
        }
        let drop = Table::drop().table(member::Entity).to_owned();
        db.execute(&drop).await.unwrap();
        db.execute(&table).await.unwrap();
    }
    // Put there past the store, which would have lower-cased it.
    let passwords = run.app.service::<Passwords>();
    let mut ann = row("Ann@example.com");
    let hash = passwords.hash(PASSWORD.to_owned()).await.unwrap();
    ann.password_hash = Set(Some(hash));
    ann.disabled = Set(false);
    ann.insert(db).await.unwrap();
    register(users, "ben@example.com").await;

    for other in ["ann@example.com", "bén@example.com"] {
        assert!(
            users.find_by_email(other).await.unwrap().is_none(),
            "{other}"
        );
        assert!(!verified(users, other, PASSWORD).await, "{other}");
    }

    // The unique key goes by the database's own comparison.
    let second = users
        .create(row("bén@example.com"), PASSWORD.to_owned())
        .await;
    if backend == DbBackend::MySql {
        assert!(conflicts_on_email(&second.unwrap_err()));
    } else {
        assert_eq!(second.unwrap().email, "bén@example.com");
    }
}
on_every_database!(an_address_the_database_takes_for_another_is_not_that_account);

async fn of_two_registrations_of_one_address_at_once_one_is_refused(url: String) {
    let Running { users, .. } = start(&url).await;

    let (first, second) = tokio::join!(
        users.create(row("ann@example.com"), PASSWORD.to_owned()),
        users.create(row("ANN@example.com"), PASSWORD.to_owned()),
    );

    let (made, refused): (Vec<_>, Vec<_>) = [first, second].into_iter().partition(Result::is_ok);
    assert_eq!((made.len(), refused.len()), (1, 1));
    let refused = refused.into_iter().next().unwrap().unwrap_err();
    assert!(conflicts_on_email(&refused), "{refused:?}");

    // Another column of the project's own that is taken is not the address.
    let handled = |email: &str| member::ActiveModel {
        handle: Set(Some("ann".to_owned())),
        ..row(email)
    };
    let first = handled("ben@example.com");
    users.create(first, PASSWORD.to_owned()).await.unwrap();
    let second = handled("cat@example.com");
    let refused = users.create(second, PASSWORD.to_owned()).await.unwrap_err();
    assert_eq!(refused.status(), StatusCode::CONFLICT, "{refused:?}");
    assert!(refused.errors().is_empty(), "{refused:?}");
}
on_every_database!(of_two_registrations_of_one_address_at_once_one_is_refused);

async fn a_password_has_8_to_128_characters_wherever_it_is_set(url: String) {
    let Running { users, .. } = start(&url).await;
    let longest = "x".repeat(128);
    let too_long = "x".repeat(129);

    for (email, password) in [("a@example.com", "short77"), ("b@example.com", &too_long)] {
        let created = users.create(row(email), password.to_owned()).await;
        assert!(refuses_field(&created.unwrap_err(), "password"), "{email}");
    }
    let ann = users.create(row("ann@example.com"), longest.clone()).await;
    let ann = ann.unwrap();
    assert!(verified(&users, "ann@example.com", &longest).await);
    let ben = users
        .create(row("ben@example.com"), "12345678".to_owned())
        .await;
    assert!(ben.is_ok());

    for password in ["short77", &too_long] {
        let set = users.set_password(&ann, password.to_owned()).await;
        assert!(refuses_field(&set.unwrap_err(), "password"), "{password}");
        let changed = users.change_password(&ann, longest.clone(), password.to_owned());
        let refused = changed.await.unwrap_err();
        assert!(refuses_field(&refused, "new_password"), "{password}");
    }
    let checked = users.verify("ann@example.com", too_long.clone()).await;
    assert!(refuses_field(&checked.unwrap_err(), "password"));
    let changed = users.change_password(&ann, too_long, PASSWORD.to_owned());
    assert!(refuses_field(
        &changed.await.unwrap_err(),
        "current_password"
    ));
}
on_every_database!(a_password_has_8_to_128_characters_wherever_it_is_set);

async fn only_the_password_of_an_account_that_may_sign_in_verifies(url: String) {
    let Running { db, users, .. } = start(&url).await;
    let ann = register(&users, "ann@example.com").await;

    assert!(verified(&users, "ann@example.com", PASSWORD).await);
    assert!(!verified(&users, "ann@example.com", OTHER).await);
    assert!(!verified(&users, "eve@example.com", PASSWORD).await);
    let ann = users.disable(&ann).await.unwrap();
    assert!(!verified(&users, "ann@example.com", PASSWORD).await);
    users.enable(&ann).await.unwrap();
    assert!(verified(&users, "ann@example.com", PASSWORD).await);
    for no_password in [None, Some(""), Some("!")] {
        set_hash(&db, ann.id, no_password).await;
        assert!(!verified(&users, "ann@example.com", PASSWORD).await);
        assert!(!verified(&users, "ann@example.com", "").await);
    }
}
on_every_database!(only_the_password_of_an_account_that_may_sign_in_verifies);

async fn a_weaker_hash_is_replaced_at_sign_in(url: String) {
    let Running {
        db, users, tokens, ..
    } = start(&url).await;
    let ann = register(&users, "ann@example.com").await;

    // One older than the rule of 8 characters too, and one that another application made.
    let bcrypt = "$2y$05$oj6ynSfRzLTytnQuurZ7ceeKsKalke1Mg1uZj2iImVXSjMCIo7rdG";
    for (password, weak) in [
        (PASSWORD, weak_hash(PASSWORD)),
        ("old", weak_hash("old")),
        ("correct horse", bcrypt.to_owned()),
    ] {
        set_hash(&db, ann.id, Some(&weak)).await;
        assert!(!verified(&users, "ann@example.com", OTHER).await);
        assert_eq!(
            stored(&db, ann.id).await.password_hash.unwrap().as_str(),
            weak
        );

        let found = users.verify("ann@example.com", password.to_owned()).await;
        let found = found.unwrap().unwrap();

        let hash = stored(&db, ann.id).await.password_hash.unwrap();
        assert!(hash.as_str().starts_with("$argon2id$v=19$m=19456,t=2,p=1$"));
        assert_eq!(found.password_hash, Some(hash.clone()));
        // What verify gave is what the row holds now.
        users.issue(&tokens, &found).await.unwrap();
        assert!(verified(&users, "ann@example.com", password).await);
        assert_eq!(stored(&db, ann.id).await.password_hash, Some(hash));
    }

    // A sign-in does not fail when the hash cannot be replaced.
    let weak = weak_hash(PASSWORD);
    set_hash(&db, ann.id, Some(&weak)).await;
    refuse_writes(&db, &["UPDATE"]).await;
    assert!(verified(&users, "ann@example.com", PASSWORD).await);
    assert_eq!(
        stored(&db, ann.id).await.password_hash.unwrap().as_str(),
        weak
    );
}
on_every_database!(a_weaker_hash_is_replaced_at_sign_in);

async fn every_change_of_who_may_sign_in_ends_the_sessions(url: String) {
    let Running { users, tokens, .. } = start(&url).await;
    let session = async |user: &member::Model| users.issue(&tokens, user).await.unwrap();
    let other = register(&users, "other@example.com").await;
    let others = session(&other).await;
    let ann = register(&users, "ann@example.com").await;

    let (first, second) = (session(&ann).await, session(&ann).await);
    let changed = users.change_password(&ann, PASSWORD.to_owned(), OTHER.to_owned());
    let ann = changed.await.unwrap();
    assert!(!lives(&tokens, &first).await && !lives(&tokens, &second).await);
    assert!(verified(&users, "ann@example.com", OTHER).await);

    let pair = session(&ann).await;
    let ann = users.set_password(&ann, PASSWORD.to_owned()).await.unwrap();
    assert!(!lives(&tokens, &pair).await);
    let pair = session(&ann).await;
    let ann = users.set_role(&ann, "admin").await.unwrap();
    assert_eq!(ann.role, "admin");
    assert!(!lives(&tokens, &pair).await);
    let pair = session(&ann).await;
    let ann = users.set_email(&ann, "new@example.com").await.unwrap();
    assert!(!lives(&tokens, &pair).await);
    let pair = session(&ann).await;
    let ann = users.disable(&ann).await.unwrap();
    assert!(!lives(&tokens, &pair).await);
    let ann = users.enable(&ann).await.unwrap();
    let pair = session(&ann).await;
    users.delete(&ann).await.unwrap();
    assert!(!lives(&tokens, &pair).await);

    assert!(lives(&tokens, &others).await);
}
on_every_database!(every_change_of_who_may_sign_in_ends_the_sessions);

async fn a_wrong_current_password_changes_nothing_and_ends_nothing(url: String) {
    let Running {
        db, users, tokens, ..
    } = start(&url).await;
    let ann = register(&users, "ann@example.com").await;
    let pair = users.issue(&tokens, &ann).await.unwrap();

    let changed = users.change_password(&ann, OTHER.to_owned(), OTHER.to_owned());
    let refused = changed.await.unwrap_err();

    assert!(refuses_field(&refused, "current_password"), "{refused:?}");
    assert_eq!(stored(&db, ann.id).await.password_hash, ann.password_hash);
    assert!(lives(&tokens, &pair).await);
    // Nor does one of a disabled account.
    users.disable(&ann).await.unwrap();
    let changed = users.change_password(&ann, PASSWORD.to_owned(), OTHER.to_owned());
    assert_eq!(
        changed.await.unwrap_err().status(),
        StatusCode::UNAUTHORIZED
    );
}
on_every_database!(a_wrong_current_password_changes_nothing_and_ends_nothing);

async fn a_change_fails_when_the_sessions_cannot_be_ended(url: String) {
    let Running { db, users, .. } = start(&url).await;
    let ann = register(&users, "ann@example.com").await;
    db.execute_unprepared("DROP TABLE hworks_refresh_tokens")
        .await
        .unwrap();

    let changed = users.change_password(&ann, PASSWORD.to_owned(), OTHER.to_owned());
    changed.await.unwrap_err();
    users
        .set_password(&ann, OTHER.to_owned())
        .await
        .unwrap_err();
    users.set_role(&ann, "admin").await.unwrap_err();
    users.set_email(&ann, "new@example.com").await.unwrap_err();
    assert_eq!(stored(&db, ann.id).await, ann);

    // Disabled and deleted all the same: neither can sign in again.
    users.disable(&ann).await.unwrap_err();
    assert!(stored(&db, ann.id).await.disabled);
    users.delete(&ann).await.unwrap_err();
    assert!(users.find(ann.id).await.unwrap().is_none());
}
on_every_database!(a_change_fails_when_the_sessions_cannot_be_ended);

async fn an_account_that_other_rows_point_to_is_not_deleted(url: String) {
    let Running {
        db, users, tokens, ..
    } = start(&url).await;
    let ann = register(&users, "ann@example.com").await;
    let pair = users.issue(&tokens, &ann).await.unwrap();
    let owned = "CREATE TABLE owned (member_id INTEGER, \
                 FOREIGN KEY (member_id) REFERENCES member (id))";
    db.execute_unprepared(owned).await.unwrap();
    let pointing = format!("INSERT INTO owned VALUES ({})", ann.id);
    db.execute_unprepared(&pointing).await.unwrap();

    let refused = users.delete(&ann).await.unwrap_err();

    assert_eq!(refused.status(), StatusCode::CONFLICT, "{refused:?}");
    assert!(users.find(ann.id).await.unwrap().is_some());
    assert!(lives(&tokens, &pair).await);
    db.execute_unprepared("DROP TABLE owned").await.unwrap();
    users.delete(&ann).await.unwrap();
    // Deleting it again is no error.
    users.delete(&ann).await.unwrap();
}
on_every_database!(an_account_that_other_rows_point_to_is_not_deleted);

// The user was read, or the refresh token redeemed, before the change.
async fn a_sign_in_or_a_refresh_that_races_a_change_leaves_no_session(url: String) {
    let Running { users, tokens, .. } = start(&url).await;
    let read = async |email: &str| {
        register(&users, email).await;
        let found = users.verify(email, PASSWORD.to_owned()).await;
        found.unwrap().unwrap()
    };
    let refused = async |user: &member::Model| {
        let issued = users.issue(&tokens, user).await;
        issued.is_err_and(|error| error.status() == StatusCode::UNAUTHORIZED)
    };

    let ann = read("ann@example.com").await;
    let changed = users.change_password(&ann, PASSWORD.to_owned(), OTHER.to_owned());
    changed.await.unwrap();
    assert!(refused(&ann).await, "a new password");
    let ben = read("ben@example.com").await;
    users.set_role(&ben, "admin").await.unwrap();
    assert!(refused(&ben).await, "a new role");
    let cat = read("cat@example.com").await;
    users.set_email(&cat, "new@example.com").await.unwrap();
    assert!(refused(&cat).await, "a new address");
    let dan = read("dan@example.com").await;
    users.disable(&dan).await.unwrap();
    assert!(refused(&dan).await, "disabled");
    let eve = read("eve@example.com").await;
    users.delete(&eve).await.unwrap();
    assert!(refused(&eve).await, "deleted");

    let fay = read("fay@example.com").await;
    let pair = users.issue(&tokens, &fay).await.unwrap();
    let renewal = tokens.redeem(&renewal(&pair)).await.unwrap();
    let fay = users.set_password(&fay, OTHER.to_owned()).await.unwrap();
    let who = users.principal(&fay).unwrap();
    assert!(renewal.issue(&who).await.is_err());
}
on_every_database!(a_sign_in_or_a_refresh_that_races_a_change_leaves_no_session);

async fn what_happens_while_a_change_is_written_is_undone_or_left_alone(url: String) {
    let app = TestApp::new(app(&url, "hooked")).await;
    let users = Users::<hooked::Entity>::from_services(app.services()).unwrap();
    let tokens = app.service::<Tokens>();
    let new = hooked_row("ann@example.com");
    let ann = users.create(new, PASSWORD.to_owned()).await.unwrap();
    let pairs = Arc::new(Mutex::new(Vec::new()));
    let signs_in = hooked::Meanwhile::SignsIn(Arc::new(tokens.clone()), pairs.clone());

    // A session that begins between ending them and writing the change is ended too.
    hooked::meanwhile([signs_in], async {
        let changed = users.change_password(&ann, PASSWORD.to_owned(), OTHER.to_owned());
        let ann = changed.await.unwrap();
        let ann = users.set_password(&ann, PASSWORD.to_owned()).await.unwrap();
        let ann = users.set_role(&ann, "admin").await.unwrap();
        users.set_email(&ann, "new@example.com").await.unwrap();
    })
    .await;
    let began = std::mem::take(&mut *pairs.lock().unwrap());
    assert_eq!(began.len(), 4);
    for pair in &began {
        assert!(!lives(&tokens, pair).await);
    }

    // A password changed between the check of the old one and the write stays.
    let ann = users.find(ann.id).await.unwrap().unwrap();
    hooked::meanwhile([hooked::Meanwhile::ChangesTheHash("another's")], async {
        let changed = users.change_password(&ann, PASSWORD.to_owned(), OTHER.to_owned());
        let refused = changed.await.unwrap_err();
        assert!(refuses_field(&refused, "current_password"), "{refused:?}");
    })
    .await;
    let now = users.find(ann.id).await.unwrap().unwrap();
    assert_eq!(now.password_hash.unwrap().as_str(), "another's");

    // As is one changed while a weaker hash is being replaced, which fails that sign-in.
    let weak = weak_hash(PASSWORD);
    let db = app.service::<Db>();
    hooked::Entity::update_many()
        .col_expr(hooked::Column::PasswordHash, Expr::value(&weak))
        .exec(&db)
        .await
        .unwrap();
    hooked::meanwhile([hooked::Meanwhile::ChangesTheHash("another's")], async {
        let found = users.verify("new@example.com", PASSWORD.to_owned()).await;
        assert!(found.unwrap().is_none());
    })
    .await;
    let now = users.find(ann.id).await.unwrap().unwrap();
    assert_eq!(now.password_hash.unwrap().as_str(), "another's");

    // Nor does it sign in when the account is disabled meanwhile.
    hooked::Entity::update_many()
        .col_expr(hooked::Column::PasswordHash, Expr::value(&weak))
        .exec(&db)
        .await
        .unwrap();
    hooked::meanwhile([hooked::Meanwhile::Disables], async {
        let found = users.verify("new@example.com", PASSWORD.to_owned()).await;
        assert!(found.unwrap().is_none());
    })
    .await;
}
on_every_database!(what_happens_while_a_change_is_written_is_undone_or_left_alone);

// MySQL and MariaDB write a row and then read it back in a statement of its own: what another
// writes in between is not taken for what was written.
async fn what_another_writes_before_a_row_is_read_back_gets_no_session(url: String) {
    let mut one_connection = ConnectOptions::new(url);
    one_connection.max_connections(1);
    let app = TestApp::new(app(one_connection, "hooked")).await;
    let users = Users::<hooked::Entity>::from_services(app.services()).unwrap();
    let tokens = app.service::<Tokens>();
    let db = app.service::<Db>();
    let new = hooked_row("ann@example.com");
    let ann = users.create(new, PASSWORD.to_owned()).await.unwrap();
    let was = ann.password_hash.clone().unwrap();
    let set = async |hash: &str| {
        hooked::Entity::update_many()
            .col_expr(hooked::Column::PasswordHash, Expr::value(hash))
            .exec(&db)
            .await
            .unwrap();
    };
    let held = async || {
        let now = users.find(ann.id).await.unwrap().unwrap();
        now.password_hash.unwrap().as_str().to_owned()
    };
    let others = "UPDATE hooked_member SET password_hash = 'another''s'";
    let meanwhile = || [hooked::Meanwhile::BeforeReadingBack(db.clone(), others)];
    // Whoever knew the password before the other change gets no session from what they got.
    let no_session = async |user: hooked::Model| {
        assert_ne!(user.password_hash.clone().unwrap().as_str(), "another's");
        let issued = users.issue(&tokens, &user).await;
        assert_eq!(issued.unwrap_err().status(), StatusCode::UNAUTHORIZED);
    };

    set(&weak_hash(PASSWORD)).await;
    let signed_in = users.verify("ann@example.com", PASSWORD.to_owned());
    let found = hooked::meanwhile(meanwhile(), signed_in).await;
    if let Some(user) = found.unwrap() {
        no_session(user).await;
    }
    assert_eq!(held().await, "another's");

    set(was.as_str()).await;
    let changed = users.change_password(&ann, PASSWORD.to_owned(), OTHER.to_owned());
    match hooked::meanwhile(meanwhile(), changed).await {
        Ok(user) => no_session(user).await,
        Err(refused) => assert!(refuses_field(&refused, "current_password"), "{refused:?}"),
    }
    assert_eq!(held().await, "another's");

    let set_anew = users.set_password(&ann, OTHER.to_owned());
    let user = hooked::meanwhile(meanwhile(), set_anew).await;
    no_session(user.unwrap()).await;
    assert_eq!(held().await, "another's");
}
on_every_database!(what_another_writes_before_a_row_is_read_back_gets_no_session);

// `issue` compares a row with what is there now: the row a call returns must not take over what
// another has changed since the user was read.
async fn a_returned_row_gets_no_session_after_another_change(url: String) {
    let Running { users, tokens, .. } = start(&url).await;
    let read = async |email: &str| {
        register(&users, email).await;
        let found = users.verify(email, PASSWORD.to_owned()).await;
        found.unwrap().unwrap()
    };
    let password_changed = async |email: &str| {
        let user = read(email).await;
        users.set_password(&user, OTHER.to_owned()).await.unwrap();
        user
    };
    let refused = async |user: member::Model| {
        let issued = users.issue(&tokens, &user).await;
        issued.is_err_and(|error| error.status() == StatusCode::UNAUTHORIZED)
    };

    let ann = password_changed("ann@example.com").await;
    let row = users.set_email(&ann, "new@example.com").await.unwrap();
    assert_eq!(row.email, "new@example.com");
    assert!(refused(row).await, "set_email");
    let ben = password_changed("ben@example.com").await;
    let row = users.set_role(&ben, "admin").await.unwrap();
    assert_eq!(row.role, "admin");
    assert!(refused(row).await, "set_role");
    let cat = password_changed("cat@example.com").await;
    let row = users.enable(&cat).await.unwrap();
    assert!(refused(row).await, "enable");
    let dan = password_changed("dan@example.com").await;
    let row = users.disable(&dan).await.unwrap();
    assert!(row.disabled);
    let row = users.enable(&row).await.unwrap();
    assert!(refused(row).await, "disable, then enable");

    let eve = read("eve@example.com").await;
    users.set_role(&eve, "admin").await.unwrap();
    let row = users.set_email(&eve, "eve.new@example.com").await.unwrap();
    assert!(refused(row).await, "a new role");
    let fay = read("fay@example.com").await;
    users.set_email(&fay, "fay.new@example.com").await.unwrap();
    let row = users.set_password(&fay, OTHER.to_owned()).await.unwrap();
    assert!(refused(row).await, "a new address");
}
on_every_database!(a_returned_row_gets_no_session_after_another_change);

// The row is written: a session from before that is ended also when the change then fails, or
// when the caller gives up, and shutdown waits until it is.
async fn a_written_change_ends_the_sessions_whatever_follows(url: String) {
    let options = StartOptions {
        background: false,
        testing: true,
    };
    let running = app(&url, "hooked").assemble().start(options).await.unwrap();
    let users = Users::<hooked::Entity>::from_services(running.services()).unwrap();
    let tokens = running.services().get::<Tokens>().unwrap();
    let new = hooked_row("ann@example.com");
    let ann = users.create(new, PASSWORD.to_owned()).await.unwrap();
    let pairs = Arc::new(Mutex::new(Vec::new()));
    let signs_in = hooked::Meanwhile::SignsIn(Arc::new(tokens.clone()), pairs.clone());
    let began = || pairs.lock().unwrap().pop().unwrap();

    let changed = users.set_password(&ann, OTHER.to_owned());
    let during = [signs_in.clone(), hooked::Meanwhile::Fails];
    hooked::meanwhile(during, changed).await.unwrap_err();
    assert!(!lives(&tokens, &began()).await);

    let (written, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let waits = hooked::Meanwhile::Waits(written.clone(), release.clone());
    let changed = users.set_password(&ann, PASSWORD.to_owned());
    // The caller's future is dropped as soon as the row is written.
    tokio::select! {
        _ = hooked::meanwhile([signs_in, waits], changed) => panic!("the write did not wait"),
        () = written.notified() => {}
    }
    let mut shutdown = pin!(running.shutdown());
    let early = timeout(Duration::from_millis(200), &mut shutdown).await;
    assert!(early.is_err(), "shutdown did not wait");
    release.notify_one();
    shutdown.await;

    // The application has closed its database: another looks at what is there.
    let app = TestApp::new(app(&url, "hooked")).await;
    let users = Users::<hooked::Entity>::from_services(app.services()).unwrap();
    assert!(!lives(&app.service::<Tokens>(), &began()).await);
    let found = users.verify("ann@example.com", PASSWORD.to_owned()).await;
    assert!(found.unwrap().is_some(), "the row was written");
}
on_every_database!(a_written_change_ends_the_sessions_whatever_follows);

// The bus ends a chain at 32, also one that goes through a change of an account.
async fn a_change_does_not_start_a_chain_of_the_bus_anew(url: String) {
    let app = app(&url, "hooked").event_handler::<WriteAgain>();
    let app = TestApp::new(app).await;
    let users = Users::<hooked::Entity>::from_services(app.services()).unwrap();
    let new = hooked_row("ann@example.com");
    let ann = users.create(new, PASSWORD.to_owned()).await.unwrap();
    let writes = Arc::new(AtomicUsize::new(0));
    let publishes = hooked::Meanwhile::Publishes(app.bus(), writes.clone());

    let changed = users.set_role(&ann, "admin");
    hooked::meanwhile([publishes], changed).await.unwrap_err();

    assert_eq!(writes.load(Ordering::SeqCst), 33);
}
on_every_database!(a_change_does_not_start_a_chain_of_the_bus_anew);

// A session that could not be ended when the account was disabled does not come back with it.
async fn enabling_an_account_ends_the_sessions_left_from_before(url: String) {
    let Running {
        db, users, tokens, ..
    } = start(&url).await;
    let ann = register(&users, "ann@example.com").await;
    let pair = users.issue(&tokens, &ann).await.unwrap();
    let rename = async |from: &str, to: &str| {
        let statement = format!("ALTER TABLE {from} RENAME TO {to}");
        db.execute_unprepared(&statement).await.unwrap();
    };
    rename("hworks_refresh_tokens", "away").await;
    users.disable(&ann).await.unwrap_err();
    // Nor is it enabled while they cannot be ended.
    users.enable(&ann).await.unwrap_err();
    assert!(stored(&db, ann.id).await.disabled);
    rename("away", "hworks_refresh_tokens").await;

    users.enable(&ann).await.unwrap();

    assert!(!lives(&tokens, &pair).await);
}
on_every_database!(enabling_an_account_ends_the_sessions_left_from_before);

// PostgreSQL fails a query that holds a NUL.
async fn an_address_with_a_control_character_is_no_account(url: String) {
    let Running { db, users, .. } = start(&url).await;
    let ann = register(&users, "ann@example.com").await;

    for email in [
        "a\0nn@example.com",
        "ann\u{7}@example.com",
        "ann\r\n@example.com",
    ] {
        let created = users.create(row(email), PASSWORD.to_owned()).await;
        let refused = created.unwrap_err();
        assert!(refuses_field(&refused, "email"), "{refused:?}");
        let renamed = users.set_email(&ann, email).await.unwrap_err();
        assert!(refuses_field(&renamed, "email"), "{renamed:?}");
        assert!(users.find_by_email(email).await.unwrap().is_none());
        assert!(!verified(&users, email, PASSWORD).await);
    }
    assert_eq!(stored(&db, ann.id).await, ann);
}
on_every_database!(an_address_with_a_control_character_is_no_account);

async fn a_disabled_or_deleted_account_neither_signs_in_nor_refreshes(url: String) {
    let Running { users, tokens, .. } = start(&url).await;
    let ann = register(&users, "ann@example.com").await;
    let ben = register(&users, "ben@example.com").await;
    let who = users.principal(&ann).unwrap();
    let ann = users.disable(&ann).await.unwrap();
    users.delete(&ben).await.unwrap();

    assert!(!verified(&users, "ann@example.com", PASSWORD).await);
    assert!(!verified(&users, "ben@example.com", PASSWORD).await);
    // A session left over, as when ending it had failed.
    for who in [who.clone(), users.principal(&ben).unwrap()] {
        let pair = tokens.issue(&who).await.unwrap();
        let refreshed = users.refresh(&tokens, &renewal(&pair)).await;
        assert_eq!(refreshed.unwrap_err().status(), StatusCode::UNAUTHORIZED);
    }

    users.enable(&ann).await.unwrap();
    assert!(verified(&users, "ann@example.com", PASSWORD).await);
    let pair = tokens.issue(&who).await.unwrap();
    users.refresh(&tokens, &renewal(&pair)).await.unwrap();
}
on_every_database!(a_disabled_or_deleted_account_neither_signs_in_nor_refreshes);

async fn no_password_hash_or_address_reaches_a_log_or_an_error(url: String) {
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    // A second one keeps a line from being marked unwanted by a thread without a subscriber.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _logging = tracing::subscriber::set_default(subscriber);
    let Running {
        app,
        db,
        users,
        tokens,
    } = start(&url).await;
    let ann = register(&users, "ann@example.com").await;
    assert!(verified(&users, "ann@example.com", PASSWORD).await);
    users.issue(&tokens, &ann).await.unwrap();
    set_hash(&db, ann.id, Some("$argon2id$not-one")).await;
    assert!(!verified(&users, "ann@example.com", PASSWORD).await);

    refuse_writes(&db, &["INSERT", "UPDATE"]).await;
    let mut errors = Vec::new();
    let created = users
        .create(row("ben@example.com"), PASSWORD.to_owned())
        .await;
    errors.push(created.unwrap_err());
    let changed = users.set_password(&ann, OTHER.to_owned()).await;
    errors.push(changed.unwrap_err());
    let renamed = users.set_email(&ann, "eve@example.com").await;
    errors.push(renamed.unwrap_err());
    errors.push(users.disable(&ann).await.unwrap_err());
    let body = json!({ "email": "gil@example.com", "password": PASSWORD });
    let answer = app
        .request(Method::POST, "/members")
        .json(&body)
        .send()
        .await;
    assert_eq!(answer.status(), 500);

    for error in &errors {
        let text = format!("{error:?} {error}");
        for secret in ["@example.com", "$argon2", PASSWORD, OTHER] {
            assert!(!text.contains(secret), "{text}");
        }
    }
    // The failed request is in the log, with the database's error by its code.
    let failed = logs.lines_with("answered with error");
    assert!(!failed.is_empty(), "nothing was logged");
    for secret in ["@example.com", "$argon2", PASSWORD, OTHER] {
        assert_eq!(logs.lines_with(secret), Vec::<String>::new());
    }
    // The database did quote them.
    let direct = row("cat@example.com").insert(&db).await;
    let said = direct.unwrap_err().to_string();
    assert!(said.contains("cat@example.com"), "{said}");
}
on_every_database!(no_password_hash_or_address_reaches_a_log_or_an_error);

async fn a_role_of_a_column_of_any_type_is_set_as_that_type(url: String) {
    let app = TestApp::new(app(&url, "ranked")).await;
    let users = Users::<ranked::Entity>::from_services(app.services()).unwrap();
    let new = ranked::ActiveModel {
        email: Set("ann@example.com".to_owned()),
        role: Set(ranked::Role::Member),
        ..Default::default()
    };
    let ann = users.create(new, PASSWORD.to_owned()).await.unwrap();

    let ann = users.set_role(&ann, ranked::Role::Admin).await.unwrap();
    assert_eq!(users.principal(&ann).unwrap().roles(), ["admin"]);
    let ann = users.set_role(&ann, "member").await.unwrap();
    assert_eq!(ann.role, ranked::Role::Member);
    for unknown in [users.set_role(&ann, "boss"), users.set_role(&ann, "")] {
        assert!(refuses_field(&unknown.await.unwrap_err(), "role"));
    }
}
on_every_database!(a_role_of_a_column_of_any_type_is_set_as_that_type);

async fn a_principal_of_another_id_signs_nobody_in(url: String) {
    let app = TestApp::new(app(&url, "renamed")).await;
    let users = Users::<renamed::Entity>::from_services(app.services()).unwrap();
    let new = renamed::ActiveModel {
        email: Set("ann@example.com".to_owned()),
        role: Set("user".to_owned()),
        ..Default::default()
    };
    let ann = users.create(new, PASSWORD.to_owned()).await.unwrap();

    let issued = users.issue(&app.service(), &ann).await;

    assert_eq!(
        issued.unwrap_err().status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
}
on_every_database!(a_principal_of_another_id_signs_nobody_in);

#[test]
fn an_application_that_cannot_keep_accounts_safely_is_refused_at_start() {
    let problems = |app: App| app.assemble().problems().to_vec();
    let without = App::new().without_discovery().endpoint::<SignUp>();
    assert_eq!(
        problems(without),
        [
            "`Users<Entity>`: nothing provides `Db` for the field `db`: add App::database(..) \
             with the database's URL"
        ]
    );

    let app = || App::new().without_discovery().database("sqlite::memory:");
    assert_eq!(
        problems(app().endpoint::<AsShared>()),
        [
            "`Users<Entity>`: `email` of the table `shared_member` is not unique: put \
             #[sea_orm(unique)] on the field, so that no two accounts have one address"
        ]
    );
    assert_eq!(
        problems(app().endpoint::<AsKeyed>()),
        [
            "`Users<Entity>`: `email` is the key of the table `keyed_member`: give the table an \
             id of its own, so that an address can change"
        ]
    );
    assert_eq!(
        problems(app().endpoint::<AsCounted>()),
        [
            "`Users<Entity>`: `disabled` of the table `counted_member` is not a `bool`: no \
             account could sign in"
        ]
    );
    assert_eq!(
        problems(app().endpoint::<AsDoubled>()),
        [
            "`Users<Entity>`: `email` of the table `doubled_member` is named for two of EMAIL, \
             PASSWORD_HASH, ROLE and DISABLED: give each a column of its own"
        ]
    );
    assert_eq!(problems(app().endpoint::<SignUp>()), Vec::<String>::new());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn code_without_a_field_gets_the_store_only_where_one_is_safe() {
    let app = TestApp::new(App::new().without_discovery().database("sqlite::memory:")).await;

    let error = Users::<shared::Entity>::from_services(app.services()).unwrap_err();
    assert!(format!("{error:?}").contains("is not unique"), "{error:?}");
    // Without refresh tokens there are no sessions to end.
    let users = Users::<member::Entity>::from_services(app.services());
    assert!(users.is_ok());
    let none = TestApp::new(App::new().without_discovery()).await;
    let refused = Users::<member::Entity>::from_services(none.services());
    assert!(refused.is_err());
}
