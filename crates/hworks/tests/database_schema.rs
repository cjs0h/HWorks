// What happens to the database's tables when an application starts.
#![cfg(feature = "sqlite")]

use std::any::Any;
use std::time::Duration;

use hworks::prelude::*;
use hworks::sea_orm::{Database, DbBackend, Statement, TransactionTrait};
use hworks::{Running, StartOptions};

mod databases;
use databases::on_every_database;
#[path = "databases/logs.rs"]
mod logs;
use logs::Logs;

// Two tables that several instances make at once.
mod racing {
    pub mod item {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "item")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            #[sea_orm(indexed)]
            pub name: String,
        }

        impl ActiveModelBehavior for ActiveModel {}
    }

    pub mod label {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "label")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            #[sea_orm(unique)]
            pub text: String,
        }

        impl ActiveModelBehavior for ActiveModel {}
    }
}

// A table a migration makes first, without the column added since.
mod ordered {
    pub mod note {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "note")]
        pub struct Model {
            #[sea_orm(primary_key, auto_increment = false)]
            pub id: i32,
            pub added: Option<String>,
        }

        impl ActiveModelBehavior for ActiveModel {}
    }
}

// Its default reads like a statement that drops something.
mod quoted {
    pub mod remark {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "remark")]
        pub struct Model {
            #[sea_orm(primary_key, auto_increment = false)]
            pub id: i32,
            #[sea_orm(default_value = "how to DROP CONSTRAINT x")]
            pub text: String,
        }

        impl ActiveModelBehavior for ActiveModel {}
    }
}

mod stamped {
    pub mod visit {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "visit")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            pub came: DateTimeUtc,
            pub left_at: Option<DateTime>,
        }

        impl ActiveModelBehavior for ActiveModel {}
    }
}

// Every column type the generator writes, as `make resource` writes an entity: on MySQL and
// MariaDB a time is a `datetime(6)`.
macro_rules! generated {
    ($($time:tt)*) => {
        pub mod author {
            use sea_orm::entity::prelude::*;

            #[sea_orm::model]
            #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
            #[sea_orm(table_name = "author")]
            pub struct Model {
                #[sea_orm(primary_key)]
                pub id: i32,
                #[sea_orm(unique)]
                pub name: String,
            }

            impl ActiveModelBehavior for ActiveModel {}
        }

        pub mod thing {
            use sea_orm::entity::prelude::*;

            #[sea_orm::model]
            #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
            #[sea_orm(table_name = "thing", rename_all = "camelCase")]
            pub struct Model {
                #[sea_orm(primary_key, column_name = "Number")]
                pub id: i32,
                #[sea_orm(unique_key = "entry")]
                pub a: String,
                #[sea_orm(unique)]
                pub b: Option<String>,
                #[sea_orm(column_type = "Text")]
                pub notes: String,
                #[sea_orm(column_type = "Text")]
                pub more: Option<String>,
                #[sea_orm(unique_key = "entry", default_value = 7)]
                pub e: i32,
                #[sea_orm(unique)]
                pub f: Option<i32>,
                #[sea_orm(indexed)]
                pub g: i64,
                #[sea_orm(unique)]
                pub g2: Option<i64>,
                pub h: Option<f64>,
                #[sea_orm(column_type = "Decimal(Some((16, 4)))")]
                pub i: Decimal,
                #[sea_orm(column_type = "Decimal(Some((10, 2)))", default_value = 0)]
                pub amount_due: Decimal,
                pub k: bool,
                #[sea_orm(default_value = true)]
                pub k2: Option<bool>,
                pub l: Uuid,
                #[sea_orm(unique)]
                pub m: Option<Uuid>,
                $($time)*
                pub n: DateTimeUtc,
                $($time)*
                #[sea_orm(unique)]
                pub o: Option<DateTimeUtc>,
                pub p: Date,
                #[sea_orm(unique)]
                pub q: Option<Date>,
                pub r: Json,
                pub s: Option<Json>,
                #[sea_orm(column_type = "String(StringLen::N(254))", unique)]
                pub t: String,
                #[sea_orm(column_type = "String(StringLen::N(2048))")]
                pub v: String,
                #[sea_orm(column_type = "String(StringLen::N(768))", unique)]
                pub w: Option<String>,
                #[sea_orm(column_type = "String(StringLen::N(12))", default_value = "open")]
                pub state: String,
                #[sea_orm(unique)]
                pub owner_id: i32,
                #[sea_orm(belongs_to, relation_enum = "Owner", from = "owner_id", to = "id")]
                pub owner: BelongsTo<super::author::Entity>,
                pub editor_id: Option<i32>,
                #[sea_orm(belongs_to, relation_enum = "Editor", from = "editor_id", to = "id")]
                pub editor: BelongsTo<Option<super::author::Entity>>,
                $($time)*
                pub created_at: DateTimeUtc,
            }

            impl ActiveModelBehavior for ActiveModel {}
        }
    };
}

// Unlike code written out, what a macro of this file writes is warned of when unused.
#[allow(dead_code)]
mod generated {
    pub mod plain {
        generated!();
    }

    pub mod mysql {
        generated!(#[sea_orm(column_type = "custom(\"datetime(6)\")")]);
    }
}

// A book has an author and, by two columns, a slot.
mod linked {
    pub mod author {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "author")]
        pub struct Model {
            #[sea_orm(primary_key, auto_increment = false)]
            pub id: i32,
        }

        impl ActiveModelBehavior for ActiveModel {}
    }

    pub mod slot {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "slot")]
        pub struct Model {
            #[sea_orm(primary_key, auto_increment = false)]
            pub room: i32,
            #[sea_orm(primary_key, auto_increment = false)]
            pub place: i32,
        }

        impl ActiveModelBehavior for ActiveModel {}
    }

    pub mod book {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "book")]
        pub struct Model {
            #[sea_orm(primary_key, auto_increment = false)]
            pub id: i32,
            pub author_id: i32,
            #[sea_orm(belongs_to, from = "author_id", to = "id")]
            pub author: BelongsTo<super::author::Entity>,
            pub room: i32,
            pub place: i32,
            #[sea_orm(belongs_to, from = "(room, place)", to = "(room, place)")]
            pub slot: BelongsTo<super::slot::Entity>,
        }

        impl ActiveModelBehavior for ActiveModel {}
    }
}

// One table as two versions of an application know it.
mod earlier {
    pub mod part {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "part")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            pub name: String,
            pub note: Option<String>,
            pub count: i32,
            #[sea_orm(unique)]
            pub code: String,
        }

        impl ActiveModelBehavior for ActiveModel {}
    }
}

mod later {
    pub mod part {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "part")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            pub name: i64,
            pub note: String,
            pub code: String,
        }

        impl ActiveModelBehavior for ActiveModel {}
    }
}

// An enum that gains a variant in the middle.
mod few_moods {
    pub mod person {
        use sea_orm::entity::prelude::*;

