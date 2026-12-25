use std::time::Duration;

use hworks::prelude::*;

use crate::accounts::Accounts;
use crate::storage::Storage;

#[request]
pub struct GetAvatarRequest {
    pub id: i32,
}

#[endpoint]
pub struct GetAvatar {
    accounts: Accounts,
    storage: Storage,
}

impl Endpoint for GetAvatar {
    type Request = GetAvatarRequest;
    type Response = FileResponse;

    fn configure(c: &mut Config<Self>) {
        c.get("/users/{id}/avatar")
            .cache(Duration::from_secs(60))
            .summary("Get a user's avatar")
            .responds(404, "No such user, or no avatar");
    }

    async fn handle(&self, req: GetAvatarRequest) -> Result<FileResponse> {
        let user = self.accounts.find(req.id).await?;
        let name = user.avatar.ok_or_else(ApiError::not_found)?;
        Ok(FileResponse::in_dir(self.storage.avatars(), name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::users::upload_avatar::{UploadAvatar, UploadAvatarRequest};
    use crate::tests::{PNG, member, register, start};

    #[tokio::test]
    async fn serves_the_picture_with_caching() {
        let app = start().await;
        let user = register(&app, "ann@example.com").await;
        let owner = app.as_user(member(user.id));
        let image = UploadedFile::new("me.png", "image/png", PNG);
        let upload = UploadAvatarRequest { id: user.id, image };
        assert_eq!(owner.call::<UploadAvatar>(upload).await.status(), 200);

        let res = owner
            .call::<GetAvatar>(GetAvatarRequest { id: user.id })
            .await;
        assert_eq!(res.status(), 200);
        assert_eq!(res.bytes(), PNG);
        assert_eq!(res.header("content-type"), Some("image/png"));
        assert_eq!(res.header("cache-control"), Some("private, max-age=60"));
        assert_eq!(res.header("x-content-type-options"), Some("nosniff"));
    }

    #[tokio::test]
    async fn tells_a_missing_picture_and_asks_for_sign_in() {
        let app = start().await;
        let user = register(&app, "ann@example.com").await;
        let request = |id| GetAvatarRequest { id };

        let res = app.call::<GetAvatar>(request(user.id)).await;
        assert_eq!(res.status(), 401);
        let owner = app.as_user(member(user.id));
        let res = owner.call::<GetAvatar>(request(user.id)).await;
        assert_eq!(res.status(), 404);
        assert_eq!(res.header("cache-control"), None);
        assert_eq!(owner.call::<GetAvatar>(request(99)).await.status(), 404);
    }
}
