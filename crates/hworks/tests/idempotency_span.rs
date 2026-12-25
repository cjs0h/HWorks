#![forbid(unsafe_code)]

// Alone in its file: the subscriber is this thread's, and no other test races it.

use hworks::prelude::*;
use hworks::{Around, Call, Next, Reply};
use tracing::Instrument;

#[endpoint]
pub struct Whose {}

impl Endpoint for Whose {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/whose").allow_anonymous().idempotent();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        let span = tracing::Span::current();
        Ok(span
            .metadata()
            .map_or("none", |span| span.name())
            .to_owned())
    }
}

struct Spans;

impl Around for Spans {
    async fn around(&self, _: Call, next: Next) -> Reply {
        next.run()
            .instrument(tracing::info_span!("from-a-hook"))
            .await
    }
}

#[tokio::test]
async fn a_span_a_hook_set_reaches_handle() {
    let _tracing = tracing::subscriber::set_default(tracing_subscriber::registry());
    let app = App::new()
        .without_discovery()
        .endpoint::<Whose>()
        .around(Spans);
    let res = TestApp::new(app)
        .await
        .request(hworks::http::Method::POST, "/whose")
        .header("idempotency-key", "k")
        .send()
        .await;
    assert_eq!(res.json(), "from-a-hook");
}
