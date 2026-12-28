use std::time::Duration;

use hworks::Phase;
use hworks::prelude::*;

use crate::accounts::{AdminAccount, seed_admin};
use crate::entities::user;
use crate::features::users::events::Feed;
use crate::storage::Storage;

pub fn app() -> App {
    App::new()
        .database(Env("DATABASE_URL").or("sqlite:users.db?mode=rwc"))
        .sync_schema("example_users_api::entities::*")
        .jwt(Jwt::hs256(Env("JWT_SECRET")))
        .refresh_tokens(
            RefreshTokens::new()
                .access_valid_for(Duration::from_secs(5 * 60))
                .refresh_valid_for(Duration::from_secs(4 * 60 * 60))
                .sign_in_valid_for(Duration::from_secs(30 * 24 * 60 * 60))
                .sign_out_at_once(),
        )
        .cookie_auth(CookieAuth::new(Env("COOKIE_KEY")).valid_for(Duration::from_secs(60 * 60)))
        .users::<user::Entity>()
        .jobs(
            JobSettings::new()
                .max_concurrency(4)
                .time_limit(Duration::from_secs(10)),
        )
        .service(Feed::default())
        .service_with(|s| async move {
            let folder = s.resolve(&Env("DATA_DIR").or("data"))?;
            Ok(Storage::new(folder))
        })
        .service_with(|s| async move { Ok(AdminAccount::from_env(&s)) })
        .on_start(Phase::AfterServices, seed_admin)
        .openapi("Users API", "1.0.0")
        .openapi_release("release-1", 1)
        .openapi_release("release-2", 2)
}
