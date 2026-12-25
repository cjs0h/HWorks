#![cfg(feature = "sqlite")]

use hworks::http::StatusCode;
use hworks::prelude::*;
use hworks::sea_orm::sea_query::Index;
use hworks::sea_orm::{ConnectOptions, DbBackend, DbErr, SqlErr, Statement, TransactionError};
use hworks::{Running, StartOptions};
use percent_encoding::percent_decode_str;

mod databases;
use databases::on_every_database;

// The prelude brings the name SeaORM's derives need, so that an application's manifest need not.
#[allow(unused_imports)]
use hworks::prelude::sea_orm as brought_by_the_prelude;

mod entities {
    pub mod user {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "user")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            pub name: String,
            #[sea_orm(unique)]
            pub email: String,
        }

        impl ActiveModelBehavior for ActiveModel {}
    }
}
use entities::user;

mod migrations {
    use sea_orm_migration::prelude::*;

    pub struct Migrator;

    #[async_trait::async_trait]
    impl MigratorTrait for Migrator {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            vec![Box::new(CreateTag)]
        }
    }

    #[derive(DeriveMigrationName)]
    struct CreateTag;

    #[async_trait::async_trait]
    impl MigrationTrait for CreateTag {
        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            manager
                .create_table(
                    Table::create()
                        .table("tag")
                        .col(ColumnDef::new("name").string().not_null().primary_key())
                        .to_owned(),
                )
                .await
        }
    }
}
use migrations::Migrator;

// Reads a table named after what `secret` holds, so that the database's error quotes it.
mod quoting {
    use sea_orm_migration::prelude::*;
    use sea_orm_migration::sea_orm::{DbBackend, Statement};

    pub struct Migrator;

    #[async_trait::async_trait]
    impl MigratorTrait for Migrator {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            vec![Box::new(ReadIt)]
        }
    }

    struct ReadIt;

    impl MigrationName for ReadIt {
        fn name(&self) -> &str {
            "m_read_it"
        }
    }

    #[async_trait::async_trait]
    impl MigrationTrait for ReadIt {
        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            let db = manager.get_connection();
            let statement =
                Statement::from_string(db.get_database_backend(), "SELECT word FROM secret");
            let row = db.query_one_raw(statement).await?;
            let word: String = row.expect("one word").try_get_by_index(0)?;
            // As one name, whatever the word holds.
            let mark = match db.get_database_backend() {
                DbBackend::Postgres => '"',
                _ => '`',
            };
            let name = word.replace(mark, &format!("{mark}{mark}"));
            db.execute_unprepared(&format!("SELECT * FROM {mark}{name}{mark}"))
                .await
                .map(drop)
        }
    }
}

#[service]
struct Accounts {
    db: Db,
}

impl Accounts {
    async fn find(&self, email: &str) -> Result<Option<user::Model>> {
        Ok(user::Entity::find()
            .filter(user::Column::Email.eq(email))
            .one(&self.db)
            .await?)
    }
}

#[request]
struct NewUser {
    name: String,
    email: String,
}

#[response]
struct Saved {
    id: i32,
    name: String,
}

#[endpoint]
struct AddUser {
    db: Db,
}

impl Endpoint for AddUser {
    type Request = NewUser;
    type Response = Created<Saved>;

    fn configure(c: &mut Config<Self>) {
        c.post("/users").allow_anonymous();
    }

    async fn handle(&self, req: NewUser) -> Result<Created<Saved>> {
        let user = user::ActiveModel {
            name: Set(req.name),
            email: Set(req.email),
            ..Default::default()
        }
        .insert(&self.db)
        .await?;
        Ok(Created(Saved {
            id: user.id,
            name: user.name,
        }))
    }
}

#[request]
struct ByEmail {
    email: String,
}

#[endpoint]
struct FindUser {
    accounts: Accounts,
}

