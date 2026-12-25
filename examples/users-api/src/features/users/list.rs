use hworks::prelude::*;

use super::{UserMapper, UserResponse};
use crate::entities::user;

#[request]
pub struct ListUsersRequest {
    #[validate(range(min = 1))]
    pub page: Option<u32>,
    #[validate(range(min = 1, max = 100))]
    pub per_page: Option<u32>,
}

#[response]
pub struct UserPage {
    pub users: Vec<UserResponse>,
    pub page: u32,
    pub per_page: u32,
    pub total: u64,
}

#[endpoint]
pub struct ListUsers {
    db: Db,
    map: UserMapper,
}

impl Endpoint for ListUsers {
    type Request = ListUsersRequest;
    type Response = UserPage;

    fn configure(c: &mut Config<Self>) {
        c.get("/users").roles(["admin"]).summary("List users");
    }

    async fn handle(&self, req: ListUsersRequest) -> Result<UserPage> {
        let page = req.page.unwrap_or(1);
        let per_page = req.per_page.unwrap_or(20);
        let pages = user::Entity::find()
            .order_by_asc(user::Column::Id)
            .paginate(&self.db, per_page.into());
        let total = pages.num_items().await?;
        let found = pages.fetch_page(u64::from(page) - 1).await?;
        Ok(UserPage {
            users: found.into_iter().map(|u| self.map.from_entity(u)).collect(),
            page,
            per_page,
            total,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{admin, member, register, start};

    fn page(page: Option<u32>, per_page: Option<u32>) -> ListUsersRequest {
        ListUsersRequest { page, per_page }
    }

    #[tokio::test]
    async fn an_admin_reads_page_by_page() {
        let app = start().await;
        register(&app, "ann@example.com").await;
        register(&app, "bob@example.com").await;

        let res = app
            .as_user(admin())
            .call::<ListUsers>(page(Some(2), Some(2)))
            .await;
        let found = res.body();
        // The administrator of the settings is the first of the three.
        assert_eq!((found.total, found.page, found.per_page), (3, 2, 2));
        assert_eq!(found.users.len(), 1);
        assert_eq!(found.users[0].email, "bob@example.com");

        let res = app
            .as_user(admin())
            .call::<ListUsers>(page(None, None))
            .await;
        assert_eq!(res.body().users.len(), 3);
    }

    #[tokio::test]
    async fn refuses_members_strangers_and_bad_pages() {
        let app = start().await;

        let res = app.call::<ListUsers>(page(None, None)).await;
        assert_eq!(res.status(), 401);
        let res = app
            .as_user(member(1))
            .call::<ListUsers>(page(None, None))
            .await;
        assert_eq!(res.status(), 403);
        for bad in [
            page(Some(0), None),
            page(None, Some(0)),
            page(None, Some(101)),
        ] {
            let res = app.as_user(admin()).call::<ListUsers>(bad).await;
            assert_eq!(res.status(), 400, "{}", res.text());
        }
    }
}
