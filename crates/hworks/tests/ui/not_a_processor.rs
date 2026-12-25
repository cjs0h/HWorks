use hworks::prelude::*;

#[service]
pub struct Db;

#[endpoint]
pub struct CreateUser;

impl Endpoint for CreateUser {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/users").pre_processor::<Db>();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        Ok(NoContent)
    }
}

fn main() {}
