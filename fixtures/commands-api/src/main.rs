#![forbid(unsafe_code)]

use std::time::Duration;

use hworks::RefreshTokens;
use hworks::prelude::*;

mod entities {
    pub mod note {
        use sea_orm::entity::prelude::*;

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
}
use entities::note;

mod migrations {
    use sea_orm_migration::prelude::*;

    pub struct Migrator;

    #[async_trait::async_trait]
    impl MigratorTrait for Migrator {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            vec![Box::new(CreateAudit)]
        }
    }

    #[derive(DeriveMigrationName)]
    struct CreateAudit;

    #[async_trait::async_trait]
    impl MigrationTrait for CreateAudit {
        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            manager
                .create_table(
                    Table::create()
                        .table("audit")
                        .col(ColumnDef::new("id").integer().not_null().primary_key())
                        .to_owned(),
                )
                .await
        }
    }
}

// Made from a setting of its own, so a command that ran the factory would fail without it.
#[derive(Clone)]
struct Mailer(String);

#[response]
struct Note {
    id: i32,
    text: String,
}

impl From<note::Model> for Note {
    fn from(note: note::Model) -> Self {
        Self {
            id: note.id,
            text: note.text,
        }
    }
}

// Work for the job queue and for the bus, which a command must not start.
#[command(name = "note.mail")]
struct Mail {
    text: String,
}

#[command_handler]
struct MailHandler;

impl CommandHandler for MailHandler {
    type Command = Mail;

    async fn handle(&self, mail: Mail) -> Result<()> {
        println!("mailing {} bytes", mail.text.len());
        Ok(())
    }
}

#[event(name = "note.sent")]
struct NoteSent {
    id: i32,
}

#[event_handler]
struct OnNoteSent;

impl EventHandler for OnNoteSent {
    type Event = NoteSent;

    async fn handle(&self, sent: &NoteSent) -> Result<()> {
        println!("sent note {}", sent.id);
        Ok(())
    }
}

#[request]
struct SendNoteRequest {
    #[validate(length(min = 1, max = 200))]
    text: String,
}

#[endpoint]
struct SendNote {
    db: Db,
    mailer: Mailer,
    jobs: Jobs,
    bus: Bus,
}

impl Endpoint for SendNote {
    type Request = SendNoteRequest;
    type Response = Created<Note>;

    fn configure(c: &mut Config<Self>) {
        c.post("/notes").summary("Send a note").idempotent();
    }

    async fn handle(&self, req: SendNoteRequest) -> Result<Created<Note>> {
        let note = note::ActiveModel {
            text: Set(format!("{} via {}", req.text, self.mailer.0)),
            ..Default::default()
        }
        .insert(&self.db)
        .await?;
        let text = note.text.clone();
        self.jobs.enqueue(Mail { text }).await?;
        self.bus.publish(NoteSent { id: note.id }).await?;
        Ok(Created(note.into()))
    }
}

#[endpoint]
struct ListNotes {
    db: Db,
}

impl Endpoint for ListNotes {
    type Request = ();
    type Response = Vec<Note>;

    fn configure(c: &mut Config<Self>) {
        c.get("/notes")
            .version(1)
            .allow_anonymous()
            .throttle(100, Duration::from_secs(60));
    }

    async fn handle(&self, _: ()) -> Result<Vec<Note>> {
        let notes = note::Entity::find().all(&self.db).await?;
        Ok(notes.into_iter().map(Note::from).collect())
    }
}

#[response]
struct NoteCount {
    count: usize,
}

#[endpoint]
struct CountNotes {
    db: Db,
}

impl Endpoint for CountNotes {
    type Request = ();
    type Response = NoteCount;

    fn configure(c: &mut Config<Self>) {
        c.get("/notes").version(2);
    }

    async fn handle(&self, _: ()) -> Result<NoteCount> {
        let count = note::Entity::find().all(&self.db).await?.len();
        Ok(NoteCount { count })
    }
}

#[cfg(feature = "extra")]
#[endpoint]
struct Extra;

#[cfg(feature = "extra")]
impl Endpoint for Extra {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/extra").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Ok(NoContent)
    }
}

fn app() -> App {
    App::new()
        .database(Env("DATABASE_URL"))
        .sync_schema("commands_api::entities::*")
        .migrations::<migrations::Migrator>()
        .jwt(Jwt::hs256(Env("JWT_SECRET")))
        .refresh_tokens(
            RefreshTokens::new()
                .access_valid_for(Duration::from_secs(300))
                .refresh_valid_for(Duration::from_secs(3600)),
        )
        .openapi("Commands API", "1.0.0")
        .openapi_release("release-1", 1)
        .service_with(|s| async move { Ok(Mailer(s.env("SMTP_URL")?)) })
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // An application may print while it starts, which a written document must not pick up.
    println!("starting the commands fixture");
    // As a `main` that leaves before it starts its application.
    if std::env::var_os("FIXTURE_IDLE").is_some() {
        return Ok(());
    }
    if std::env::var_os("FIXTURE_ROUTER").is_some() {
        let _ = app().into_router().await?;
        return Err("into_router() returned".into());
    }
    let address = std::env::var("FIXTURE_LISTEN").unwrap_or_else(|_| "127.0.0.1:3000".to_owned());
    let served = app().serve(&address).await;
    // As a `main` with a second application, which has no database and no document.
    if std::env::var_os("FIXTURE_SECOND").is_some() {
        let _ = App::new().without_discovery().serve(&address).await;
    }
    // As a `main` that logs what went wrong and ends as if nothing had.
    if std::env::var_os("FIXTURE_SWALLOW").is_some() {
        if let Err(error) = served {
            eprintln!("{error}");
        }
        return Ok(());
    }
    served?;
    // As a process that is killed before it can end.
    if std::env::var_os("FIXTURE_ABORT").is_some() {
        std::process::abort();
    }
    Ok(())
}
