use std::time::Duration;

use hworks::prelude::*;

use crate::entities::user::Users;

#[endpoint]
pub struct RefreshToken {
    users: Users,
    tokens: Tokens,
}

impl Endpoint for RefreshToken {
    type Request = TokenRequest;
    type Response = TokenPair;

    fn configure(c: &mut Config<Self>) {
        c.post("/auth/refresh")
            .allow_anonymous()
            .throttle(60, Duration::from_secs(60))
            .summary("Trade a refresh token for a new pair");
    }

    async fn handle(&self, req: TokenRequest) -> Result<TokenPair> {
        // With the role as it is now, and not for an account that is gone or disabled.
        self.users.refresh(&self.tokens, &req).await
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use hworks::prelude::*;
    use tokio::time::sleep;

    use super::RefreshToken;
    use crate::features::auth::login::{Login, LoginRequest};
    use crate::tests::{PASSWORD, register, start, start_with};

    async fn log_in(app: &TestApp) -> TokenRequest {
        register(app, "ann@example.com").await;
        let tokens = app
            .call::<Login>(LoginRequest {
                email: "ann@example.com".into(),
                password: PASSWORD.into(),
            })
            .await
            .body();
        TokenRequest {
            user_id: tokens.user_id,
            refresh_token: tokens.refresh_token,
        }
    }

    fn again(token: &TokenRequest) -> TokenRequest {
        TokenRequest {
            user_id: token.user_id.clone(),
            refresh_token: token.refresh_token.clone(),
        }
    }

    #[tokio::test]
    async fn a_refresh_token_works_once() {
        let app = start().await;
        let first = log_in(&app).await;

        let res = app.call::<RefreshToken>(again(&first)).await;
        let next = res.body();
        assert_ne!(next.refresh_token, first.refresh_token);

        let res = app.call::<RefreshToken>(first).await;
        assert_eq!(res.status(), 400);
        assert!(res.problem().errors.contains_key("refresh_token"));
        let res = app
            .call::<RefreshToken>(TokenRequest {
                user_id: next.user_id,
                refresh_token: next.refresh_token,
            })
            .await;
        assert_eq!(res.status(), 200);
    }

    #[tokio::test]
    async fn an_expired_token_is_refused() {
        let second = Duration::from_secs(1);
        let app = start_with(|app| {
            app.refresh_tokens(
                RefreshTokens::new()
                    .access_valid_for(second)
                    .refresh_valid_for(second),
            )
        })
        .await;
        let token = log_in(&app).await;

        sleep(Duration::from_millis(1100)).await;
        let res = app.call::<RefreshToken>(token).await;
        assert_eq!(res.status(), 400);
    }
}