        #[derive(Debug, Clone, PartialEq, Eq, EnumIter, DeriveActiveEnum)]
        #[sea_orm(rs_type = "String", db_type = "Enum", enum_name = "mood")]
        pub enum Mood {
            #[sea_orm(string_value = "glad")]
            Glad,
            #[sea_orm(string_value = "cross")]
            Cross,
        }

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "person")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            pub mood: Mood,
        }

        impl ActiveModelBehavior for ActiveModel {}
    }
}

mod more_moods {
    pub mod person {
        use sea_orm::entity::prelude::*;

        #[derive(Debug, Clone, PartialEq, Eq, EnumIter, DeriveActiveEnum)]
        #[sea_orm(rs_type = "String", db_type = "Enum", enum_name = "mood")]
        pub enum Mood {
            #[sea_orm(string_value = "glad")]
            Glad,
            #[sea_orm(string_value = "tired")]
            Tired,
            #[sea_orm(string_value = "cross")]
            Cross,
        }

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "person")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            pub mood: Mood,
        }

        impl ActiveModelBehavior for ActiveModel {}
    }
}

// Every kind of column, to see that none of them looks changed afterwards.
mod rich {
    pub mod thing {
        use sea_orm::entity::prelude::*;

        #[derive(Debug, Clone, PartialEq, Eq, EnumIter, DeriveActiveEnum)]
        #[sea_orm(rs_type = "String", db_type = "Enum", enum_name = "colour")]
        pub enum Colour {
            #[sea_orm(string_value = "red")]
            Red,
            #[sea_orm(string_value = "NOT NULL, DEFAULT")]
            Odd,
        }

        #[derive(Debug, Clone, PartialEq, Eq, EnumIter, DeriveActiveEnum)]
        #[sea_orm(rs_type = "String", db_type = "String(StringLen::N(10))")]
        pub enum Size {
            #[sea_orm(string_value = "s")]
            Small,
        }

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
        #[sea_orm(table_name = "thing")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i64,
            pub flag: bool,
            pub tiny: i8,
            pub small: i16,
            pub int: i32,
            pub big: i64,
            pub unsigned: u32,
            pub real: f32,
            pub double: f64,
            pub text: String,
            #[sea_orm(column_type = "Text")]
            pub long: String,
            #[sea_orm(column_type = "String(StringLen::N(10))")]
            pub short: Option<String>,
            #[sea_orm(column_type = "Char(Some(3))")]
            pub code: String,
            pub bytes: Vec<u8>,
            #[sea_orm(column_type = "Binary(16)")]
            pub key: Vec<u8>,
            #[sea_orm(column_type = "VarBinary(StringLen::N(32))")]
            pub var: Option<Vec<u8>>,
            #[sea_orm(column_type = "Timestamp")]
            pub at: String,
            #[sea_orm(column_type = "TimestampWithTimeZone")]
            pub zoned: String,
            #[sea_orm(column_type = "DateTime")]
            pub dt: String,
            #[sea_orm(column_type = "Date")]
            pub day: String,
            #[sea_orm(column_type = "Time")]
            pub time: String,
            #[sea_orm(column_type = "Decimal(Some((10, 2)))")]
            pub price: String,
            #[sea_orm(column_type = "Uuid")]
            pub uuid: String,
            #[sea_orm(column_type = "Json")]
            pub json: String,
            #[sea_orm(column_type = "JsonBinary")]
            pub jsonb: String,
            pub colour: Colour,
            pub size: Size,
            #[sea_orm(default_value = 7, unique)]
            pub seven: i32,
            #[sea_orm(column_type = "Timestamp", default_expr = "Expr::current_timestamp()")]
            pub made: String,
            #[sea_orm(indexed)]
            pub note: Option<String>,
        }

        impl ActiveModelBehavior for ActiveModel {}
    }

    pub mod pair {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "pair")]
        pub struct Model {
            #[sea_orm(primary_key, auto_increment = false)]
            pub left: i32,
            #[sea_orm(primary_key, auto_increment = false)]
            pub right: String,
        }

        impl ActiveModelBehavior for ActiveModel {}
    }
}

// Adds ten to the only account: applied twice, the balance shows it.
mod credit {
    use sea_orm_migration::prelude::*;

    pub struct Migrator;

    #[async_trait::async_trait]
    impl MigratorTrait for Migrator {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            vec![Box::new(AddTen)]
        }
    }

    struct AddTen;

    impl MigrationName for AddTen {
        fn name(&self) -> &str {
            "m_add_ten"
        }
    }

    #[async_trait::async_trait]
    impl MigrationTrait for AddTen {
        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            manager
                .get_connection()
                .execute_unprepared("UPDATE account SET credit = credit + 10")
                .await
                .map(drop)
        }
    }
}

// Two migrations, the first of which makes `note` as it was before.
mod two_steps {
    use sea_orm_migration::prelude::*;

    pub struct Migrator;

    #[async_trait::async_trait]
    impl MigratorTrait for Migrator {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            vec![Box::new(CreateNote), Box::new(CreateTag)]
        }
    }

    pub struct CreateNote;

    impl MigrationName for CreateNote {
        fn name(&self) -> &str {
            "m_create_note"
        }
    }

    #[async_trait::async_trait]
    impl MigrationTrait for CreateNote {
        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            manager
                .get_connection()
                .execute_unprepared("CREATE TABLE note (id INTEGER NOT NULL PRIMARY KEY)")
                .await
                .map(drop)
        }
    }

    struct CreateTag;

    impl MigrationName for CreateTag {
        fn name(&self) -> &str {
            "m_create_tag"
        }
    }

    #[async_trait::async_trait]
    impl MigrationTrait for CreateTag {
        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            manager
                .get_connection()
                .execute_unprepared("CREATE TABLE tag (name INTEGER)")
                .await
                .map(drop)
        }
    }
}

// The first of `two_steps` alone, as the release before it has.
mod first_step {
    use sea_orm_migration::prelude::*;

    pub struct Migrator;

    #[async_trait::async_trait]
    impl MigratorTrait for Migrator {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            vec![Box::new(super::two_steps::CreateNote)]
        }
    }
}

// The first of `two_steps` and another second one.
mod forked {
    use sea_orm_migration::prelude::*;

    pub struct Migrator;

    #[async_trait::async_trait]
    impl MigratorTrait for Migrator {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            vec![
                Box::new(super::two_steps::CreateNote),
                Box::new(CreateOther),
            ]
        }
    }

    struct CreateOther;

    impl MigrationName for CreateOther {
        fn name(&self) -> &str {
            "m_create_other"
        }
    }

    #[async_trait::async_trait]
    impl MigrationTrait for CreateOther {
        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            manager
                .get_connection()
                .execute_unprepared("CREATE TABLE other (n INTEGER)")
                .await
                .map(drop)
        }
    }
}

