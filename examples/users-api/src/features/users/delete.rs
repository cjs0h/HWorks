use hworks::prelude::*;

use crate::entities::user::Users;
use crate::storage::Storage;

#[request]
pub struct DeleteUserRequest {
    pub id: i32,
}

// `false` when there was no such user.
#[command(result = bool)]
pub struct RemoveUser {
    pub id: i32,
}

#[event]
pub struct UserDeleted {
    pub user_id: i32,
}

#[command_handler]
pub struct RemoveUserHandler {
    users: Users,
    storage: Storage,
    bus: Bus,
}

impl CommandHandler for RemoveUserHandler {
    type Command = RemoveUser;

    async fn handle(&self, command: RemoveUser) -> Result<bool> {
        let Some(found) = self.users.find(command.id).await? else {
            return Ok(false);
        };
        // Ends every refresh token of the account too.
        self.users.delete(&found).await?;
        if let Some(avatar) = found.avatar {
            let folder = self.storage.avatars();
            self.storage.remove(&folder, &avatar).await?;
        }
        let deleted = UserDeleted {
            user_id: command.id,
        };
        self.bus.publish(deleted).await?;
        Ok(true)
    }
}

#[endpoint]
pub struct DeleteUser {
    caller: Principal,
    bus: Bus,
}

impl Endpoint for DeleteUser {
    type Request = DeleteUserRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.delete("/users/{id}")
            .roles(["admin"])
            .summary("Delete a user")
            .responds(404, "No such user")
            .responds(409, "An administrator cannot delete their own account");
    }

    async fn handle(&self, req: DeleteUserRequest) -> Result<NoContent> {
        if self.caller.id() == req.id.to_string() {
            return Err(ApiError::conflict("you cannot delete your own account"));
        }
        if !self.bus.send(RemoveUser { id: req.id }).await? {
            return Err(ApiError::not_found());
        }
        Ok(NoContent)
    }
}

#[cfg(test)]
mod tests {
    use hworks::http::Method;

    use super::*;
    use crate::features::auth::login::{Login, LoginRequest};
    use crate::features::auth::refresh::RefreshToken;
    use crate::features::users::upload_avatar::{UploadAvatar, UploadAvatarRequest};
    use crate::tests::{PASSWORD, PNG, admin, member, register, start};

    fn request(id: i32) -> DeleteUserRequest {
        DeleteUserRequest { id }
    }

    #[tokio::test]
    async fn removes_the_account_its_avatar_and_its_refresh_tokens() {
        let app = start().await;
        let user = register(&app, "ann@example.com").await;
        let image = UploadedFile::new("me.png", "image/png", PNG);
        let upload = UploadAvatarRequest { id: user.id, image };
        let res = app
            .as_user(member(user.id))
            .call::<UploadAvatar>(upload)
            .await;
        assert_eq!(res.status(), 200);
        let tokens = app
            .call::<Login>(LoginRequest {
                email: user.email.clone(),
                password: PASSWORD.into(),
            })
            .await
            .body();

        let res = app
            .as_user(admin())
            .call::<DeleteUser>(request(user.id))
            .await;
        assert_eq!(res.status(), 204);

        assert_eq!(app.sent::<RemoveUser>()[0].id, user.id);
        assert_eq!(app.published::<UserDeleted>()[0].user_id, user.id);
        let avatar = app.data.join(format!("avatars/{}.png", user.id));
        assert!(!avatar.exists());
        let res = app
            .call::<RefreshToken>(TokenRequest {
                user_id: tokens.user_id,
                refresh_token: tokens.refresh_token,
            })
            .await;
        assert_eq!(res.status(), 400);
        // Its access token has not expired, and opens nothing any more.
        let res = app
            .request(Method::GET, format!("/v1/users/{}", user.id))
            .header("authorization", format!("Bearer {}", tokens.access_token))
            .send()
            .await;
        assert_eq!(res.status(), 401);
        // Its number is not given out again, so that token never becomes someone else's.
        let next = register(&app, "bob@example.com").await;
        assert!(next.id > user.id);
    }

    #[tokio::test]
    async fn needs_an_admin_who_is_someone_else() {
        let app = start().await;
        let user = register(&app, "ann@example.com").await;

        let res = app.call::<DeleteUser>(request(user.id)).await;
        assert_eq!(res.status(), 401);
        let own = app.as_user(member(user.id));
        assert_eq!(own.call::<DeleteUser>(request(user.id)).await.status(), 403);
        let themselves = app.as_user(Principal::new(user.id).role("admin"));
        let res = themselves.call::<DeleteUser>(request(user.id)).await;
        assert_eq!(res.status(), 409);
        let res = app.as_user(admin()).call::<DeleteUser>(request(99)).await;
        assert_eq!(res.status(), 404);
        assert!(app.published::<UserDeleted>().is_empty());
    }

    #[tokio::test]
    async fn the_endpoint_asks_the_command() {
        let app = start().await;
        app.fake_handler::<RemoveUser>(|command| Ok(command.id == 7));

        let res = app.as_user(admin()).call::<DeleteUser>(request(7)).await;
        assert_eq!(res.status(), 204);
        let res = app.as_user(admin()).call::<DeleteUser>(request(8)).await;
        assert_eq!(res.status(), 404);
    }
}
