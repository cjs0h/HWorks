use hworks::prelude::*;

#[dto]
#[serde(from = "Vec<T>")]
pub struct Count<T: hworks::serde::de::DeserializeOwned + hworks::schemars::JsonSchema> {
    pub n: usize,
    pub of: std::marker::PhantomData<T>,
}

impl<T> From<Vec<T>> for Count<T>
where
    T: hworks::serde::de::DeserializeOwned + hworks::schemars::JsonSchema,
{
    fn from(all: Vec<T>) -> Self {
        Count {
            n: all.len(),
            of: std::marker::PhantomData,
        }
    }
}

#[request]
pub struct CountRequest {
    pub count: Count<String>,
}

#[endpoint]
pub struct Counting;

impl Endpoint for Counting {
    type Request = CountRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/count");
    }

    async fn handle(&self, req: CountRequest) -> Result<NoContent> {
        assert!(req.count.n > 0);
        Ok(NoContent)
    }
}

fn main() {}
