use hworks::prelude::*;

pub struct CreateUserRequest {
    pub name: String,
}

#[endpoint]
pub struct CreateUser;

impl Endpoint for CreateUser {
    type Request = CreateUserRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/users");
    }

    async fn handle(&self, _: CreateUserRequest) -> Result<NoContent> {
        Ok(NoContent)
    }
}

fn main() {}