// Adds ten as `credit` does, in a statement that the server takes six seconds over.
mod slow_credit {
    use hworks::sea_orm::DbBackend;
    use sea_orm_migration::prelude::*;

    pub struct Migrator;

    #[async_trait::async_trait]
    impl MigratorTrait for Migrator {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            vec![Box::new(AddTen)]
        }
    }

    struct AddTen;

    impl MigrationName for AddTen {
        fn name(&self) -> &str {
            "m_slowly_add_ten"
        }
    }

    #[async_trait::async_trait]
    impl MigrationTrait for AddTen {
        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            let db = manager.get_connection();
            let sql = match db.get_database_backend() {
                DbBackend::Postgres => {
                    "UPDATE account SET credit = credit + 10 + (SELECT 0 FROM pg_sleep(6))"
                }
                _ => "UPDATE account SET credit = credit + 10 + SLEEP(6)",
            };
            db.execute_unprepared(sql).await.map(drop)
        }
    }
}

// Adds ten as `credit` does, after a pause between two statements outside any transaction.
mod late_credit {
    use std::time::Duration;

    use sea_orm_migration::prelude::*;

    pub struct Migrator;

    #[async_trait::async_trait]
    impl MigratorTrait for Migrator {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            vec![Box::new(AddTen)]
        }
    }

    struct AddTen;

    impl MigrationName for AddTen {
        fn name(&self) -> &str {
            "m_add_ten_late"
        }
    }

    #[async_trait::async_trait]
    impl MigrationTrait for AddTen {
        fn use_transaction(&self) -> Option<bool> {
            Some(false)
        }

        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            let db = manager.get_connection();
            db.execute_unprepared("SELECT 1").await?;
            tokio::time::sleep(Duration::from_secs(4)).await;
            db.execute_unprepared("UPDATE account SET credit = credit + 10")
                .await
                .map(drop)
        }
    }
}

// Changes the schema and then opens a transaction, which on MySQL has ended with the change.
mod table_then_transaction {
    use hworks::sea_orm::TransactionTrait;
    use sea_orm_migration::prelude::*;

    pub struct Migrator;

    #[async_trait::async_trait]
    impl MigratorTrait for Migrator {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            vec![Box::new(Filled)]
        }
    }

    struct Filled;

    impl MigrationName for Filled {
        fn name(&self) -> &str {
            "m_filled"
        }
    }

    #[async_trait::async_trait]
    impl MigrationTrait for Filled {
        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            let db = manager.get_connection();
            db.execute_unprepared("CREATE TABLE filled (v INTEGER)")
                .await?;
            let transaction = db.begin().await?;
            transaction
                .execute_unprepared("INSERT INTO filled VALUES (1)")
                .await?;
            transaction.commit().await
        }
    }
}

// Each way a migration can meet the transaction that its change to the schema ended.
mod ended {
    use hworks::sea_orm::TransactionTrait;
    use sea_orm_migration::prelude::*;

    pub struct Migrator<const WAY: u8>;

    #[async_trait::async_trait]
    impl<const WAY: u8> MigratorTrait for Migrator<WAY> {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            vec![Box::new(Ends(WAY, None))]
        }
    }

    // Commits a change of its own, which opting out allows.
    pub struct Alone;

    #[async_trait::async_trait]
    impl MigratorTrait for Alone {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            vec![Box::new(Ends(1, Some(false)))]
        }
    }

    struct Ends(u8, Option<bool>);

    impl MigrationName for Ends {
        fn name(&self) -> &str {
            "m_ends"
        }
    }

    #[async_trait::async_trait]
    impl MigrationTrait for Ends {
        fn use_transaction(&self) -> Option<bool> {
            self.1
        }

        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            const MAKE: &str = "CREATE TABLE t (v INTEGER)";
            const FILL: &str = "INSERT INTO t VALUES (1)";
            let db = manager.get_connection();
            match self.0 {
                0 => {
                    db.execute_unprepared(MAKE).await?;
                    return db.begin().await?.commit().await;
                }
                8 => {
                    let made = db.transaction::<_, (), DbErr>(|transaction| {
                        Box::pin(
                            async move { transaction.execute_unprepared(MAKE).await.map(drop) },
                        )
                    });
                    return made.await.map_err(|error| DbErr::Custom(error.to_string()));
                }
                _ => {}
            }
            let transaction = db.begin().await?;
            transaction.execute_unprepared(MAKE).await?;
            match self.0 {
                1 => transaction.commit().await,
                2 => transaction.rollback().await,
                3 => {
                    drop(transaction);
                    db.execute_unprepared(FILL).await.map(drop)
                }
                4 => Err(DbErr::Custom("the migration's own".to_owned())),
                5 => {
                    drop(transaction);
                    Ok(())
                }
                6 => {
                    let _ = transaction.commit().await;
                    Ok(())
                }
                _ => {
                    transaction.begin().await?.commit().await?;
                    transaction.commit().await
                }
            }
        }
    }
}

// Writes down what its session's limits are.
mod limits {
    use hworks::sea_orm::DbBackend;
    use sea_orm_migration::prelude::*;

    pub struct Once;

    #[async_trait::async_trait]
    impl MigratorTrait for Once {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            vec![Box::new(Record("m_first"))]
        }
    }

    pub struct Twice;

    #[async_trait::async_trait]
    impl MigratorTrait for Twice {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            vec![Box::new(Record("m_first")), Box::new(Record("m_second"))]
        }
    }

    struct Record(&'static str);

    impl MigrationName for Record {
        fn name(&self) -> &str {
            self.0
        }
    }

    #[async_trait::async_trait]
    impl MigrationTrait for Record {
        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            let db = manager.get_connection();
            let sql = match db.get_database_backend() {
                DbBackend::Postgres => {
                    "INSERT INTO seen SELECT concat_ws(' ', \
                     current_setting('idle_session_timeout'), \
                     current_setting('tcp_keepalives_idle'), \
                     current_setting('tcp_keepalives_interval'), \
                     current_setting('tcp_keepalives_count'))"
                }
                _ => "INSERT INTO seen SELECT CONCAT(@@SESSION.wait_timeout)",
            };
            db.execute_unprepared(sql).await.map(drop)
        }
    }
}

// A migration that never ends.
mod stuck {
    use std::time::Duration;

    use sea_orm_migration::prelude::*;

    pub struct Migrator;

    #[async_trait::async_trait]
    impl MigratorTrait for Migrator {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            vec![Box::new(Wait)]
        }
    }

    struct Wait;

    impl MigrationName for Wait {
        fn name(&self) -> &str {
            "m_never_ends"
        }
    }

    #[async_trait::async_trait]
    impl MigrationTrait for Wait {
        async fn up(&self, _: &SchemaManager) -> Result<(), DbErr> {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            Ok(())
        }
    }
}

mod queued {
    use hworks::prelude::*;

    #[command]
    pub struct Ping;

