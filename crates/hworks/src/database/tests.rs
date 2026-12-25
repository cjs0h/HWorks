use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{Db, has_database};
use crate::app::{App, Phase, Running, StartOptions};
use crate::services::Startup;
use crate::testing::TestApp;
use sea_orm::{ActiveModelTrait, ConnectionTrait, EntityTrait, Set};

#[path = "../../tests/databases/mod.rs"]
mod databases;
use databases::on_every_database;
#[path = "../../tests/databases/logs.rs"]
mod logs;
use logs::Logs;

// The same table as two versions of hworks would know it.
mod records_v1 {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "hworks_test_records")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        #[sea_orm(unique_key = "scope_name")]
        pub scope: String,
        #[sea_orm(unique_key = "scope_name")]
        pub name: String,
        #[sea_orm(unique)]
        pub token: String,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

mod records_v2 {
    use sea_orm::entity::prelude::*;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "hworks_test_records")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        #[sea_orm(unique_key = "scope_name")]
        pub scope: String,
        #[sea_orm(unique_key = "scope_name")]
        pub name: String,
        #[sea_orm(unique)]
        pub token: String,
        #[sea_orm(indexed)]
        pub expires_at: Option<i64>,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

mod app_entities {
    pub mod note {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "note")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
        }

        impl ActiveModelBehavior for ActiveModel {}
    }
}

fn app(url: &str) -> App {
    App::new().without_discovery().database(url)
}

// As `serve` starts an application, unlike a `TestApp`.
async fn serve(app: App) -> Result<Running, String> {
    let options = StartOptions {
        background: false,
        testing: false,
    };
    app.assemble()
        .start(options)
        .await
        .map_err(|error| error.to_string())
}

fn records(app: App) -> App {
    app.own_table::<records_v1::Entity>(|_| true)
}

fn newer_records(app: App) -> App {
    app.own_table::<records_v2::Entity>(|_| true)
}

async fn hworks_tables_are_made_updated_and_looked_for(url: String) {
    let missing = serve(records(app(&url))).await.err().unwrap();
    for part in ["`hworks_test_records`", "cargo hworks migrate"] {
        assert!(missing.contains(part), "{missing}");
    }

    serve(records(app(&url)).migrate_on_start()).await.unwrap();
    let running = serve(records(app(&url))).await.unwrap();
    let db: Db = running.services().get().unwrap();
    let row = |id: &str, name: &str, token: &str| records_v1::ActiveModel {
        id: Set(id.to_owned()),
        scope: Set("s".to_owned()),
        name: Set(name.to_owned()),
        token: Set(token.to_owned()),
    };
    row("a", "first", "t1").insert(&db).await.unwrap();
    // Both kinds of unique key were made.
    assert!(row("b", "first", "t2").insert(&db).await.is_err());
    assert!(row("b", "second", "t1").insert(&db).await.is_err());

    // A newer version needs a column that is not there yet.
    let outdated = serve(newer_records(app(&url))).await.err().unwrap();
    assert!(outdated.contains("cargo hworks migrate"), "{outdated}");

    // A `TestApp` updates the table and keeps the rows, and updating again changes nothing.
    TestApp::new(newer_records(app(&url))).await;
    let test = TestApp::new(newer_records(app(&url))).await;
    let db: Db = test.services().get().unwrap();
    let kept = records_v2::Entity::find_by_id("a")
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((kept.name.as_str(), kept.expires_at), ("first", None));
    assert!(row("c", "first", "t3").insert(&db).await.is_err());
    serve(newer_records(app(&url))).await.unwrap();
}
on_every_database!(hworks_tables_are_made_updated_and_looked_for);

async fn sync_schema_makes_hworks_tables_too(url: String) {
    let entities = "hworks::database::tests::app_entities::*";
    let running = serve(records(app(&url)).sync_schema(entities))
        .await
        .unwrap();
    let db: Db = running.services().get().unwrap();
    for table in ["note", "hworks_test_records"] {
        db.execute_unprepared(&format!("SELECT * FROM {table}"))
            .await
            .unwrap();
    }
}
on_every_database!(sync_schema_makes_hworks_tables_too);

async fn a_table_nothing_needs_is_neither_made_nor_looked_for(url: String) {
    let app = || app(&url).own_table::<records_v1::Entity>(|_| false);
    serve(app()).await.unwrap();
    let test = TestApp::new(app()).await;
    let db: Db = test.services().get().unwrap();
    assert!(records_v1::Entity::find().all(&db).await.is_err());
}
on_every_database!(a_table_nothing_needs_is_neither_made_nor_looked_for);

struct LaterFeature(Arc<AtomicBool>);

impl App {
    fn later_feature(mut self, reached: &Arc<AtomicBool>) -> Self {
        self.extensions_mut().insert(LaterFeature(reached.clone()));
        self
    }
}

// Installed after the database in `app/builtin.rs`, as a feature that needs it at start.
pub(crate) fn install(app: App) -> App {
    let Some(reached) = app
        .extensions()
        .get::<LaterFeature>()
        .map(|feature| feature.0.clone())
    else {
        return app;
    };
    app.on_start(Phase::BeforeServices, move |startup| async move {
        startup.get::<Db>()?.ping().await?;
        reached.store(true, Ordering::SeqCst);
        Ok(())
    })
}

