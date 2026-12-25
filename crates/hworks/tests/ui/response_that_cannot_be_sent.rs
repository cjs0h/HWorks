use hworks::prelude::*;

pub struct Secret;

#[endpoint]
pub struct Reveal;

impl Endpoint for Reveal {
    type Request = ();
    type Response = Secret;

    fn configure(c: &mut Config<Self>) {
        c.get("/secret");
    }

    async fn handle(&self, _: ()) -> Result<Secret> {
        Ok(Secret)
    }
}

fn main() {}