    #[command_handler]
    pub struct PingHandler;

    impl CommandHandler for PingHandler {
        type Command = Ping;

        async fn handle(&self, _: Ping) -> Result<()> {
            Ok(())
        }
    }
}

// PostgreSQL builds such an index outside any transaction, once every older snapshot is gone.
mod concurrent {
    use sea_orm_migration::prelude::*;

    pub struct Migrator;

    #[async_trait::async_trait]
    impl MigratorTrait for Migrator {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            vec![Box::new(AddIndex)]
        }
    }

    struct AddIndex;

    impl MigrationName for AddIndex {
        fn name(&self) -> &str {
            "m_add_index"
        }
    }

    #[async_trait::async_trait]
    impl MigrationTrait for AddIndex {
        fn use_transaction(&self) -> Option<bool> {
            Some(false)
        }

        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            let db = manager.get_connection();
            db.execute_unprepared("CREATE TABLE big (n INTEGER)")
                .await?;
            db.execute_unprepared("CREATE INDEX CONCURRENTLY big_n ON big (n)")
                .await
                .map(drop)
        }
    }
}

fn app(url: &str) -> App {
    App::new().without_discovery().database(url)
}

// As `serve` starts an application, unlike a `TestApp`.
async fn serve(app: App) -> std::result::Result<Running, String> {
    let options = StartOptions {
        background: false,
        testing: false,
    };
    // No start here takes long: one that hangs fails its test, not the whole run.
    let start = app.assemble().start(options);
    let started = tokio::time::timeout(Duration::from_secs(60), start).await;
    started
        .expect("the start hung")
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

async fn number(db: &Db, sql: &str) -> i32 {
    let statement = Statement::from_string(db.get_database_backend(), sql);
    let row = db.query_one_raw(statement).await.unwrap().unwrap();
    row.try_get_by_index(0).unwrap()
}

// Starts that many instances of `app` at the same moment.
async fn together(instances: usize, app: impl Fn() -> App) -> Vec<Option<String>> {
    let starts: Vec<_> = (0..instances).map(|_| tokio::spawn(serve(app()))).collect();
    let mut failures = Vec::new();
    for start in starts {
        failures.push(start.await.unwrap().err());
    }
    failures
}

async fn instances_that_start_together_apply_a_migration_once(url: String) {
    let db = Database::connect(url.as_str()).await.unwrap();
    for round in 0..10 {
        for sql in [
            "CREATE TABLE account (credit INTEGER)",
            "INSERT INTO account VALUES (100)",
            // The table of applied migrations is there from earlier releases.
            "CREATE TABLE seaql_migrations (version VARCHAR(255) NOT NULL PRIMARY KEY, \
             applied_at BIGINT NOT NULL)",
        ] {
            db.execute_unprepared(sql).await.unwrap();
        }
        let failures = together(2, || {
            app(&url)
                .migrations::<credit::Migrator>()
                .migrate_on_start()
        })
        .await;
        assert_eq!(failures, [None, None], "round {round}");
        assert_eq!(
            number(&db, "SELECT credit FROM account").await,
            110,
            "round {round}"
        );
        for sql in ["DROP TABLE account", "DROP TABLE seaql_migrations"] {
            db.execute_unprepared(sql).await.unwrap();
        }
    }
}
on_every_database!(instances_that_start_together_apply_a_migration_once);

async fn instances_that_start_together_make_the_tables_of_an_empty_database(url: String) {
    let db = Database::connect(url.as_str()).await.unwrap();
    for round in 0..10 {
        let failures = together(4, || {
            app(&url)
                // What can be queued needs hworks' own table of jobs.
                .command_handler::<queued::PingHandler>()
                .sync_schema("database_schema::racing::*")
                .migrate_on_start()
        })
        .await;
        assert_eq!(failures, [None, None, None, None], "round {round}");
        for table in ["item", "label", "hworks_jobs"] {
            let drop = format!("DROP TABLE {table}");
            db.execute_unprepared(&drop).await.unwrap();
        }
    }
}
on_every_database!(instances_that_start_together_make_the_tables_of_an_empty_database);

// Takes the lock hworks takes for its schema work, as another instance would, until dropped.
async fn hold_the_lock(url: &str) -> Box<dyn Any + Send> {
    use hworks::sea_orm::sqlx;
    #[allow(unused_imports)]
    use sqlx::Connection;

    match url.split(':').next().unwrap() {
        #[cfg(feature = "postgres")]
        "postgres" => {
            let mut connection = sqlx::PgConnection::connect(url).await.unwrap();
            sqlx::query("SELECT pg_advisory_lock($1)")
                .bind(0x6877_6f72_6b73_i64)
                .execute(&mut connection)
                .await
                .unwrap();
            Box::new(connection)
        }
        #[cfg(feature = "mysql")]
        "mysql" => {
            let mut connection = sqlx::MySqlConnection::connect(url).await.unwrap();
            let taken: Option<i64> =
                sqlx::query_scalar("SELECT GET_LOCK(LEFT(CONCAT('hworks:', DATABASE()), 64), 10)")
                    .fetch_one(&mut connection)
                    .await
                    .unwrap();
            assert_eq!(taken, Some(1));
            Box::new(connection)
        }
        _ => {
            let path = url.strip_prefix("sqlite:").unwrap();
            let path = path.split('?').next().unwrap();
            let file = std::fs::File::create(format!("{path}.hworks-lock")).unwrap();
            file.lock().unwrap();
            Box::new(file)
        }
    }
}

// Dropping the holder is what dying does: the lock is not given back by hand.
async fn a_start_waits_for_the_lock_and_gets_it_when_its_holder_dies(url: String) {
    let (logs, _logging) = Logs::capture();
    let holder = hold_the_lock(&url).await;
    let start = tokio::spawn(serve(
        app(&url)
            .migrations::<two_steps::Migrator>()
            .migrate_on_start(),
    ));
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!start.is_finished(), "{:?}", start.await.unwrap().err());
    drop(holder);
    let db = database_of(&start.await.unwrap().unwrap());
    assert!(has_table(&db, "tag").await);
    let waiting = logs.lines_with("waiting for another instance");
    assert_eq!(waiting.len(), 1, "{waiting:?}");
}
on_every_database!(a_start_waits_for_the_lock_and_gets_it_when_its_holder_dies);

async fn migrations_run_before_the_sync(url: String) {
    let test = TestApp::new(
        app(&url)
            .sync_schema("database_schema::ordered::*")
            .migrations::<two_steps::Migrator>(),
    )
    .await;
    let db: Db = test.services().get().unwrap();
    ordered::note::ActiveModel {
        id: Set(1),
        added: Set(Some("after".to_owned())),
    }
    .insert(&db)
    .await
    .unwrap();
}
on_every_database!(migrations_run_before_the_sync);

