#![forbid(unsafe_code)]
// `App::test_database`: each `TestApp` has a database of its own, which goes with it.
#![cfg(all(feature = "sqlite", feature = "postgres", feature = "mysql"))]

use std::collections::BTreeSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::FutureExt;
use hworks::prelude::*;
use hworks::sea_orm::{Database, DbBackend, Statement};

pub mod note {
    use hworks::sea_orm;
    use hworks::sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "note")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub text: String,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

#[endpoint]
pub struct CountNotes {
    db: Db,
}

impl Endpoint for CountNotes {
    type Request = ();
    type Response = u64;

    fn configure(c: &mut Config<Self>) {
        c.get("/notes/count").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<u64> {
        Ok(note::Entity::find().count(&self.db).await?)
    }
}

fn app() -> App {
    App::new()
        .without_discovery()
        .endpoint::<CountNotes>()
        // Not set: a `TestApp` must not ask for it.
        .database(Env("HWORKS_TEST_NO_SUCH_VARIABLE"))
        .sync_schema("test_database::note")
}

async fn write(db: &Db) {
    let row = note::ActiveModel {
        text: Set("one".to_owned()),
        ..Default::default()
    };
    row.insert(db).await.unwrap();
}

async fn count(db: &Db) -> u64 {
    note::Entity::find().count(db).await.unwrap()
}

async fn database_of(app: &TestApp) -> String {
    let db: Db = app.service();
    let asked = match db.get_database_backend() {
        DbBackend::Postgres => "SELECT CAST(current_database() AS TEXT)",
        _ => "SELECT DATABASE()",
    };
    let asked = Statement::from_string(db.get_database_backend(), asked);
    let row = db.query_one_raw(asked).await.unwrap().unwrap();
    row.try_get_by_index(0).unwrap()
}

async fn databases_of(server: &str) -> BTreeSet<String> {
    let db = Database::connect(server).await.unwrap();
    let asked = match db.get_database_backend() {
        DbBackend::Postgres => "SELECT CAST(datname AS TEXT) FROM pg_database",
        _ => "SELECT CAST(schema_name AS CHAR) FROM information_schema.schemata",
    };
    let asked = Statement::from_string(db.get_database_backend(), asked);
    let rows = db.query_all_raw(asked).await.unwrap();
    rows.iter()
        .map(|row| row.try_get_by_index(0).unwrap())
        .collect()
}

async fn each_has_its_own_and_takes_it_along(server: String) {
    let before = app().test_database(&server);
    let after = App::new()
        .without_discovery()
        .test_database(&server)
        .database("postgres://nobody@127.0.0.1:1/nothing")
        .sync_schema("test_database::note");
    let first = TestApp::new(before).await;
    let second = TestApp::new(after).await;
    let names = [database_of(&first).await, database_of(&second).await];

    write(&first.service()).await;
    assert_eq!(count(&first.service()).await, 1);
    assert_eq!(count(&second.service()).await, 0);
    let there = databases_of(&server).await;
    assert!(names.iter().all(|name| there.contains(name)), "{names:?}");

    // What was cloned from it keeps it.
    let clone = first.clone();
    drop(first);
    assert_eq!(count(&clone.service()).await, 1);
    let router = clone.router();
    drop(clone);
    assert!(databases_of(&server).await.contains(&names[0]));

    // A pool and a transaction that are still open do not.
    let db: Db = second.service();
    write(&db).await;
    let open = db.begin().await.unwrap();
    note::Entity::delete_many().exec(&open).await.unwrap();
    drop(router);
    drop(second);
    let there = databases_of(&server).await;
    assert!(!names.iter().any(|name| there.contains(name)), "{names:?}");
    drop(open);
}

async fn a_failure_leaves_nothing_behind(server: String) {
    // A test that fails.
    let (name, told) = tokio::sync::oneshot::channel();
    let test = async {
        let app = TestApp::new(app().test_database(&server)).await;
        name.send(database_of(&app).await).unwrap();
        panic!("the test failed");
    };
    let failed = AssertUnwindSafe(test).catch_unwind().await;
    assert!(failed.is_err());
    let name = told.await.unwrap();
    assert!(!databases_of(&server).await.contains(&name), "{name}");

    // An application that does not start.
    let (name, told) = std::sync::mpsc::channel();
    let broken = app().test_database(&server).on_start(
        hworks::Phase::AfterServices,
        move |startup| async move {
            let db: Db = startup.get()?;
            let asked = match db.get_database_backend() {
                DbBackend::Postgres => "SELECT CAST(current_database() AS TEXT)",
                _ => "SELECT DATABASE()",
            };
            let asked = Statement::from_string(db.get_database_backend(), asked);
            let row = db.query_one_raw(asked).await?.unwrap();
            name.send(row.try_get_by_index::<String>(0)?)?;
            Err("not today".into())
        },
    );
    let started = AssertUnwindSafe(TestApp::new(broken)).catch_unwind().await;
    assert!(started.is_err());
    let name = told.recv().unwrap();
    assert!(!databases_of(&server).await.contains(&name), "{name}");
}

// Run alone in its process by nextest, and first or not by `cargo test`: the sweep is once a
// process, so this starts one of its own.
async fn what_a_killed_test_left_is_dropped_after_a_day(server: String) {
    const AGAIN: &str = "HWORKS_TEST_SWEEP";
    if let Ok(server) = std::env::var(AGAIN) {
        TestApp::new(app().test_database(server)).await;
        return;
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let days = |days: u64| now.as_secs() - days * 24 * 60 * 60;
    let tag = now.as_nanos() as u64;
    let old = format!("hworks_testapp_{}_{tag:016x}", days(2));
    let new = format!("hworks_testapp_{}_{tag:016x}", days(0));
    let other = format!("hworks_testapp_{}_{tag:016x}_shop", days(2));
    let db = Database::connect(&server).await.unwrap();
    for name in [&old, &new, &other] {
        let create = format!("CREATE DATABASE {name}");
        db.execute_unprepared(&create).await.unwrap();
    }

    let test = std::thread::current().name().unwrap().to_owned();
    let again = std::process::Command::new(std::env::current_exe().unwrap())
        .args([test.as_str(), "--exact", "--include-ignored"])
        .env(AGAIN, &server)
        .output()
        .unwrap();

    let there = databases_of(&server).await;
    for name in [&new, &other] {
        let drop = format!("DROP DATABASE {name}");
        db.execute_unprepared(&drop).await.unwrap();
    }
    assert!(again.status.success(), "{again:?}");
    assert!(!there.contains(&old));
    assert!(there.contains(&new) && there.contains(&other));
}

macro_rules! on_every_server {
    ($($test:ident),*) => {$(
        mod $test {
            #[tokio::test]
            #[ignore = "needs a PostgreSQL server: set HWORKS_TEST_POSTGRES_URL"]
            async fn postgres() {
                super::$test(std::env::var("HWORKS_TEST_POSTGRES_URL").unwrap()).await;
            }

            #[tokio::test]
            #[ignore = "needs a MySQL server: set HWORKS_TEST_MYSQL_URL"]
            async fn mysql() {
                super::$test(std::env::var("HWORKS_TEST_MYSQL_URL").unwrap()).await;
            }

            #[tokio::test]
            #[ignore = "needs a MariaDB server: set HWORKS_TEST_MARIADB_URL"]
            async fn mariadb() {
                super::$test(std::env::var("HWORKS_TEST_MARIADB_URL").unwrap()).await;
            }
        }
    )*};
}
on_every_server!(
    each_has_its_own_and_takes_it_along,
    a_failure_leaves_nothing_behind,
    what_a_killed_test_left_is_dropped_after_a_day
);

#[tokio::test]
async fn in_memory_each_has_its_own_too() {
    let start = || TestApp::new(app().test_database("sqlite::memory:"));
    let (first, second) = (start().await, start().await);

    write(&first.service()).await;

    assert_eq!(count(&first.service()).await, 1);
    assert_eq!(count(&second.service()).await, 0);
}

fn refusal(server: impl Into<hworks::Setting>) -> String {
    let app = app().test_database(server);
    let start = AssertUnwindSafe(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(TestApp::new(app));
    });
    let panic = catch_unwind(start).unwrap_err();
    panic.downcast_ref::<String>().unwrap().clone()
}

#[test]
fn what_is_no_server_is_refused_with_what_to_do() {
    let unset = refusal(Env("HWORKS_TEST_NO_SUCH_VARIABLE"));
    for part in [
        "App::test_database: the environment variable `HWORKS_TEST_NO_SUCH_VARIABLE` is not set",
        "postgres://postgres:password@127.0.0.1/postgres",
        "sqlite::memory:",
    ] {
        assert!(unset.contains(part), "{unset}");
    }
    assert_eq!(unset.matches("App::").count(), 1, "{unset}");

    let file = refusal("sqlite:app.db?mode=rwc");
    assert!(file.contains("shared by all tests"), "{file}");
    let odd = refusal("oracle://ann:s3cret@db/shop");
    assert!(odd.contains("App::test_database: `oracle:`"), "{odd}");
    assert!(!odd.contains("s3cret"), "{odd}");
}

// Only a `TestApp` looks at it.
#[tokio::test]
async fn an_application_that_serves_keeps_its_own() {
    let app = App::new()
        .without_discovery()
        .database("sqlite::memory:")
        .test_database(Env("HWORKS_TEST_NO_SUCH_VARIABLE"));
    let options = hworks::StartOptions::default();
    assert!(app.assemble().start(options).await.is_ok());
}
