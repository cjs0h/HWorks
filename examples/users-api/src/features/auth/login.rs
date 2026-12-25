use std::time::Duration;

use hworks::prelude::*;

use crate::entities::user::Users;

#[request]
pub struct LoginRequest {
    #[serde(deserialize_with = "hworks::trimmed_lowercase")]
    #[validate(email, length(max = 254))]
    pub email: String,
    #[validate(length(min = 1, max = 128))]
    pub password: String,
}

#[endpoint]
pub struct Login {
    users: Users,
    tokens: Tokens,
}

impl Endpoint for Login {
    type Request = LoginRequest;
    type Response = TokenPair;

    fn configure(c: &mut Config<Self>) {
        c.post("/auth/login")
            .allow_anonymous()
            .throttle(5, Duration::from_secs(60))
            .summary("Log in for an access and a refresh token")
            .responds(401, "Wrong email address or password")
            .responds(503, "The server is busy: try again");
    }

    async fn handle(&self, req: LoginRequest) -> Result<TokenPair> {
        // One answer for an unknown address, a wrong password and a disabled account.
        let Some(user) = self.users.verify(&req.email, req.password).await? else {
            return Err(ApiError::unauthorized());
        };
        self.users.issue(&self.tokens, &user).await
    }
}

#[cfg(test)]
mod tests {
    use hworks::http::{Method, StatusCode};

    use super::*;
    use crate::features::users::get::{GetUser, GetUserRequest};
    use crate::tests::{PASSWORD, register, start};

    fn credentials(email: &str, password: &str) -> LoginRequest {
        LoginRequest {
            email: email.into(),
            password: password.into(),
        }
    }

    #[tokio::test]
    async fn the_access_token_opens_the_account() {
        let app = start().await;
        let user = register(&app, "ann@example.com").await;

        let res = app
            .call::<Login>(credentials("ann@example.com", PASSWORD))
            .await;
        assert_eq!(res.header("cache-control"), Some("no-store"));
        let tokens = res.body();
        assert_eq!(tokens.user_id, user.id.to_string());
        let res = app
            .request(Method::GET, format!("/v1/users/{}", user.id))
            .header("authorization", format!("Bearer {}", tokens.access_token))
            .send()
            .await;
        assert_eq!(res.status(), 200);
        let res = app.call::<GetUser>(GetUserRequest { id: user.id }).await;
        assert_eq!(res.status(), 401);
    }

    #[tokio::test]
    async fn the_administrator_of_the_settings_is_one() {
        let app = start().await;
        let tokens = app
            .call::<Login>(credentials("root@example.com", PASSWORD))
            .await
            .body();

        let res = app
            .request(Method::GET, "/users")
            .header("authorization", format!("Bearer {}", tokens.access_token))
            .send()
            .await;
        assert_eq!(res.status(), 200, "{}", res.text());
    }

    #[tokio::test]
    async fn refuses_wrong_credentials_alike() {
        let app = start().await;
        register(&app, "ann@example.com").await;

        let wrong = app.call::<Login>(credentials("ann@example.com", "guess"));
        let wrong = wrong.await;
        let unknown = app.call::<Login>(credentials("eve@example.com", PASSWORD));
        let unknown = unknown.await;
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(unknown.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(wrong.text(), unknown.text());
        let res = app.call::<Login>(credentials("ann", "")).await;
        assert_eq!(res.status(), 400);
    }

    #[tokio::test]
    async fn limits_attempts_from_one_address() {
        let app = start().await;
        for _ in 0..5 {
            let res = app.call::<Login>(credentials("eve@example.com", "guess"));
            assert_eq!(res.await.status(), 401);
        }

        let res = app.call::<Login>(credentials("root@example.com", PASSWORD));
        let res = res.await;
        assert_eq!(res.status(), 429);
        assert!(res.header("retry-after").is_some());
        // Another address has a count of its own.
        let elsewhere = app.from_address("192.0.2.9".parse().unwrap());
        let res = elsewhere.call::<Login>(credentials("root@example.com", PASSWORD));
        let res = res.await;
        assert_eq!(res.status(), 200);
    }
}