#[tokio::test]
async fn a_later_feature_gets_the_database_whichever_way_the_calls_were_ordered() {
    for database_first in [true, false] {
        let reached = Arc::new(AtomicBool::new(false));
        let app = App::new().without_discovery();
        let app = if database_first {
            app.database("sqlite::memory:").later_feature(&reached)
        } else {
            app.later_feature(&reached).database("sqlite::memory:")
        };
        TestApp::new(app).await;
        assert!(reached.load(Ordering::SeqCst), "{database_first}");
    }
}

fn store(app: App, phase: Phase, name: &'static str, with_database: bool) -> App {
    app.on_start(phase, move |startup: Startup| async move {
        assert_eq!(has_database(&startup, name), with_database);
        Ok(())
    })
}

fn stores(app: App, with_database: bool) -> App {
    let app = store(app, Phase::BeforeServices, "jobs", with_database);
    let app = store(app, Phase::AfterServices, "refresh tokens", with_database);
    store(app, Phase::AfterServices, "jobs", with_database)
}

#[tokio::test]
async fn stores_without_a_database_are_listed_once_at_start() {
    let (logs, _logging) = Logs::capture();

    TestApp::new(stores(App::new().without_discovery(), false)).await;
    let lines = logs.lines_with("survive a restart");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("jobs, refresh tokens;"), "{lines:?}");

    TestApp::new(stores(app("sqlite::memory:"), true)).await;
    assert_eq!(logs.lines_with("survive a restart").len(), 1);
}

// A table whose MySQL variant takes more than a `blob` holds there.
macro_rules! wide_table {
    ($name:ident, $body:literal) => {
        // SeaORM generates more than these queries use.
        #[allow(dead_code)]
        mod $name {
            use sea_orm::entity::prelude::*;

            #[sea_orm::model]
            #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
            #[sea_orm(table_name = "hworks_test_wide")]
            pub struct Model {
                #[sea_orm(primary_key)]
                pub id: i64,
                #[sea_orm(unique, column_type = "VarBinary(StringLen::N(32))")]
                pub hash: Vec<u8>,
                #[sea_orm(column_type = $body)]
                pub body: Vec<u8>,
            }

            impl ActiveModelBehavior for ActiveModel {}
        }
    };
}

wide_table!(wide, "Blob");
wide_table!(wide_mysql, "custom(\"mediumblob\")");

async fn a_table_can_have_types_of_its_own_on_mysql(url: String) {
    let app = || app(&url).own_table_with_mysql::<wide::Entity, wide_mysql::Entity>(|_| true);
    let running = serve(app().migrate_on_start()).await.unwrap();
    let db: Db = running.services().get().unwrap();
    let long = wide::ActiveModel {
        hash: Set(vec![1; 32]),
        body: Set(vec![7; 100_000]),
        ..Default::default()
    };
    long.insert(&db).await.unwrap();

    // Looked at again, the table is as its entity has it.
    let (logs, _logging) = Logs::capture();
    serve(app().migrate_on_start()).await.unwrap();
    assert_eq!(logs.lines_with("HWorks' own tables"), [""; 0]);
}
on_every_database!(a_table_can_have_types_of_its_own_on_mysql);

mod exact {
    use sea_orm::entity::prelude::*;

    use crate::database::tables::ExactText;

    #[sea_orm::model]
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "hworks_test_exact")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub name: ExactText,
        #[sea_orm(unique)]
        pub owner: Option<ExactText>,
    }

    impl ActiveModelBehavior for ActiveModel {}
}

async fn exact_text_is_compared_byte_for_byte(url: String) {
    use sea_orm::QueryFilter;

    use super::tables::ExactText;

    let app = || app(&url).own_table::<exact::Entity>(|_| true);
    let running = serve(app().migrate_on_start()).await.unwrap();
    let db: Db = running.services().get().unwrap();
    // One and the same to MySQL's text comparison.
    let names = ["SyncUrl", "syncurl", "SyncURL", "SyncUrl ", "Sync\u{dc}rl"];
    for name in names {
        let row = exact::ActiveModel {
            name: Set(name.into()),
            owner: Set(Some(name.to_owned().into())),
        };
        exact::Entity::insert(row)
            .exec_without_returning(&db)
            .await
            .unwrap();
    }
    let owners = async |filter| {
        let found = exact::Entity::find().filter(filter).all(&db).await;
        let mut owners: Vec<_> = found
            .unwrap()
            .into_iter()
            .filter_map(|row| row.owner?.into_string())
            .collect();
        owners.sort();
        owners
    };
    for name in names {
        let column = exact::Column::Name;
        assert_eq!(owners(ExactText::is(column, name)).await, [name]);
        let others = owners(ExactText::is_not(column, name)).await;
        assert_eq!(others.len(), names.len() - 1, "{others:?}");
    }
    let two = ExactText::is_in(exact::Column::Owner, ["syncurl", "SyncUrl "]);
    assert_eq!(owners(two).await, ["SyncUrl ", "syncurl"]);

    let (logs, _logging) = Logs::capture();
    serve(app().migrate_on_start()).await.unwrap();
    assert_eq!(logs.lines_with("HWorks' own tables"), [""; 0]);
}
on_every_database!(exact_text_is_compared_byte_for_byte);
