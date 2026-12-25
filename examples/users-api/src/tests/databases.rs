// The service against each database server, in a database of its own.
use hworks::prelude::*;
use hworks::sea_orm::{ConnectionTrait, Database};

use super::{PASSWORD, PNG, admin, member, register, registration, start_with};
use crate::features::auth::login::{Login, LoginRequest};
use crate::features::auth::refresh::RefreshToken;
use crate::features::users::avatar::{GetAvatar, GetAvatarRequest};
use crate::features::users::delete::{DeleteUser, DeleteUserRequest};
use crate::features::users::get_v2::{GetUserProfile, GetUserProfileRequest};
use crate::features::users::list::{ListUsers, ListUsersRequest};
use crate::features::users::register::RegisterUser;
use crate::features::users::resend_welcome::{ResendWelcomeMail, ResendWelcomeMailRequest};
use crate::features::users::upload_avatar::{UploadAvatar, UploadAvatarRequest};

#[tokio::test]
#[ignore = "needs the server at HWORKS_TEST_POSTGRES_URL"]
async fn on_postgresql() {
    on_server("HWORKS_TEST_POSTGRES_URL", " WITH (FORCE)").await;
}

#[tokio::test]
#[ignore = "needs the server at HWORKS_TEST_MYSQL_URL"]
async fn on_mysql() {
    on_server("HWORKS_TEST_MYSQL_URL", "").await;
}

#[tokio::test]
#[ignore = "needs the server at HWORKS_TEST_MARIADB_URL"]
async fn on_mariadb() {
    on_server("HWORKS_TEST_MARIADB_URL", "").await;
}

async fn on_server(variable: &str, force: &str) {
    let url = std::env::var(variable).unwrap_or_else(|_| panic!("set {variable}"));
    let (server, _) = url.rsplit_once('/').expect("the URL ends with a database");
    let name = format!(
        "users_api_{}_{}",
        std::process::id(),
        variable.to_lowercase()
    );
    let drop = format!("DROP DATABASE IF EXISTS {name}{force}");
    let outside = Database::connect(&url).await.unwrap();
    outside.execute_unprepared(&drop).await.unwrap();
    let create = format!("CREATE DATABASE {name}");
    outside.execute_unprepared(&create).await.unwrap();

    // In a task, so that the database is dropped also when an assertion fails.
    let done = tokio::spawn(the_service(format!("{server}/{name}"))).await;

    outside.execute_unprepared(&drop).await.unwrap();
    done.unwrap();
}

async fn the_service(url: String) {
    let app = start_with(|app| app.database(url.as_str())).await;

    let (first, second) = tokio::join!(
        app.call::<RegisterUser>(registration("ann@example.com")),
        app.call::<RegisterUser>(registration("ann@example.com")),
    );
    let mut statuses = [first.status().as_u16(), second.status().as_u16()];
    statuses.sort();
    assert_eq!(statuses, [201, 409], "{} {}", first.text(), second.text());
    let other = register(&app, "bob@example.com").await;

    let credentials = LoginRequest {
        email: "ann@example.com".into(),
        password: PASSWORD.into(),
    };
    let tokens = app.call::<Login>(credentials).await.body();
    let spent = || TokenRequest {
        user_id: tokens.user_id.clone(),
        refresh_token: tokens.refresh_token.clone(),
    };
    let next = app.call::<RefreshToken>(spent()).await.body();
    assert_eq!(app.call::<RefreshToken>(spent()).await.status(), 400);
    let id: i32 = next.user_id.parse().unwrap();

    let owner = app.as_user(member(id));
    let image = UploadedFile::new("me.png", "image/png", PNG);
    let upload = UploadAvatarRequest { id, image };
    assert_eq!(owner.call::<UploadAvatar>(upload).await.status(), 200);
    let res = owner.call::<GetAvatar>(GetAvatarRequest { id }).await;
    assert_eq!(res.bytes(), PNG);
    let res = owner
        .call::<GetUserProfile>(GetUserProfileRequest { id })
        .await;
    let profile = res.body();
    assert!(profile.has_avatar);
    assert!(profile.created_at <= hworks::chrono::Utc::now());

    let path = format!("/users/{id}/welcome-mail");
    let again = || {
        owner
            .request(hworks::http::Method::POST, &path)
            .header("idempotency-key", "again-1")
            .send()
    };
    let sent = again().await;
    assert_eq!(sent.status(), 202, "{}", sent.text());
    assert_eq!(again().await.json(), sent.json());
    app.run_jobs().await;
    assert!(app.data.join(format!("outbox/{id}.eml")).exists());

    let page = ListUsersRequest {
        page: Some(2),
        per_page: Some(2),
    };
    let found = app.as_user(admin()).call::<ListUsers>(page).await.body();
    // The administrator of the settings, Ann and Bob.
    assert_eq!((found.total, found.users.len()), (3, 1));
    assert_eq!(found.users[0].id, other.id);

    let admin = app.as_user(admin());
    let res = admin.call::<DeleteUser>(DeleteUserRequest { id }).await;
    assert_eq!(res.status(), 204, "{}", res.text());
    let refresh = TokenRequest {
        user_id: next.user_id,
        refresh_token: next.refresh_token,
    };
    assert_eq!(app.call::<RefreshToken>(refresh).await.status(), 400);
    let request = ResendWelcomeMailRequest { id };
    let res = admin.call::<ResendWelcomeMail>(request).await;
    assert_eq!(res.status(), 404);
}
