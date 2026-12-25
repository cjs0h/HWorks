use hworks::prelude::*;

#[dto]
pub struct Raw<T> {
    #[validate(length(min = 3))]
    pub name: String,
    pub extra: T,
}

#[dto]
#[serde(from = "Raw<T>")]
pub struct Named<T> {
    pub extra: T,
}

impl<T> From<Raw<T>> for Named<T> {
    fn from(raw: Raw<T>) -> Self {
        Named { extra: raw.extra }
    }
}

#[request]
pub struct NamedRequest {
    pub named: Named<u8>,
}

#[endpoint]
pub struct Naming;

impl Endpoint for Naming {
    type Request = NamedRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/naming");
    }

    async fn handle(&self, req: NamedRequest) -> Result<NoContent> {
        assert!(req.named.extra > 0);
        Ok(NoContent)
    }
}

fn main() {}