// `book` has keys to the other two, which all but SQLite want to be there first.
async fn every_sync_schema_counts_in_any_order(url: String) {
    let app = || {
        app(&url)
            .sync_schema("database_schema::linked::book")
            .sync_schema("database_schema::linked::author")
            .sync_schema("database_schema::linked::slot")
            .sync_schema("database_schema::racing::*")
    };
    let db = database_of(&serve(app()).await.unwrap());
    for table in ["book", "author", "slot", "item", "label"] {
        assert!(has_table(&db, table).await, "{table}");
    }
    let (logs, _logging) = Logs::capture();
    serve(app()).await.unwrap();
    assert_eq!(logs.lines_with("App::sync_schema"), [""; 0]);
}
on_every_database!(every_sync_schema_counts_in_any_order);

async fn pending_migrations_keep_the_sync_from_running(url: String) {
    let (logs, _logging) = Logs::capture();
    let app = || {
        app(&url)
            .sync_schema("database_schema::racing::*")
            .migrations::<two_steps::Migrator>()
    };
    let db = database_of(&serve(app()).await.unwrap());
    assert!(!has_table(&db, "item").await, "the sync ran");
    let lines = logs.lines_with("pending");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("2 migrations are pending"), "{lines:?}");
    assert!(lines[0].contains("`cargo hworks migrate`"), "{lines:?}");

    serve(app().migrate_on_start()).await.unwrap();
    assert!(has_table(&db, "item").await);
    // With nothing pending, a plain start syncs again.
    db.execute_unprepared("DROP TABLE item").await.unwrap();
    serve(app()).await.unwrap();
    assert!(has_table(&db, "item").await);
}
on_every_database!(pending_migrations_keep_the_sync_from_running);

async fn a_default_that_reads_like_a_drop_is_no_drop(url: String) {
    let db = database_of(
        &serve(app(&url).sync_schema("database_schema::quoted::*"))
            .await
            .unwrap(),
    );
    db.execute_unprepared("INSERT INTO remark (id) VALUES (1)")
        .await
        .unwrap();
    let remark = quoted::remark::Entity::find_by_id(1)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(remark.text, "how to DROP CONSTRAINT x");
}
on_every_database!(a_default_that_reads_like_a_drop_is_no_drop);

async fn what_the_sync_leaves_alone_is_logged_line_by_line(url: String) {
    let db = database_of(
        &serve(app(&url).sync_schema("database_schema::earlier::*"))
            .await
            .unwrap(),
    );
    let (logs, _logging) = Logs::capture();
    serve(app(&url).sync_schema("database_schema::later::*"))
        .await
        .unwrap();
    let lines = logs.lines_with("App::sync_schema");
    assert_eq!(lines.len(), 4, "{lines:#?}");
    // SQLite names such a constraint itself, and SeaORM does not try to drop it.
    let unique = if db.get_database_backend() == DbBackend::Sqlite {
        ["`code` of `part`", "unique"]
    } else {
        ["DROP ", "part"]
    };
    for parts in [
        ["column `part`.`name` is", "varchar"],
        ["column `part`.`note`", "NULL"],
        ["column `part`.`count`", "not in the entity"],
        unique,
    ] {
        assert!(
            lines
                .iter()
                .any(|line| parts.iter().all(|part| line.contains(part))),
            "{parts:?} in {lines:#?}"
        );
    }
    // And nothing was changed.
    let part = |id: i32| earlier::part::ActiveModel {
        id: Set(id),
        name: Set("a".to_owned()),
        note: Set(None),
        count: Set(1),
        code: Set("same".to_owned()),
    };
    part(1).insert(&db).await.unwrap();
    assert!(part(2).insert(&db).await.is_err());
}
on_every_database!(what_the_sync_leaves_alone_is_logged_line_by_line);

async fn a_new_enum_variant_is_taken_in(url: String) {
    let few = || app(&url).sync_schema("database_schema::few_moods::*");
    let more = || app(&url).sync_schema("database_schema::more_moods::*");
    serve(few()).await.unwrap();
    let (logs, _logging) = Logs::capture();
    let db = database_of(&serve(more()).await.unwrap());
    serve(more()).await.unwrap();
    let tired = more_moods::person::ActiveModel {
        mood: Set(more_moods::person::Mood::Tired),
        ..Default::default()
    }
    .insert(&db)
    .await;
    // MySQL keeps an enum in its column, which the sync leaves alone and says so.
    if db.get_database_backend() == DbBackend::MySql {
        assert!(tired.is_err());
        assert!(
            !logs
                .lines_with("App::sync_schema: column `person`.`mood`")
                .is_empty()
        );
    } else {
        tired.unwrap();
        assert_eq!(logs.lines_with("App::sync_schema"), [""; 0]);
    }

    // A variant taken away stays in the database, and the log says so.
    serve(few()).await.unwrap();
    if db.get_database_backend() == DbBackend::Postgres {
        let lines = logs.lines_with("type `mood`");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("`tired`"), "{lines:?}");
    }
}
on_every_database!(a_new_enum_variant_is_taken_in);

async fn a_synced_table_does_not_look_changed_afterwards(url: String) {
    let rich = || app(&url).sync_schema("database_schema::rich::*");
    serve(rich()).await.unwrap();
    let (logs, _logging) = Logs::capture();
    serve(rich()).await.unwrap();
    assert_eq!(logs.lines_with("App::sync_schema"), [""; 0]);
}
on_every_database!(a_synced_table_does_not_look_changed_afterwards);

// The generator writes a `datetime(6)` for a time, which keeps its microseconds.
async fn a_datetime_6_column_is_no_difference_to_the_sync(url: String) {
    if !url.starts_with("mysql") {
        return;
    }
    let db = Database::connect(url.as_str()).await.unwrap();
    let table = "CREATE TABLE visit (id INT NOT NULL AUTO_INCREMENT PRIMARY KEY, \
                 came DATETIME(6) NOT NULL, left_at DATETIME(6) NULL)";
    db.execute_unprepared(table).await.unwrap();
    let synced = || app(&url).sync_schema("database_schema::stamped::*");
    let (logs, _logging) = Logs::capture();
    serve(synced()).await.unwrap();
    assert_eq!(logs.lines_with("App::sync_schema"), [""; 0]);

    // Without the microseconds, or of another kind, a column is not what the entity asks.
    let other = "ALTER TABLE visit MODIFY came DATETIME NOT NULL, MODIFY left_at DATE NULL";
    db.execute_unprepared(other).await.unwrap();
    serve(synced()).await.unwrap();
    let lines = logs.lines_with("App::sync_schema");
    assert_eq!(lines.len(), 2, "{lines:#?}");
    for (line, part) in lines.iter().zip([
        "column `visit`.`came` is `datetime` in the database",
        "column `visit`.`left_at` is `date` in the database",
    ]) {
        assert!(line.contains(part), "{lines:#?}");
    }
}
on_every_database!(a_datetime_6_column_is_no_difference_to_the_sync);

