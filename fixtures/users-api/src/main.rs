#![forbid(unsafe_code)]

use hworks::prelude::*;

mod entities;
mod features;

pub fn app() -> App {
    App::new()
        .database(Env("DATABASE_URL"))
        .sync_schema("users_api::entities::*")
        .jwt(Jwt::hs256(Env("JWT_SECRET")))
        .openapi("Users API", "1.0.0")
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    app().serve("0.0.0.0:3000").await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use hworks::http::Method;
    use hworks::prelude::*;

    use crate::features::users::create::{CreateUser, CreateUserRequest};

    #[tokio::test]
    async fn creates_a_user() {
        let app = TestApp::new(
            crate::app()
                .database("sqlite::memory:")
                .jwt(Jwt::hs256("a-test-secret-that-is-long-enough-for-hs256")),
        )
        .await;

        let res = app
            .as_user(Principal::new("u1").role("admin"))
            .call::<CreateUser>(CreateUserRequest {
                name: "Ann".into(),
                email: "ann@example.com".into(),
            })
            .await;

        assert_eq!(res.status(), 201);
        assert_eq!(res.body().name, "Ann");
    }

    #[tokio::test]
    async fn the_document_lists_the_endpoints() {
        let app = TestApp::new(
            crate::app()
                .database("sqlite::memory:")
                .jwt(Jwt::hs256("a-test-secret-that-is-long-enough-for-hs256")),
        )
        .await;

        let res = app.request(Method::GET, "/openapi.json").send().await;

        assert_eq!(res.status(), 200);
        let document = res.json();
        assert_eq!(document["info"]["title"], "Users API");
        let paths: Vec<&String> = document["paths"].as_object().unwrap().keys().collect();
        assert_eq!(paths, ["/users"]);
        assert_eq!(
            document["paths"]["/users"]["post"]["operationId"],
            "CreateUser"
        );
    }
}
