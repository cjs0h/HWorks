use hworks::prelude::*;

use super::self_or_admin::{AboutUser, SelfOrAdmin};
use crate::accounts::Accounts;
use crate::storage::Storage;

const LARGEST: usize = 1024 * 1024;

#[request(form)]
pub struct UploadAvatarRequest {
    pub id: i32,
    pub image: UploadedFile,
}

impl AboutUser for UploadAvatarRequest {
    fn user_id(&self) -> i32 {
        self.id
    }
}

#[response]
pub struct AvatarResponse {
    pub url: String,
    pub size: u64,
}

#[endpoint]
pub struct UploadAvatar {
    accounts: Accounts,
    storage: Storage,
    db: Db,
}

// What the file is, from its first bytes: the client's name and content type vouch for nothing.
fn extension(image: &[u8]) -> Option<&'static str> {
    if image.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if image.starts_with(b"\xff\xd8\xff") {
        Some("jpg")
    } else {
        None
    }
}

impl Endpoint for UploadAvatar {
    type Request = UploadAvatarRequest;
    type Response = AvatarResponse;

    fn configure(c: &mut Config<Self>) {
        c.put("/users/{id}/avatar")
            .pre_processor::<SelfOrAdmin>()
            .max_body(LARGEST)
            .summary("Upload an avatar, a PNG or JPEG of at most 1 MiB")
            .responds(404, "No such user")
            .responds(413, "The upload is larger than 1 MiB");
    }

    async fn handle(&self, req: UploadAvatarRequest) -> Result<AvatarResponse> {
        let extension = extension(req.image.bytes())
            .ok_or_else(|| ApiError::invalid("image", "must be a PNG or JPEG image"))?;
        let user = self.accounts.find(req.id).await?;
        let old = user.avatar.clone();
        let name = format!("{}.{extension}", user.id);
        let folder = self.storage.avatars();
        self.storage
            .write(&folder, &name, req.image.bytes())
            .await?;
        let mut user = user.into_active_model();
        user.avatar = Set(Some(name.clone()));
        user.update(&self.db).await?;
        if let Some(old) = old.filter(|old| *old != name) {
            self.storage.remove(&folder, &old).await?;
        }
        Ok(AvatarResponse {
            url: format!("/users/{}/avatar", req.id),
            size: req.image.len() as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{PNG, admin, member, register, start};

    fn request(id: i32, content: &[u8]) -> UploadAvatarRequest {
        UploadAvatarRequest {
            id,
            image: UploadedFile::new("../../me.png", "image/png", content.to_vec()),
        }
    }

    #[tokio::test]
    async fn stores_the_picture_under_a_name_of_its_own() {
        let app = start().await;
        let user = register(&app, "ann@example.com").await;
        let owner = app.as_user(member(user.id));

        let res = owner.call::<UploadAvatar>(request(user.id, PNG)).await;
        assert_eq!(res.body().size, PNG.len() as u64);
        let png = app.data.join(format!("avatars/{}.png", user.id));
        assert_eq!(std::fs::read(&png).unwrap(), PNG);

        // A picture of another kind takes its place.
        let jpeg = b"\xff\xd8\xff and more";
        let res = owner.call::<UploadAvatar>(request(user.id, jpeg)).await;
        assert_eq!(res.status(), 200);
        assert!(!png.exists());
        assert!(app.data.join(format!("avatars/{}.jpg", user.id)).exists());
    }

    #[tokio::test]
    async fn refuses_what_is_no_picture_or_too_large() {
        let app = start().await;
        let user = register(&app, "ann@example.com").await;
        let owner = app.as_user(member(user.id));

        let res = owner
            .call::<UploadAvatar>(request(user.id, b"<script>"))
            .await;
        assert_eq!(res.status(), 400);
        assert!(res.problem().errors.contains_key("image"));
        let large = [PNG, &vec![0; LARGEST]].concat();
        let res = owner.call::<UploadAvatar>(request(user.id, &large)).await;
        assert_eq!(res.status(), 413);
        assert!(!app.data.join("avatars").exists());
    }

    #[tokio::test]
    async fn is_for_the_owner_or_an_admin() {
        let app = start().await;
        let user = register(&app, "ann@example.com").await;

        let res = app.call::<UploadAvatar>(request(user.id, PNG)).await;
        assert_eq!(res.status(), 401);
        let other = app.as_user(member(user.id + 1));
        let res = other.call::<UploadAvatar>(request(user.id, PNG)).await;
        assert_eq!(res.status(), 403);
        let res = app
            .as_user(admin())
            .call::<UploadAvatar>(request(99, PNG))
            .await;
        assert_eq!(res.status(), 404);
    }
}
