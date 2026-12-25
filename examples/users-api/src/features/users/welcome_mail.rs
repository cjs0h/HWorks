use hworks::prelude::*;

use super::register::UserRegistered;
use crate::entities::user;
use crate::storage::Storage;

#[command]
pub struct SendWelcomeMail {
    pub user_id: i32,
}

// Nothing is sent anywhere: the mail is left in the outbox folder. A job can run more than once,
// and the second run writes the same file again.
#[command_handler]
pub struct SendWelcomeMailHandler {
    db: Db,
    storage: Storage,
}

impl CommandHandler for SendWelcomeMailHandler {
    type Command = SendWelcomeMail;

    async fn handle(&self, command: SendWelcomeMail) -> Result<()> {
        let found = user::Entity::find_by_id(command.user_id)
            .one(&self.db)
            .await?;
        let Some(user) = found else {
            return Ok(());
        };
        let mail = format!(
            "To: {}\nSubject: Welcome\n\nHello {}, your account is ready.\n",
            user.email, user.name
        );
        let name = format!("{}.eml", user.id);
        let outbox = self.storage.outbox();
        self.storage.write(&outbox, &name, mail.as_bytes()).await?;
        Ok(())
    }
}

#[event_handler]
pub struct QueueWelcomeMail {
    jobs: Jobs,
}

impl EventHandler for QueueWelcomeMail {
    type Event = UserRegistered;

    async fn handle(&self, event: &UserRegistered) -> Result<()> {
        let mail = SendWelcomeMail {
            user_id: event.user_id,
        };
        self.jobs.enqueue(mail).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    use hworks::prelude::*;
    use tokio::time::sleep;

    use super::SendWelcomeMail;
    use crate::tests::{register, start};

    #[tokio::test]
    async fn the_job_writes_the_mail() {
        let app = start().await;
        let user = register(&app, "ann@example.com").await;

        app.run_jobs().await;

        let path = app.data.join(format!("outbox/{}.eml", user.id));
        let mail = std::fs::read_to_string(path).unwrap();
        assert!(mail.starts_with("To: ann@example.com\n"), "{mail}");
    }

    // The first retry is due a second after the failure.
    #[tokio::test]
    async fn a_job_that_fails_is_tried_again() {
        let app = start().await;
        std::fs::create_dir_all(&app.data).unwrap();
        // A file where the folder belongs: writing the mail fails.
        std::fs::write(app.data.join("outbox"), b"in the way").unwrap();
        let user = register(&app, "ann@example.com").await;
        let mail = app.data.join(format!("outbox/{}.eml", user.id));

        app.run_jobs().await;
        assert!(!mail.exists());

        std::fs::remove_file(app.data.join("outbox")).unwrap();
        sleep(Duration::from_millis(1100)).await;
        app.run_jobs().await;
        assert!(mail.exists());
    }

    #[tokio::test]
    async fn a_fake_handler_stands_in_for_the_mail() {
        let app = start().await;
        let runs = Arc::new(AtomicU32::new(0));
        let counted = runs.clone();
        app.fake_handler::<SendWelcomeMail>(move |_| {
            match counted.fetch_add(1, Ordering::SeqCst) {
                0 => Err(ApiError::internal("the mail server is away")),
                _ => Ok(()),
            }
        });
        register(&app, "ann@example.com").await;

        app.run_jobs().await;
        sleep(Duration::from_millis(1100)).await;
        app.run_jobs().await;

        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert!(!app.data.join("outbox").exists());
    }
}