async fn no_column_of_a_generated_entity_is_warned_of(url: String) {
    let entities = if url.starts_with("mysql") {
        "database_schema::generated::mysql::*"
    } else {
        "database_schema::generated::plain::*"
    };
    let synced = || app(&url).sync_schema(entities);
    serve(synced()).await.unwrap();
    let (logs, _logging) = Logs::capture();
    let db = database_of(&serve(synced()).await.unwrap());
    // Both what SeaORM's sync and what `App::sync_schema` says of a schema has "sync" in it.
    assert_eq!(logs.lines_with("sync"), [""; 0]);

    // A column that does differ is still said, where a `bool` or a `json` is asked too.
    let postgres = url.starts_with("postgres");
    let small = if postgres { "SMALLINT" } else { "TINYINT" };
    let long = if postgres { "TEXT" } else { "LONGTEXT" };
    let others = [("more", "INTEGER"), ("k2", small), ("s", long)];
    // On one connection: another of SQLite's can still have the column that was dropped.
    let changes = db.begin().await.unwrap();
    for (column, kind) in others {
        for change in [
            format!("ALTER TABLE thing DROP COLUMN {column}"),
            format!("ALTER TABLE thing ADD COLUMN {column} {kind}"),
        ] {
            changes.execute_unprepared(&change).await.unwrap();
        }
    }
    changes.commit().await.unwrap();
    serve(synced()).await.unwrap();
    let lines = logs.lines_with("sync");
    assert_eq!(lines.len(), others.len(), "{lines:#?}");
    for (column, _) in others {
        let said = format!("App::sync_schema: column `thing`.`{column}` is");
        assert!(lines.iter().any(|l| l.contains(&said)), "{lines:#?}");
    }
}
on_every_database!(no_column_of_a_generated_entity_is_warned_of);

// Tables made without the key of a book to its author, and with the one to its slot under a
// name of the database's.
async fn a_foreign_key_a_table_lacks_is_added_or_named(url: String) {
    let db = Database::connect(url.as_str()).await.unwrap();
    let sqlite = url.starts_with("sqlite");
    // SQLite keeps no columns for a key that names none: it points to the primary key.
    let slot = if sqlite { "slot" } else { "slot (room, place)" };
    let book = format!(
        "CREATE TABLE book (id INTEGER NOT NULL PRIMARY KEY, author_id INTEGER NOT NULL, \
         room INTEGER NOT NULL, place INTEGER NOT NULL, \
         FOREIGN KEY (room, place) REFERENCES {slot})"
    );
    for table in [
        "CREATE TABLE author (id INTEGER NOT NULL PRIMARY KEY)",
        "CREATE TABLE slot (room INTEGER NOT NULL, place INTEGER NOT NULL, \
         PRIMARY KEY (room, place))",
        &book,
    ] {
        db.execute_unprepared(table).await.unwrap();
    }
    let (logs, _logging) = Logs::capture();
    for starts in 1..=2 {
        serve(app(&url).sync_schema("database_schema::linked::*"))
            .await
            .unwrap();
        let lines = logs.lines_with("sync");
        // Once at each start.
        assert_eq!(lines.len(), if sqlite { starts } else { 0 }, "{lines:#?}");
        let said = "App::sync_schema: `book` has no foreign key (`author_id`) to `author` \
                    (`id`), which SQLite cannot add";
        assert!(lines.iter().all(|line| line.contains(said)), "{lines:#?}");
    }
    if sqlite {
        return;
    }
    // Each key is there once.
    let current = if url.starts_with("postgres") {
        "current_schema()"
    } else {
        "DATABASE()"
    };
    let keys = format!(
        "SELECT constraint_name FROM information_schema.table_constraints WHERE table_schema = \
         {current} AND table_name = 'book' AND constraint_type = 'FOREIGN KEY'"
    );
    let keys = Statement::from_string(db.get_database_backend(), keys);
    assert_eq!(db.query_all_raw(keys).await.unwrap().len(), 2);
}
on_every_database!(a_foreign_key_a_table_lacks_is_added_or_named);

async fn each_migration_is_logged_as_it_starts_and_ends(url: String) {
    let (logs, _logging) = Logs::capture();
    let app = app(&url)
        .migrations::<two_steps::Migrator>()
        .migrate_on_start();
    serve(app).await.unwrap();
    let lines = logs.lines_with("migration `");
    let steps = [
        "applying migration `m_create_note`",
        "applied migration `m_create_note`",
        "applying migration `m_create_tag`",
        "applied migration `m_create_tag`",
    ];
    assert_eq!(lines.len(), steps.len(), "{lines:#?}");
    for (line, step) in lines.iter().zip(steps) {
        assert!(line.contains(step), "{lines:#?}");
    }
}
on_every_database!(each_migration_is_logged_as_it_starts_and_ends);

async fn schema_work_at_start_has_a_time_limit(url: String) {
    let limited = |app: App| {
        serve(
            app.migrate_on_start()
                .schema_timeout(Duration::from_secs(1)),
        )
    };
    let holder = hold_the_lock(&url).await;
    let start = limited(app(&url).migrations::<two_steps::Migrator>());
    let error = start.await.err().unwrap();
    for part in [
        "waiting for another instance",
        "App::schema_timeout",
        "`cargo hworks migrate`",
    ] {
        assert!(error.contains(part), "{error}");
    }
    drop(holder);

    let start = limited(app(&url).migrations::<stuck::Migrator>());
    let error = start.await.err().unwrap();
    assert!(
        error.contains("applying migration `m_never_ends`"),
        "{error}"
    );
}
on_every_database!(schema_work_at_start_has_a_time_limit);

async fn waiting_instances_do_not_block_a_concurrent_index(url: String) {
    if !url.starts_with("postgres") {
        return;
    }
    let failures = together(3, || {
        app(&url)
            .migrations::<concurrent::Migrator>()
            .migrate_on_start()
            // A waiting call for the lock would make this run out.
            .schema_timeout(Duration::from_secs(30))
    })
    .await;
    assert_eq!(failures, [None, None, None]);
}
on_every_database!(waiting_instances_do_not_block_a_concurrent_index);

// A database with one account, of 100.
async fn account(url: &str) -> Db {
    let db = Database::connect(url).await.unwrap();
    for sql in [
        "CREATE TABLE account (credit INTEGER)",
        "INSERT INTO account VALUES (100)",
    ] {
        db.execute_unprepared(sql).await.unwrap();
    }
    db
}

fn slow(url: &str, limit: u64) -> App {
    app(url)
        .migrations::<slow_credit::Migrator>()
        .migrate_on_start()
        .schema_timeout(Duration::from_secs(limit))
}