impl Endpoint for FindUser {
    type Request = ByEmail;
    type Response = Saved;

    fn configure(c: &mut Config<Self>) {
        c.get("/users/{email}").allow_anonymous();
    }

    async fn handle(&self, req: ByEmail) -> Result<Saved> {
        let user = self.accounts.find(&req.email).await?;
        let user = user.ok_or_else(ApiError::not_found)?;
        Ok(Saved {
            id: user.id,
            name: user.name,
        })
    }
}

fn app(url: &str) -> App {
    App::new().without_discovery().database(url)
}

fn users(url: &str) -> App {
    app(url)
        .sync_schema("database::entities::*")
        .endpoint::<AddUser>()
        .endpoint::<FindUser>()
}

fn ann() -> NewUser {
    NewUser {
        name: "Ann".to_owned(),
        email: "ann@example.com".to_owned(),
    }
}

fn by_email(email: &str) -> ByEmail {
    ByEmail {
        email: email.to_owned(),
    }
}

// As `serve` starts an application, unlike a `TestApp`.
async fn serve(app: App) -> std::result::Result<Running, String> {
    let options = StartOptions {
        background: false,
        testing: false,
    };
    app.assemble()
        .start(options)
        .await
        .map_err(|error| error.to_string())
}

fn database_of(running: &Running) -> Db {
    running.services().get().unwrap()
}

async fn has_table(db: &Db, table: &str) -> bool {
    db.execute_unprepared(&format!("SELECT * FROM {table}"))
        .await
        .is_ok()
}

async fn one_entity_is_created_written_and_read(url: String) {
    let test = TestApp::new(users(&url)).await;
    let saved = test.call::<AddUser>(ann()).await;
    assert_eq!(saved.status(), 201);
    let found = test.call::<FindUser>(by_email("ann@example.com")).await;
    assert_eq!(found.body().name, "Ann");
    assert_eq!(found.body().id, saved.body().id);

    // A database error is a 500 that says nothing about the database.
    let again = test.call::<AddUser>(ann()).await;
    assert_eq!(again.status(), 500);
    let text = again.text().to_lowercase();
    for detail in ["unique", "duplicate", "email", "constraint", "key"] {
        assert!(!text.contains(detail), "{text}");
    }

    // Chosen ones can be answered differently.
    let mapped = users(&url).map_error(|error: DbErr| match error.sql_err() {
        Some(SqlErr::UniqueConstraintViolation(_)) => ApiError::conflict("already registered"),
        _ => ApiError::internal(error),
    });
    let again = TestApp::new(mapped).await.call::<AddUser>(ann()).await;
    assert_eq!(again.status(), 409);
}
on_every_database!(one_entity_is_created_written_and_read);

async fn no_connection_is_a_503_unless_a_mapping_gives_another_answer(url: String) {
    let handed_back = |error: DbErr| match error.sql_err() {
        Some(SqlErr::UniqueConstraintViolation(_)) => ApiError::conflict("already registered"),
        _ => ApiError::internal(error),
    };
    let answered = |status| {
        move |error: DbErr| match error {
            DbErr::ConnectionAcquire(_) | DbErr::Conn(_) => ApiError::new(status, "come back"),
            error => ApiError::internal(error),
        }
    };
    for (what, app, status) in [
        ("no mapping", users(&url), 503),
        ("handed back", users(&url).map_error(handed_back), 503),
        (
            "a 502",
            users(&url).map_error(answered(StatusCode::BAD_GATEWAY)),
            502,
        ),
        (
            "a 500",
            users(&url).map_error(answered(StatusCode::INTERNAL_SERVER_ERROR)),
            500,
        ),
    ] {
        let test = TestApp::new(app).await;
        test.service::<Db>().close_by_ref().await.unwrap();
        let answer = test.call::<FindUser>(by_email("ann@example.com")).await;
        assert_eq!(answer.status(), status, "{what}: {}", answer.text());
    }
}
on_every_database!(no_connection_is_a_503_unless_a_mapping_gives_another_answer);

