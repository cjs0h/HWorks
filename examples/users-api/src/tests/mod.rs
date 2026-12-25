// What the tests of the endpoints share. They need no environment.
mod databases;
mod openapi;

use std::ops::Deref;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use hworks::prelude::*;

use crate::accounts::AdminAccount;
use crate::features::users::UserResponse;
use crate::features::users::register::{RegisterRequest, RegisterUser};
use crate::storage::Storage;

pub const PASSWORD: &str = "correct horse battery";
pub const PNG: &[u8] = b"\x89PNG\r\n\x1a\nnot really a picture";

// The application with its own settings, database and folder.
pub struct Harness {
    app: TestApp,
    pub data: PathBuf,
}

impl Deref for Harness {
    type Target = TestApp;

    fn deref(&self) -> &TestApp {
        &self.app
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.data);
    }
}

pub async fn start() -> Harness {
    start_with(|app| app).await
}

pub async fn start_with(change: impl FnOnce(App) -> App) -> Harness {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    let name = format!("users-api-{}-{number}", std::process::id());
    let data = std::env::temp_dir().join(name);
    let app = crate::app::app()
        .database("sqlite::memory:")
        .jwt(Jwt::hs256("a-test-secret-that-is-long-enough-for-hs256"))
        .cookie_auth(
            CookieAuth::new("a-test-cookie-key-that-is-long-enough-too")
                .valid_for(Duration::from_secs(600)),
        )
        .service(Storage::new(&data))
        .service(AdminAccount::new("root@example.com", PASSWORD));
    Harness {
        app: TestApp::new(change(app)).await,
        data,
    }
}

pub fn registration(email: &str) -> RegisterRequest {
    RegisterRequest {
        name: "Ann".into(),
        email: email.into(),
        password: PASSWORD.into(),
    }
}

pub async fn register(app: &TestApp, email: &str) -> UserResponse {
    let res = app.call::<RegisterUser>(registration(email)).await;
    res.body()
}

pub fn member(id: i32) -> Principal {
    Principal::new(id).role("member")
}

// An administrator who is not one of the users the test creates.
pub fn admin() -> Principal {
    Principal::new(1000).role("admin")
}
