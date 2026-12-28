use hworks::prelude::*;

#[endpoint]
pub struct Logout {
    caller: Principal,
    tokens: Tokens,
    cookies: CookieAuth,
}

impl Endpoint for Logout {
    type Request = ();
    type Response = SignedOut;

    fn configure(c: &mut Config<Self>) {
        c.post("/auth/logout")
            .summary("Clear the cookie and end every token");
    }

    async fn handle(&self, _: ()) -> Result<SignedOut> {
        self.tokens.revoke(self.caller.id()).await?;
        Ok(self.cookies.sign_out())
    }
}

#[cfg(test)]
mod tests {
    use hworks::http::Method;
    use hworks::prelude::*;

    use super::Logout;
    use crate::features::auth::login::{Login, LoginRequest};
    use crate::features::auth::refresh::RefreshToken;
    use crate::tests::{PASSWORD, member, register, start};

    #[tokio::test]
    async fn clears_the_cookie_and_ends_the_tokens() {
        let app = start().await;
        let user = register(&app, "ann@example.com").await;
        let tokens = app
            .call::<Login>(LoginRequest {
                email: user.email,
                password: PASSWORD.into(),
            })
            .await
            .body();
        let path = format!("/v1/users/{}", user.id);
        let reads_itself = async || {
            let request = app.request(Method::GET, &path);
            let token = format!("Bearer {}", tokens.access_token);
            request.header("authorization", token).send().await.status()
        };
        assert_eq!(reads_itself().await, 200);

        let res = app.as_user(member(user.id)).call::<Logout>(()).await;
        assert!(res.status().is_success(), "{}", res.text());
        assert!(res.header("set-cookie").unwrap().contains("Max-Age=0"));
        assert_eq!(reads_itself().await, 401);
        let res = app
            .call::<RefreshToken>(TokenRequest {
                user_id: tokens.user_id,
                refresh_token: tokens.refresh_token,
            })
            .await;
        assert_eq!(res.status(), 400);
    }

    #[tokio::test]
    async fn needs_a_caller() {
        let app = start().await;
        assert_eq!(app.call::<Logout>(()).await.status(), 401);
    }
}
