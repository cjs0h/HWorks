use hworks::chrono::{DateTime, Utc};
use hworks::prelude::*;

use super::self_or_admin::{AboutUser, SelfOrAdmin};
use crate::accounts::Accounts;
use crate::entities::user::Role;

#[request]
pub struct GetUserProfileRequest {
    pub id: i32,
}

impl AboutUser for GetUserProfileRequest {
    fn user_id(&self) -> i32 {
        self.id
    }
}

#[response]
pub struct UserProfile {
    pub id: i32,
    pub name: String,
    pub email: String,
    pub role: Role,
    pub has_avatar: bool,
    pub created_at: DateTime<Utc>,
}

#[endpoint]
pub struct GetUserProfile {
    accounts: Accounts,
}

impl Endpoint for GetUserProfile {
    type Request = GetUserProfileRequest;
    type Response = UserProfile;

    fn configure(c: &mut Config<Self>) {
        c.get("/users/{id}")
            .version(2)
            .pre_processor::<SelfOrAdmin>()
            .summary("Get a user, with role and avatar")
            .responds(404, "No such user");
    }

    async fn handle(&self, req: GetUserProfileRequest) -> Result<UserProfile> {
        let user = self.accounts.find(req.id).await?;
        Ok(UserProfile {
            id: user.id,
            name: user.name,
            email: user.email,
            role: user.role,
            has_avatar: user.avatar.is_some(),
            created_at: user.created_at,
        })
    }
}

#[cfg(test)]
mod tests {
    use hworks::http::Method;

    use super::*;
    use crate::tests::{admin, member, register, start};

    #[tokio::test]
    async fn the_second_version_says_more() {
        let app = start().await;
        let user = register(&app, "ann@example.com").await;
        let owner = app.as_user(member(user.id));

        let res = owner
            .call::<GetUserProfile>(GetUserProfileRequest { id: user.id })
            .await;
        let profile = res.body();
        assert_eq!(profile.role, Role::Member);
        assert!(!profile.has_avatar);
        assert!(profile.created_at <= Utc::now(), "{}", profile.created_at);

        let v1 = owner
            .request(Method::GET, format!("/v1/users/{}", user.id))
            .send()
            .await;
        assert!(v1.json().get("role").is_none());
        let unversioned = owner
            .request(Method::GET, format!("/users/{}", user.id))
            .send()
            .await;
        // Only deleting is left on the route without a version.
        assert_eq!(unversioned.status(), 405);
    }

    #[tokio::test]
    async fn refuses_others_and_tells_a_missing_user() {
        let app = start().await;
        let user = register(&app, "ann@example.com").await;
        let request = |id| GetUserProfileRequest { id };

        let res = app.call::<GetUserProfile>(request(user.id)).await;
        assert_eq!(res.status(), 401);
        let other = app.as_user(member(user.id + 1));
        let res = other.call::<GetUserProfile>(request(user.id)).await;
        assert_eq!(res.status(), 403);
        let res = app
            .as_user(admin())
            .call::<GetUserProfile>(request(99))
            .await;
        assert_eq!(res.status(), 404);
    }
}