async fn add_ann(db: &impl ConnectionTrait) -> std::result::Result<(), DbErr> {
    user::ActiveModel {
        name: Set("Ann".to_owned()),
        email: Set("ann@example.com".to_owned()),
        ..Default::default()
    }
    .insert(db)
    .await?;
    Ok(())
}

#[request]
struct How {
    how: String,
}

// Fails in a transaction, in the ways a transaction can.
#[endpoint]
struct Transact {
    db: Db,
}

impl Endpoint for Transact {
    type Request = How;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/transact").allow_anonymous();
    }

    async fn handle(&self, req: How) -> Result<NoContent> {
        match req.how.as_str() {
            "database" => {
                self.db
                    .transaction::<_, (), DbErr>(|transaction| {
                        Box::pin(async move {
                            add_ann(transaction).await?;
                            add_ann(transaction).await
                        })
                    })
                    .await?;
            }
            "closure" => {
                self.db
                    .transaction::<_, (), ApiError>(|transaction| {
                        Box::pin(async move {
                            add_ann(transaction).await?;
                            add_ann(transaction).await?;
                            Ok(())
                        })
                    })
                    .await?;
            }
            "refused" => {
                self.db
                    .transaction::<_, (), ApiError>(|_| {
                        Box::pin(async { Err(ApiError::new(StatusCode::IM_A_TEAPOT, "no")) })
                    })
                    .await?;
            }
            "lost" => {
                let lost = DbErr::Custom("lost".to_owned());
                return Err(TransactionError::<ApiError>::Connection(lost).into());
            }
            _ => {
                let lost = DbErr::Custom("lost".to_owned());
                return Err(TransactionError::<DbErr>::Connection(lost).into());
            }
        }
        Ok(NoContent)
    }
}

fn how(how: &str) -> How {
    How {
        how: how.to_owned(),
    }
}

async fn what_fails_in_a_transaction_is_mapped_like_anything_else(url: String) {
    let app = users(&url)
        .endpoint::<Transact>()
        .map_error(|error: DbErr| match (error.sql_err(), &error) {
            (Some(SqlErr::UniqueConstraintViolation(_)), _) => {
                ApiError::conflict("already registered")
            }
            (_, DbErr::Custom(text)) if text == "lost" => {
                ApiError::new(StatusCode::BAD_GATEWAY, "lost")
            }
            _ => ApiError::internal(error),
        });
    let test = TestApp::new(app).await;
    for (case, status) in [
        ("database", 409),
        ("connection", 502),
        ("lost", 502),
        ("closure", 409),
        ("refused", 418),
    ] {
        let answer = test.call::<Transact>(how(case)).await;
        assert_eq!(answer.status(), status, "{case}: {}", answer.text());
    }
}
on_every_database!(what_fails_in_a_transaction_is_mapped_like_anything_else);

#[derive(Clone)]
struct Seeded;

async fn a_service_factory_gets_the_database_with_its_tables(url: String) {
    // The factory is registered before the database is named, and still gets it.
    let seeded = App::new()
        .without_discovery()
        .service_with(|s| async move {
            let db = s.get::<Db>()?;
            user::ActiveModel {
                name: Set("Seed".to_owned()),
                email: Set("seed@example.com".to_owned()),
                ..Default::default()
            }
            .insert(&db)
            .await?;
            Ok(Seeded)
        })
        .sync_schema("database::entities::*")
        .endpoint::<FindUser>()
        .database(&url);
    let test = TestApp::new(seeded).await;
    let found = test.call::<FindUser>(by_email("seed@example.com")).await;
    assert_eq!(found.body().name, "Seed");
}
on_every_database!(a_service_factory_gets_the_database_with_its_tables);