// The server goes on with the statement of a start that is cut off: by the end of its process
// first, by the time limit then. Neither it nor a later start may add the ten twice.
async fn a_migration_that_is_cut_off_is_applied_once(url: String) {
    if url.starts_with("sqlite") {
        return;
    }
    let db = account(&url).await;
    // A process that is killed drops its tasks and connections at once.
    let process = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    process.spawn(serve(slow(&url, 60)));
    tokio::time::sleep(Duration::from_secs(4)).await;
    process.shutdown_background();

    let error = serve(slow(&url, 5)).await.err().unwrap();
    assert!(
        error.contains("applying migration `m_slowly_add_ten`"),
        "{error}"
    );
    serve(slow(&url, 60)).await.unwrap();
    assert_eq!(number(&db, "SELECT credit FROM account").await, 110);
}
on_every_database!(a_migration_that_is_cut_off_is_applied_once);

// Ends the session that holds hworks' lock, as a failover or an operator may.
async fn end_the_lock_holder(db: &Db) {
    let backend = db.get_database_backend();
    let sql = match backend {
        DbBackend::Postgres => {
            "SELECT pg_terminate_backend(pid) FROM pg_locks WHERE locktype = 'advisory' \
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database())"
        }
        _ => "SELECT CAST(IS_USED_LOCK(LEFT(CONCAT('hworks:', DATABASE()), 64)) AS SIGNED)",
    };
    let statement = Statement::from_string(backend, sql);
    let row = db.query_one_raw(statement).await.unwrap();
    let row = row.expect("a session holds the lock");
    if backend == DbBackend::MySql {
        let id: i64 = row.try_get_by_index(0).expect("a session holds the lock");
        db.execute_unprepared(&format!("KILL {id}")).await.unwrap();
    }
}

// Between two statements, where a new session would take over unnoticed.
async fn a_start_that_loses_its_session_stops(url: String) {
    if url.starts_with("sqlite") {
        return;
    }
    let db = account(&url).await;
    let late = || {
        app(&url)
            .migrations::<late_credit::Migrator>()
            .migrate_on_start()
    };
    let first = tokio::spawn(serve(late()));
    tokio::time::sleep(Duration::from_secs(2)).await;
    end_the_lock_holder(&db).await;
    let (first, second) = tokio::join!(first, serve(late()));
    let why = first.unwrap().err().expect("it went on without its lock");
    assert!(
        why.contains("the database session of the schema work was lost"),
        "{why}"
    );
    assert_eq!(why.matches("HWorks cannot start").count(), 1, "{why}");
    second.unwrap();
    assert_eq!(number(&db, "SELECT credit FROM account").await, 110);
}
on_every_database!(a_start_that_loses_its_session_stops);

// An application's pool settings are for its own connections: the schema work keeps one session
// for as long as it takes, set up as they are.
async fn the_session_of_the_schema_work_is_not_recycled(url: String) {
    if url.starts_with("sqlite") {
        return;
    }
    let db = account(&url).await;
    let second = Duration::from_secs(1);
    let mut options = sea_orm::ConnectOptions::new(url.as_str());
    options
        .min_connections(3)
        .idle_timeout(second)
        .max_lifetime(second);
    if url.starts_with("postgres") {
        db.execute_unprepared("CREATE SCHEMA side").await.unwrap();
        options.set_schema_search_path("side,public");
    }
    let app = App::new()
        .without_discovery()
        .database(options)
        .migrations::<late_credit::Migrator>()
        .migrate_on_start();
    serve(app).await.unwrap();
    assert_eq!(number(&db, "SELECT credit FROM account").await, 110);
    if url.starts_with("postgres") {
        let there = "SELECT CAST(COUNT(*) AS integer) FROM pg_tables \
                     WHERE schemaname = 'side' AND tablename = 'seaql_migrations'";
        assert_eq!(number(&db, there).await, 1);
    }
}
on_every_database!(the_session_of_the_schema_work_is_not_recycled);

// The message says what to change, as the driver's own does not.
async fn a_transaction_after_a_schema_change_is_explained(url: String) {
    let app = app(&url)
        .migrations::<table_then_transaction::Migrator>()
        .migrate_on_start();
    match serve(app).await {
        Ok(_) => assert!(url.starts_with("sqlite") || url.starts_with("postgres")),
        Err(why) => {
            assert!(why.contains("`use_transaction`"), "{why}");
            assert!(!why.contains("was lost"), "{why}");
        }
    }
}
on_every_database!(a_transaction_after_a_schema_change_is_explained);

fn ended<const WAY: u8>(url: &str) -> App {
    app(url)
        .migrations::<ended::Migrator<WAY>>()
        .migrate_on_start()
}

// MySQL and MariaDB commit at a change to the schema, under whatever transaction it is in.
async fn every_way_a_schema_change_ends_the_transaction_is_explained(url: String) {
    if !url.starts_with("mysql") {
        return;
    }
    let db = Database::connect(url.as_str()).await.unwrap();
    let ways: [fn(&str) -> App; 9] = [
        ended::<0>, ended::<1>, ended::<2>, ended::<3>, ended::<4>, ended::<5>, ended::<6>,
        ended::<7>, ended::<8>,
    ];
    for (way, ends) in ways.into_iter().enumerate() {
        let error = serve(ends(&url)).await.err().unwrap_or_default();
        let advice = "`use_transaction` to return `Some(false)`";
        assert!(error.contains(advice), "{way}: {error}");
        assert!(!error.contains("was lost"), "{way}: {error}");
        // What it changed stays, which those databases cannot undo.
        db.execute_unprepared("DROP TABLE t").await.unwrap();
    }
    let alone = app(&url).migrations::<ended::Alone>().migrate_on_start();
    serve(alone).await.unwrap();
    assert!(has_table(&db, "t").await);
}
on_every_database!(every_way_a_schema_change_ends_the_transaction_is_explained);

// An application's own options, with a hook that resets its sessions as they are given back and
// leaves them read-only.
fn resetting(url: &str) -> sea_orm::ConnectOptions {
    #[allow(unused_imports)]
    use hworks::sea_orm::sqlx;

    let mut options = sea_orm::ConnectOptions::new(url);
    options.max_connections(2);
    macro_rules! hook {
        ($map:ident, $($statement:literal),+) => {
            options.$map(|pool| {
                pool.after_release(|connection, _| {
                    Box::pin(async move {
                        $(sqlx::query($statement).execute(&mut *connection).await?;)+
                        Ok(true)
                    })
                })
            });
        };
    }
    match url.split(':').next().unwrap() {
        #[cfg(feature = "postgres")]
        "postgres" => {
            hook!(
                map_sqlx_postgres_pool_opts,
                "SELECT pg_advisory_unlock_all()",
                "SET default_transaction_read_only = on"
            );
        }
        #[cfg(feature = "mysql")]
        "mysql" => {
            hook!(
                map_sqlx_mysql_pool_opts,
                "DO RELEASE_ALL_LOCKS()",
                "SET SESSION TRANSACTION READ ONLY"
            );
        }
        _ => {
            hook!(map_sqlx_sqlite_pool_opts, "PRAGMA query_only = ON");
        }
    }
    options
}

