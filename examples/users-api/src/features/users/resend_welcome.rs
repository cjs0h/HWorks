use std::time::Duration;

use hworks::prelude::*;

use super::self_or_admin::{AboutUser, SelfOrAdmin};
use super::welcome_mail::SendWelcomeMail;
use crate::accounts::Accounts;

#[request]
pub struct ResendWelcomeMailRequest {
    pub id: i32,
}

impl AboutUser for ResendWelcomeMailRequest {
    fn user_id(&self) -> i32 {
        self.id
    }
}

#[response]
pub struct QueuedMail {
    pub job_id: JobId,
}

#[endpoint]
pub struct ResendWelcomeMail {
    accounts: Accounts,
    jobs: Jobs,
}

impl Endpoint for ResendWelcomeMail {
    type Request = ResendWelcomeMailRequest;
    type Response = Accepted<QueuedMail>;

    fn configure(c: &mut Config<Self>) {
        c.post("/users/{id}/welcome-mail")
            .pre_processor::<SelfOrAdmin>()
            .idempotent()
            .throttle(5, Duration::from_secs(60))
            .summary("Send the welcome mail again");
    }

    async fn handle(&self, req: ResendWelcomeMailRequest) -> Result<Accepted<QueuedMail>> {
        let user = self.accounts.find(req.id).await?;
        let job_id = self
            .jobs
            .enqueue(SendWelcomeMail { user_id: user.id })
            .await?;
        Ok(Accepted(QueuedMail { job_id }))
    }
}

#[cfg(test)]
mod tests {
    use hworks::http::Method;

    use super::*;
    use crate::tests::{admin, member, register, start};

    #[tokio::test]
    async fn queues_the_mail_once_per_key() {
        let app = start().await;
        let user = register(&app, "ann@example.com").await;
        let path = format!("/users/{}/welcome-mail", user.id);
        let owner = app.as_user(member(user.id));
        let send = || {
            owner
                .request(Method::POST, &path)
                .header("idempotency-key", "again-1")
                .send()
        };

        let first = send().await;
        assert_eq!(first.status(), 202, "{}", first.text());
        let second = send().await;
        assert_eq!(second.status(), 202);
        assert_eq!(second.header("idempotent-replayed"), Some("true"));
        assert_eq!(second.json(), first.json());
        // One from registering, one from the two requests.
        assert_eq!(app.queued::<SendWelcomeMail>().await.len(), 2);
    }

    #[tokio::test]
    async fn refuses_a_key_used_for_another_request() {
        let app = start().await;
        let ann = register(&app, "ann@example.com").await;
        let bob = register(&app, "bob@example.com").await;
        let admin = app.as_user(admin());
        let send = |id: i32| {
            admin
                .request(Method::POST, format!("/users/{id}/welcome-mail"))
                .header("idempotency-key", "again-1")
                .send()
        };

        assert_eq!(send(ann.id).await.status(), 202);
        assert_eq!(send(bob.id).await.status(), 422);
    }

    #[tokio::test]
    async fn needs_a_key_a_caller_and_a_user() {
        let app = start().await;
        let user = register(&app, "ann@example.com").await;
        let request = || ResendWelcomeMailRequest { id: user.id };

        let res = app
            .as_user(member(user.id))
            .request(Method::POST, format!("/users/{}/welcome-mail", user.id))
            .send()
            .await;
        assert_eq!(res.status(), 400);
        let res = app.call::<ResendWelcomeMail>(request()).await;
        assert_eq!(res.status(), 401);
        let res = app
            .as_user(member(user.id + 1))
            .call::<ResendWelcomeMail>(request())
            .await;
        assert_eq!(res.status(), 403);
        let res = app
            .as_user(admin())
            .call::<ResendWelcomeMail>(ResendWelcomeMailRequest { id: 99 })
            .await;
        assert_eq!(res.status(), 404);
    }
}