async fn sync_schema_creates_tables_at_start(url: String) {
    // `user` is a keyword, so SeaORM's quoting is what reaches the table.
    let db = database_of(&serve(app(&url)).await.unwrap());
    assert!(user::Entity::find().all(&db).await.is_err());
    let db = database_of(&serve(users(&url)).await.unwrap());
    assert!(user::Entity::find().all(&db).await.unwrap().is_empty());
}
on_every_database!(sync_schema_creates_tables_at_start);

async fn sync_schema_keeps_a_unique_index_the_entity_does_not_declare(url: String) {
    let db = database_of(&serve(users(&url)).await.unwrap());
    let by_hand = Index::create()
        .name("by_hand")
        .table(user::Entity)
        .col(user::Column::Name)
        .unique()
        .to_owned();
    db.execute(&by_hand).await.unwrap();
    // SeaORM's own sync would drop it here, and fails on PostgreSQL trying to.
    serve(users(&url)).await.unwrap();
    let named = |email: &str| user::ActiveModel {
        name: Set("Ann".to_owned()),
        email: Set(email.to_owned()),
        ..Default::default()
    };
    named("one@example.com").insert(&db).await.unwrap();
    assert!(named("two@example.com").insert(&db).await.is_err());
}
on_every_database!(sync_schema_keeps_a_unique_index_the_entity_does_not_declare);

async fn migrations_run_at_start_only_when_asked(url: String) {
    let migrated = || app(&url).migrations::<Migrator>();
    let db = database_of(&serve(migrated()).await.unwrap());
    assert!(!has_table(&db, "tag").await);
    serve(migrated().migrate_on_start()).await.unwrap();
    assert!(has_table(&db, "tag").await);
    // Applied ones are not applied again.
    serve(migrated().migrate_on_start()).await.unwrap();
}
on_every_database!(migrations_run_at_start_only_when_asked);

async fn a_test_app_brings_its_database_up_to_date(url: String) {
    // Neither sync_schema nor migrate_on_start: a `TestApp` applies the migrations anyway.
    let test = TestApp::new(app(&url).migrations::<Migrator>()).await;
    assert!(has_table(&test.services().get().unwrap(), "tag").await);
}
on_every_database!(a_test_app_brings_its_database_up_to_date);

#[tokio::test]
async fn each_test_app_has_an_in_memory_database_of_its_own_shared_by_its_requests() {
    let one = TestApp::new(users("sqlite::memory:")).await;
    let other = TestApp::new(users("sqlite::memory:")).await;
    assert_eq!(one.call::<AddUser>(ann()).await.status(), 201);
    let missing = other.call::<FindUser>(by_email("ann@example.com")).await;
    assert_eq!(missing.status(), 404);
    let found = tokio::join!(
        one.call::<FindUser>(by_email("ann@example.com")),
        one.call::<FindUser>(by_email("ann@example.com")),
        one.call::<FindUser>(by_email("ann@example.com")),
    );
    for response in [found.0, found.1, found.2] {
        assert_eq!(response.status(), 200);
    }
}

#[tokio::test]
async fn connection_options_set_the_pool_and_the_later_setting_wins() {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(3);
    let test = TestApp::new(app("sqlite:/no-such-folder/app.db").database(options)).await;
    let db: Db = test.services().get().unwrap();
    assert_eq!(
        db.get_sqlite_connection_pool()
            .options()
            .get_max_connections(),
        3
    );
}

#[tokio::test]
async fn hand_written_sql_goes_through_seaorm_or_the_sqlx_pool() {
    let test = TestApp::new(app("sqlite::memory:")).await;
    let db: Db = test.services().get().unwrap();
    db.execute_unprepared("CREATE TABLE n (v INTEGER)")
        .await
        .unwrap();
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO n VALUES (?)",
        [7.into()],
    ))
    .await
    .unwrap();
    let value: i64 = hworks::sea_orm::sqlx::query_scalar("SELECT v FROM n")
        .fetch_one(db.get_sqlite_connection_pool())
        .await
        .unwrap();
    assert_eq!(value, 7);
}