// Run on the session of the schema work, the hook would drop its lock, and the work done on the
// application's connections would find them read-only.
async fn the_applications_hooks_do_not_reach_the_schema_work(url: String) {
    let db = account(&url).await;
    let hooked = || {
        App::new()
            .without_discovery()
            .database(resetting(&url))
            .migrations::<late_credit::Migrator>()
            .sync_schema("database_schema::racing::*")
            .command_handler::<queued::PingHandler>()
            .migrate_on_start()
    };
    let failures = together(3, hooked).await;
    assert_eq!(failures, [None, None, None]);
    assert_eq!(number(&db, "SELECT credit FROM account").await, 110);
    for table in ["item", "hworks_jobs"] {
        assert!(has_table(&db, table).await, "{table}");
    }
}
on_every_database!(the_applications_hooks_do_not_reach_the_schema_work);

// The id of the session that holds hworks' lock, where the database has sessions.
async fn lock_holder(db: &Db) -> String {
    let sql = match db.get_database_backend() {
        DbBackend::Postgres => {
            "SELECT CAST(pid AS VARCHAR) FROM pg_locks WHERE locktype = 'advisory' AND database \
             = (SELECT oid FROM pg_database WHERE datname = current_database())"
        }
        DbBackend::MySql => {
            "SELECT CAST(IS_USED_LOCK(LEFT(CONCAT('hworks:', DATABASE()), 64)) AS CHAR)"
        }
        _ => return String::new(),
    };
    let statement = Statement::from_string(db.get_database_backend(), sql);
    let row = db.query_one_raw(statement).await.unwrap().unwrap();
    row.try_get_by_index(0).unwrap()
}

// A start that waits says so, and again while it still does, with who holds the lock where the
// database can tell, and what ends that.
async fn a_start_that_waits_says_who_holds_the_lock(url: String) {
    let db = Database::connect(url.as_str()).await.unwrap();
    let holder = hold_the_lock(&url).await;
    let id = lock_holder(&db).await;
    let (logs, _logging) = Logs::capture();
    let waiting = app(&url)
        .migrations::<two_steps::Migrator>()
        .migrate_on_start()
        .schema_timeout(Duration::from_secs(31));
    let error = serve(waiting).await.err().unwrap();
    let remedy = match url.split(':').next().unwrap() {
        "postgres" => format!("end it with `SELECT pg_terminate_backend({id})`"),
        "mysql" => format!("end it with `KILL {id}`"),
        _ => "the lock file beside the database: if it is stuck, stop it".to_owned(),
    };
    assert!(error.contains(&remedy), "{error}");
    let said = logs.lines_with("waiting for another instance");
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(said.iter().all(|line| line.contains(&remedy)), "{said:?}");
    // It asks a few times a second, not as fast as it can.
    let asked = logs.lines_with("summary=\"SELECT CASE").len()
        + logs.lines_with("summary=\"SELECT GET_LOCK").len();
    assert!(
        url.starts_with("sqlite") || (20..200).contains(&asked),
        "{asked}"
    );
    drop(holder);
}
on_every_database!(a_start_that_waits_says_who_holds_the_lock);

// Not ended for being idle between statements, and ended once its machine is gone.
async fn the_session_of_the_schema_work_has_its_limits(url: String) {
    if url.starts_with("sqlite") {
        return;
    }
    let db = Database::connect(url.as_str()).await.unwrap();
    db.execute_unprepared("CREATE TABLE seen (limits VARCHAR(100))")
        .await
        .unwrap();
    let postgres = db.get_database_backend() == DbBackend::Postgres;
    if postgres {
        let name = url.rsplit('/').next().unwrap();
        let idle = format!("ALTER DATABASE {name} SET idle_session_timeout = '1min'");
        db.execute_unprepared(&idle).await.unwrap();
    }
    // A short time limit leaves MySQL's idle limit at five minutes.
    let once = app(&url)
        .migrations::<limits::Once>()
        .migrate_on_start()
        .schema_timeout(Duration::from_secs(60));
    serve(once).await.unwrap();
    let twice = app(&url)
        .migrations::<limits::Twice>()
        .migrate_on_start()
        .schema_timeout(Duration::from_secs(900));
    serve(twice).await.unwrap();

    let statement = Statement::from_string(db.get_database_backend(), "SELECT limits FROM seen");
    let seen: Vec<String> = db
        .query_all_raw(statement)
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get_by_index(0).unwrap())
        .collect();
    if postgres {
        // Over TCP, as the test server is reached: a socket has no keepalives.
        assert_eq!(seen, ["0 30 10 6", "0 30 10 6"]);
    } else {
        assert_eq!(seen, ["300", "900"]);
    }
}
on_every_database!(the_session_of_the_schema_work_has_its_limits);

// As after a release is rolled back, and as after two branches made a migration each.
async fn an_older_release_starts_on_a_newer_database(url: String) {
    let newer = app(&url)
        .migrations::<two_steps::Migrator>()
        .migrate_on_start();
    let db = database_of(&serve(newer).await.unwrap());
    let older = || {
        app(&url)
            .migrations::<first_step::Migrator>()
            .sync_schema("database_schema::racing::*")
    };
    let (logs, _logging) = Logs::capture();
    serve(older().migrate_on_start()).await.unwrap();
    serve(older()).await.unwrap();
    let warnings = logs.lines_with("does not: `m_create_tag`, so App::sync_schema does not run");
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(!has_table(&db, "item").await);

    let forked = app(&url)
        .migrations::<forked::Migrator>()
        .migrate_on_start();
    let error = serve(forked).await.err().unwrap();
    for part in [
        "does not: `m_create_tag`",
        "lacks some",
        "`m_create_other`",
        "start a release that has them all, or revert",
    ] {
        assert!(error.contains(part), "{error}");
    }
    assert!(!has_table(&db, "other").await);
}
on_every_database!(an_older_release_starts_on_a_newer_database);

#[cfg(unix)]
#[tokio::test]
async fn the_lock_file_is_not_reached_through_a_link() {
    databases::run(databases::Engine::Sqlite, |url| async move {
        let file = url.strip_prefix("sqlite:").unwrap();
        let file = file.split('?').next().unwrap();
        let (link, target) = (format!("{file}.hworks-lock"), format!("{file}.elsewhere"));
        std::os::unix::fs::symlink(&target, &link).unwrap();
        for existing in [false, true] {
            if existing {
                std::fs::write(&target, "").unwrap();
            }
            let app = app(&url)
                .migrations::<two_steps::Migrator>()
                .migrate_on_start();
            let error = serve(app).await.err().unwrap_or_default();
            assert!(error.contains("it is a link"), "{existing}: {error}");
            assert_eq!(std::path::Path::new(&target).exists(), existing);
        }
        std::fs::remove_file(target).unwrap();
    })
    .await;
}
