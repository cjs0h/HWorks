use std::time::Duration;

use hworks::prelude::*;

use super::{UserMapper, UserResponse, single_line};
use crate::accounts::Accounts;
use crate::entities::user::Role;

#[request]
pub struct RegisterRequest {
    #[validate(length(min = 2, max = 50), custom(function = single_line))]
    pub name: String,
    #[serde(deserialize_with = "hworks::trimmed_lowercase")]
    #[validate(email, length(max = 254))]
    pub email: String,
    #[validate(length(min = 10, max = 128))]
    pub password: String,
}

#[event]
pub struct UserRegistered {
    pub user_id: i32,
}

#[endpoint]
pub struct RegisterUser {
    accounts: Accounts,
    map: UserMapper,
    bus: Bus,
}

impl Endpoint for RegisterUser {
    type Request = RegisterRequest;
    type Response = Created<UserResponse>;

    fn configure(c: &mut Config<Self>) {
        c.post("/users")
            .allow_anonymous()
            .idempotent()
            .throttle(10, Duration::from_secs(60))
            .summary("Register a user")
            .responds(409, "The email address is already registered")
            .responds(503, "The server is busy: try again");
    }

    async fn handle(&self, req: RegisterRequest) -> Result<Created<UserResponse>> {
        let user = self
            .accounts
            .create(req.name, req.email, req.password, Role::Member)
            .await?;
        self.bus
            .publish(UserRegistered { user_id: user.id })
            .await?;
        let location = format!("/v2/users/{}", user.id);
        Ok(Created::at(location, self.map.from_entity(user)))
    }
}

#[cfg(test)]
mod tests {
    use hworks::http::Method;
    use hworks::sea_orm::EntityTrait;

    use super::*;
    use crate::entities::user;
    use crate::features::users::welcome_mail::SendWelcomeMail;
    use crate::tests::{PASSWORD, register, registration, start};

    #[tokio::test]
    async fn registers_a_member_and_queues_the_welcome_mail() {
        let app = start().await;
        let res = app
            .call::<RegisterUser>(registration("Ann@Example.com"))
            .await;

        assert_eq!(res.status(), 201, "{}", res.text());
        let user = res.body();
        assert_eq!(user.email, "ann@example.com");
        let location = format!("/v2/users/{}", user.id);
        assert_eq!(res.header("location"), Some(location.as_str()));
        assert!(!res.text().contains("password") && !res.text().contains("argon2"));

        let db: Db = app.services().get().unwrap();
        let stored = user::Entity::find_by_id(user.id).one(&db).await.unwrap();
        let stored = stored.unwrap();
        assert!(stored.password_hash.as_str().starts_with("$argon2id$"));
        assert!(!format!("{stored:?}").contains("argon2"));
        assert_eq!(stored.role, Role::Member);

        assert_eq!(app.published::<UserRegistered>()[0].user_id, user.id);
        assert_eq!(app.queued::<SendWelcomeMail>().await[0].user_id, user.id);
    }

    #[tokio::test]
    async fn refuses_what_breaks_a_rule() {
        let app = start().await;
        let res = app
            .call::<RegisterUser>(RegisterRequest {
                name: "Ann\r\nBcc: x@example.com".into(),
                email: "not-an-address".into(),
                password: "short".into(),
            })
            .await;

        assert_eq!(res.status(), 400);
        let errors = res.problem().errors;
        assert!(errors.contains_key("name"), "{errors:?}");
        assert!(errors.contains_key("email"), "{errors:?}");
        assert!(errors.contains_key("password"), "{errors:?}");
        assert!(app.published::<UserRegistered>().is_empty());
    }

    #[tokio::test]
    async fn refuses_an_address_that_is_taken() {
        let app = start().await;
        register(&app, "ann@example.com").await;

        let res = app
            .call::<RegisterUser>(registration("ANN@example.com"))
            .await;
        assert_eq!(res.status(), 409, "{}", res.text());
    }

    #[tokio::test]
    async fn a_repeated_registration_gets_the_first_answer() {
        let app = start().await;
        let send = |email: &str| {
            app.request(Method::POST, "/users")
                .header("idempotency-key", "signup-1")
                .json(&registration(email))
                .send()
        };

        let first = send("ann@example.com").await;
        let again = send("ann@example.com").await;

        assert_eq!(again.status(), 201, "{}", again.text());
        assert_eq!(again.header("idempotent-replayed"), Some("true"));
        assert_eq!(again.json(), first.json());
        assert_eq!(app.published::<UserRegistered>().len(), 1);
        assert_eq!(send("bob@example.com").await.status(), 422);
    }

    // Both pass the "is it taken" check, and the unique key decides.
    #[tokio::test]
    async fn two_registrations_of_one_address_at_once() {
        let app = start().await;
        let (first, second) = tokio::join!(
            app.call::<RegisterUser>(registration("ann@example.com")),
            app.call::<RegisterUser>(registration("ann@example.com")),
        );

        let mut statuses = [first.status().as_u16(), second.status().as_u16()];
        statuses.sort();
        assert_eq!(statuses, [201, 409]);
    }

    #[tokio::test]
    async fn limits_registrations_from_one_address() {
        let app = start().await;
        for _ in 0..10 {
            let res = app.call::<RegisterUser>(registration("no")).await;
            assert_eq!(res.status(), 400);
        }
        let res = app
            .call::<RegisterUser>(RegisterRequest {
                name: "Ann".into(),
                email: "ann@example.com".into(),
                password: PASSWORD.into(),
            })
            .await;
        assert_eq!(res.status(), 429);
        assert!(res.header("retry-after").is_some());
    }
}
