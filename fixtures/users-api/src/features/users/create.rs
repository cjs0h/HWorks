use crate::entities::user;
use hworks::prelude::*;

#[request]
pub struct CreateUserRequest {
    #[validate(length(min = 2, max = 50))]
    pub name: String,
    #[validate(email)]
    pub email: String,
}

#[response]
pub struct UserResponse {
    pub id: i32,
    pub name: String,
}

#[endpoint]
pub struct CreateUser {
    db: Db,
}

impl Endpoint for CreateUser {
    type Request = CreateUserRequest;
    type Response = Created<UserResponse>;

    fn configure(c: &mut Config<Self>) {
        c.post("/users").roles(["admin"]).summary("Create a user");
    }

    async fn handle(&self, req: CreateUserRequest) -> Result<Created<UserResponse>> {
        let taken = user::Entity::find()
            .filter(user::Column::Email.eq(req.email.as_str()))
            .one(&self.db)
            .await?
            .is_some();
        if taken {
            return Err(ApiError::invalid("email", "is already registered"));
        }

        let user = user::ActiveModel {
            name: Set(req.name),
            email: Set(req.email),
            ..Default::default()
        }
        .insert(&self.db)
        .await?;

        Ok(Created(UserResponse {
            id: user.id,
            name: user.name,
        }))
    }
}
