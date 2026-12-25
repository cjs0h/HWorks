use hworks::prelude::*;

#[request]
pub struct CreateSaleRequest {
    pub total: u32,
}

#[request]
pub struct CreateUserRequest {
    pub name: String,
}

#[processor]
pub struct SaleCheck;

impl<E: Endpoint<Request = CreateSaleRequest>> PreProcessor<E> for SaleCheck {
    async fn run(&self, _: &mut PreContext<'_, E>) -> Result<()> {
        Ok(())
    }
}

#[endpoint]
pub struct CreateUser;

impl Endpoint for CreateUser {
    type Request = CreateUserRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/users").pre_processor::<SaleCheck>();
    }

    async fn handle(&self, _: CreateUserRequest) -> Result<NoContent> {
        Ok(NoContent)
    }
}

fn main() {}