#[test]
fn a_db_field_needs_the_database_setting() {
    let assembled = App::new()
        .without_discovery()
        .endpoint::<AddUser>()
        .endpoint::<FindUser>()
        .assemble();
    let mut problems = assembled.problems().to_vec();
    problems.sort();
    assert_eq!(
        problems,
        [
            "`Accounts`: nothing provides `Db` for the field `db`: add App::database(..) with \
             the database's URL",
            "`AddUser`: nothing provides `Db` for the field `db`: add App::database(..) with \
             the database's URL",
        ]
    );
}

#[test]
fn database_settings_that_cannot_work_are_startup_problems() {
    let assembled = App::new()
        .without_discovery()
        .sync_schema("database::entities::*")
        .migrations::<Migrator>()
        .migrate_on_start()
        .assemble();
    assert_eq!(
        assembled.problems(),
        [
            "App::sync_schema needs a database: add App::database(..) with its URL",
            "App::migrations needs a database: add App::database(..) with its URL",
            "App::migrate_on_start needs a database: add App::database(..) with its URL",
        ]
    );

    let assembled = app("sqlite::memory:")
        .sync_schema("database::entity::*")
        .assemble();
    let problems = assembled.problems();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("App::sync_schema: no entity is in `database::entity::*`"),
        "{problems:?}"
    );
}

#[tokio::test]
async fn an_unset_variable_is_named() {
    let unset = App::new()
        .without_discovery()
        .database(Env("HWORKS_DATABASE_TEST_UNSET"));
    let error = serve(unset).await.err().unwrap();
    let problem = "App::database: the environment variable `HWORKS_DATABASE_TEST_UNSET` is not \
                   set: set it";
    assert!(
        error.contains(problem) && !error.contains("fallback"),
        "{error}"
    );
}

#[tokio::test]
async fn a_url_hworks_cannot_use_is_reported_without_its_password() {
    for (url, says) in [
        (
            "postgres://app:s3cret@[::1/db",
            "the database URL is not valid",
        ),
        ("s3cret", "the database URL is not valid"),
        (
            "redis://app:s3cret@db",
            "`redis:` is not a database HWorks knows",
        ),
        // Unencoded, these characters would move the password into the path and beyond.
        ("postgres://app:12/s3cret@db/app", "an `@` after its host"),
        ("mysql://app:12#s3cret@db/app", "an `@` after its host"),
        ("postgres://app:12?s3cret@db/app", "an `@` after its host"),
        ("postgres://app:p@12/s3cret@db/app", "an `@` after its host"),
    ] {
        let error = serve(app(url)).await.err().unwrap();
        assert!(error.contains("App::database: "), "{error}");
        assert!(error.contains(says), "{error}");
        assert!(!error.contains("s3cret"), "{error}");
    }
}

#[tokio::test]
async fn a_database_that_does_not_answer_stops_the_start() {
    let error = serve(app("sqlite:/no-such-folder/app.db"))
        .await
        .err()
        .unwrap();
    assert!(error.contains("?mode=rwc"), "{error}");

    // A name that does not resolve fails at once; sqlx waits 30 seconds for a refused port.
    let servers = [
        ("postgres", "sslmode=require", cfg!(feature = "postgres")),
        ("mysql", "ssl-mode=REQUIRED", cfg!(feature = "mysql")),
    ];
    for (scheme, mode, _) in servers.into_iter().filter(|(.., compiled)| *compiled) {
        let url = format!("{scheme}://app:s3cret@db.invalid/app?{mode}");
        let error = serve(app(&url)).await.err().unwrap();
        let shown = format!("App::database: cannot connect to {scheme}://db.invalid:");
        assert!(error.contains(&shown), "{error}");
        assert!(
            error.contains("check that the server is running"),
            "{error}"
        );
        assert!(!error.contains("s3cret"), "{error}");
    }

    #[cfg(feature = "postgres")]
    {
        let mut options = ConnectOptions::new("postgres://app:s3cret@127.0.0.1:1/app");
        options.connect_timeout(std::time::Duration::from_millis(500));
        let refused = App::new().without_discovery().database(options);
        let error = serve(refused).await.err().unwrap();
        assert!(
            error.contains("cannot connect to postgres://127.0.0.1:"),
            "{error}"
        );
        assert!(!error.contains("s3cret"), "{error}");
    }
}

