use std::time::Duration;

use hworks::prelude::*;

use super::login::LoginRequest;
use crate::entities::user::Users;

#[response]
pub struct SessionResponse {
    pub user_id: i32,
    pub name: String,
}

#[endpoint]
pub struct StartSession {
    users: Users,
    cookies: CookieAuth,
}

impl Endpoint for StartSession {
    type Request = LoginRequest;
    type Response = SignedIn<SessionResponse>;

    fn configure(c: &mut Config<Self>) {
        c.post("/auth/session")
            .allow_anonymous()
            .throttle(5, Duration::from_secs(60))
            .summary("Log in with a cookie")
            .responds(401, "Wrong email address or password")
            .responds(503, "The server is busy: try again");
    }

    async fn handle(&self, req: LoginRequest) -> Result<SignedIn<SessionResponse>> {
        let Some(user) = self.users.verify(&req.email, req.password).await? else {
            return Err(ApiError::unauthorized());
        };
        let caller = self.users.principal(&user)?;
        let body = SessionResponse {
            user_id: user.id,
            name: user.name,
        };
        Ok(self.cookies.sign_in(&caller, body))
    }
}

#[cfg(test)]
mod tests {
    use hworks::http::Method;

    use super::*;
    use crate::tests::{PASSWORD, register, start};

    fn credentials(password: &str) -> LoginRequest {
        LoginRequest {
            email: "ann@example.com".into(),
            password: password.into(),
        }
    }

    #[tokio::test]
    async fn the_cookie_opens_the_account() {
        let app = start().await;
        let user = register(&app, "ann@example.com").await;

        let res = app.call::<StartSession>(credentials(PASSWORD)).await;
        assert_eq!(res.body().user_id, user.id);
        let cookie = res.header("set-cookie").unwrap();
        assert!(cookie.contains("HttpOnly") && cookie.contains("Secure"));
        let pair = cookie.split(';').next().unwrap();

        let res = app
            .request(Method::GET, format!("/v1/users/{}", user.id))
            .header("cookie", pair)
            .send()
            .await;
        assert_eq!(res.status(), 200, "{}", res.text());
    }

    #[tokio::test]
    async fn refuses_a_wrong_password_and_too_many_tries() {
        let app = start().await;
        register(&app, "ann@example.com").await;

        for _ in 0..5 {
            let res = app.call::<StartSession>(credentials("guess")).await;
            assert_eq!(res.status(), 401);
            assert_eq!(res.header("set-cookie"), None);
        }
        let res = app.call::<StartSession>(credentials(PASSWORD)).await;
        assert_eq!(res.status(), 429);
    }
}
