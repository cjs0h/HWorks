#![forbid(unsafe_code)]

// This crate's name ends with that of another crate, `hworks`, on purpose.

use hworks::http::StatusCode;
use hworks::prelude::*;
use hworks::serde_json::Map;

#[dto]
pub struct Order {
    pub total: u32,
}

#[dto]
pub struct Page<T> {
    pub items: Vec<T>,
}

#[dto]
pub struct Pair<A, B> {
    pub left: A,
    pub right: B,
}

#[endpoint]
pub struct Mixed;

impl Endpoint for Mixed {
    type Request = ();
    type Response = Pair<hworks::Problem, Order>;

    fn configure(c: &mut Config<Self>) {
        c.get("/mixed").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<Pair<hworks::Problem, Order>> {
        Err(ApiError::new(StatusCode::NOT_FOUND, "nothing here"))
    }
}

#[endpoint]
pub struct Orders;

impl Endpoint for Orders {
    type Request = ();
    type Response = Page<Order>;

    fn configure(c: &mut Config<Self>) {
        c.get("/orders").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<Page<Order>> {
        Err(ApiError::new(StatusCode::NOT_FOUND, "nothing here"))
    }
}

#[request]
pub struct Search {
    pub text: Option<String>,
}

// Takes input, so the document also lists the error shape, which is from `hworks`.
#[endpoint]
pub struct Find;

impl Endpoint for Find {
    type Request = Search;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/find").allow_anonymous();
    }

    async fn handle(&self, _: Search) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[test]
fn a_name_is_computed_from_the_type_alone() {
    let names = |app: App| {
        let document = app.assemble().model().openapi_document(None).unwrap();
        let schemas = document["components"]["schemas"].as_object().cloned();
        schemas
            .into_iter()
            .flat_map(Map::into_iter)
            .map(|(name, _)| name)
            .collect::<Vec<_>>()
    };
    let base = || App::new().without_discovery().openapi("t", "1");
    assert_eq!(names(base().endpoint::<Orders>()), ["Order", "PageOrder"]);
    assert_eq!(
        names(base().endpoint::<Orders>().endpoint::<Find>()),
        ["Order", "PageOrder", "Problem", "Search"]
    );
    // `acme_hworks::` also reads as `hworks::`, and the argument before it brings that crate in.
    assert_eq!(
        names(base().endpoint::<Mixed>()),
        ["Order", "PairProblemOrder", "Problem"]
    );
}