#[cfg(not(feature = "postgres"))]
#[tokio::test]
async fn a_url_of_a_driver_that_is_not_compiled_names_the_feature() {
    let error = serve(app("postgres://app:s3cret@db/app"))
        .await
        .err()
        .unwrap();
    assert!(error.contains("add the `postgres` feature"), "{error}");
    assert!(!error.contains("s3cret"), "{error}");
}

// A real server answers, and refuses: the message still keeps the password to itself.
#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn refused_password(variable: &str) {
    let server = std::env::var(variable)
        .unwrap_or_else(|_| panic!("set {variable} to the URL of the test server"));
    let mut wrong = url::Url::parse(&server).unwrap();
    wrong.set_password(Some("wrong-s3cret")).unwrap();
    let error = serve(app(wrong.as_str())).await.err().unwrap();
    let shown = format!(
        "App::database: cannot connect to {}://127.0.0.1:",
        wrong.scheme()
    );
    assert!(error.contains(&shown), "{error}");
    assert!(
        error.contains("the server refused the user or password"),
        "{error}"
    );
    assert!(!error.contains("s3cret"), "{error}");
}

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "needs a PostgreSQL server: set HWORKS_TEST_POSTGRES_URL"]
async fn postgres_refuses_a_wrong_password() {
    refused_password("HWORKS_TEST_POSTGRES_URL").await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
#[ignore = "needs a MySQL server: set HWORKS_TEST_MYSQL_URL"]
async fn mysql_refuses_a_wrong_password() {
    refused_password("HWORKS_TEST_MYSQL_URL").await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
#[ignore = "needs a MariaDB server: set HWORKS_TEST_MARIADB_URL"]
async fn mariadb_refuses_a_wrong_password() {
    refused_password("HWORKS_TEST_MARIADB_URL").await;
}

async fn the_databases_errors_are_quoted_without_what_the_url_holds(url: String) {
    if url.starts_with("sqlite") {
        return;
    }
    let parsed = url::Url::parse(&url).unwrap();
    let password = percent_decode_str(parsed.password().unwrap());
    let password = password.decode_utf8().unwrap();
    let database = parsed.path().trim_start_matches('/');
    let db = hworks::sea_orm::Database::connect(url.as_str())
        .await
        .unwrap();
    db.execute_unprepared("CREATE TABLE secret (word VARCHAR(200))")
        .await
        .unwrap();
    // Bound, as a password may hold a quote.
    let backend = db.get_database_backend();
    let place = if backend == DbBackend::Postgres {
        "$1"
    } else {
        "?"
    };
    let insert = format!("INSERT INTO secret VALUES ({place})");
    let insert = Statement::from_sql_and_values(backend, insert, [password.as_ref().into()]);
    db.execute_raw(insert).await.unwrap();
    let app = app(&url)
        .migrations::<quoting::Migrator>()
        .migrate_on_start();
    let error = serve(app).await.err().unwrap();
    assert!(error.contains("App::migrations: "), "{error}");
    assert!(error.contains("***"), "{error}");
    for quoted in [
        format!("\"{password}\""),
        format!(".{password}'"),
        database.to_owned(),
    ] {
        assert!(!error.contains(&quoted), "{error}");
    }
}
on_every_database!(the_databases_errors_are_quoted_without_what_the_url_holds);
