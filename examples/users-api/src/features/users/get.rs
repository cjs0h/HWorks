use hworks::prelude::*;

use super::self_or_admin::{AboutUser, SelfOrAdmin};
use super::{UserMapper, UserResponse};
use crate::accounts::Accounts;

#[request]
pub struct GetUserRequest {
    pub id: i32,
}

impl AboutUser for GetUserRequest {
    fn user_id(&self) -> i32 {
        self.id
    }
}

#[endpoint]
pub struct GetUser {
    accounts: Accounts,
    map: UserMapper,
}

impl Endpoint for GetUser {
    type Request = GetUserRequest;
    type Response = UserResponse;

    fn configure(c: &mut Config<Self>) {
        c.get("/users/{id}")
            .version(1)
            .pre_processor::<SelfOrAdmin>()
            .summary("Get a user")
            .responds(404, "No such user");
    }

    async fn handle(&self, req: GetUserRequest) -> Result<UserResponse> {
        Ok(self.map.from_entity(self.accounts.find(req.id).await?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{admin, member, register, start};

    #[tokio::test]
    async fn a_member_reads_their_own_account_and_an_admin_any() {
        let app = start().await;
        let user = register(&app, "ann@example.com").await;
        let request = || GetUserRequest { id: user.id };

        for caller in [member(user.id), admin()] {
            let res = app.as_user(caller).call::<GetUser>(request()).await;
            assert_eq!(res.body().email, "ann@example.com");
        }
    }

    #[tokio::test]
    async fn refuses_others_and_tells_a_missing_user() {
        let app = start().await;
        let user = register(&app, "ann@example.com").await;
        let request = |id| GetUserRequest { id };

        let res = app.call::<GetUser>(request(user.id)).await;
        assert_eq!(res.status(), 401);
        let other = app.as_user(member(user.id + 1));
        assert_eq!(other.call::<GetUser>(request(user.id)).await.status(), 403);
        let res = app.as_user(admin()).call::<GetUser>(request(99)).await;
        assert_eq!(res.status(), 404);
    }
}
