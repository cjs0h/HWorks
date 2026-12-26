#![forbid(unsafe_code)]

use std::fmt;
use std::sync::Mutex;

use hworks::http::Method;
use hworks::prelude::*;
use hworks::serde_json::json;
use hworks::{
    Around, Authenticator, BeforeAuth, BeforeRequest, Call, EndpointMeta, Finisher, Next, Reply,
    RequestHead, SignInScheme, ValidationError,
};

static ORDER: Mutex<Vec<&str>> = Mutex::new(Vec::new());

fn step(name: &'static str) {
    ORDER.lock().unwrap().push(name);
}

fn ordered(endpoint: &EndpointMeta) -> bool {
    endpoint.path == "/ordered"
}

fn mark_validated(_: &str) -> Result<(), ValidationError> {
    step("validate");
    Ok(())
}

#[request]
pub struct OrderedRequest {
    #[validate(custom(function = mark_validated))]
    pub name: String,
}

#[processor]
pub struct PreA;

impl<E: Endpoint<Request = OrderedRequest>> PreProcessor<E> for PreA {
    async fn run(&self, ctx: &mut PreContext<'_, E>) -> Result<()> {
        assert_eq!(ctx.request.name, "n");
        step("pre_a");
        Ok(())
    }
}

#[processor]
pub struct PreB;

impl<E: Endpoint> PreProcessor<E> for PreB {
    async fn run(&self, _: &mut PreContext<'_, E>) -> Result<()> {
        step("pre_b");
        Ok(())
    }
}

#[processor]
pub struct PostA;

impl<E: Endpoint> PostProcessor<E> for PostA {
    async fn run(&self, _: &mut PostContext<'_, E>) -> Result<()> {
        step("post_a");
        Ok(())
    }
}

#[processor]
pub struct PostB;

impl<E: Endpoint> PostProcessor<E> for PostB {
    async fn run(&self, _: &mut PostContext<'_, E>) -> Result<()> {
        step("post_b");
        Ok(())
    }
}

macro_rules! global_steps {
    ($($pre:ident => $pre_name:literal,)* ; $($post:ident => $post_name:literal,)*) => {
        $(
            #[processor]
            pub struct $pre;

            impl GlobalPreProcessor for $pre {
                async fn run(&self, ctx: &mut GlobalPreContext<'_>) -> Result<()> {
                    if ctx.route() == "/ordered" {
                        step($pre_name);
                    }
                    Ok(())
                }
            }
        )*
        $(
            #[processor]
            pub struct $post;

            impl GlobalPostProcessor for $post {
                async fn run(&self, ctx: &mut GlobalPostContext<'_>) -> Result<()> {
                    if ctx.route() == "/ordered" {
                        step($post_name);
                    }
                    Ok(())
                }
            }
        )*
    };
}

global_steps!(
    GlobalBefore => "global_pre_before", GlobalAfter => "global_pre_after", ;
    GlobalPostFirst => "global_post_before", GlobalPostLast => "global_post_after",
);

#[endpoint]
pub struct Ordered;

impl Endpoint for Ordered {
    type Request = OrderedRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/ordered")
            .policy(|_| {
                step("access");
                true
            })
            .pre_processor::<PreA>()
            .pre_processor::<PreB>()
            .post_processor::<PostA>()
            .post_processor::<PostB>();
    }

    async fn handle(&self, _: OrderedRequest) -> Result<String> {
        step("handle");
        Ok("done".into())
    }
}

struct LimitHook;

impl BeforeAuth for LimitHook {
    fn applies(&self, endpoint: &EndpointMeta) -> bool {
        ordered(endpoint)
    }

    async fn check(&self, request: BeforeRequest<'_>) -> Result<()> {
        assert_eq!(request.head.method, Method::POST);
        assert!(request.client.is_some());
        step("before_auth");
        Ok(())
    }
}

struct WrapHook;

impl Around for WrapHook {
    fn applies(&self, endpoint: &EndpointMeta) -> bool {
        ordered(endpoint)
    }

    async fn around(&self, call: Call, next: Next) -> Reply {
        assert_eq!(call.principal.as_ref().unwrap().id(), "spy");
        assert_eq!(call.body.as_deref(), Some(&br#"{"name":"n"}"#[..]));
        step("around:in");
        let reply = next.run().await;
        assert_eq!(reply.status(), 200);
        assert_eq!(reply.body().unwrap().as_ref(), b"\"done\"");
        assert!(reply.handled());
        step("around:out");
        reply
    }
}

struct FinishHook;

impl Finisher for FinishHook {
    fn applies(&self, endpoint: &EndpointMeta) -> bool {
        ordered(endpoint)
    }

    fn finish(&self, _: &EndpointMeta, _: &RequestHead, headers: &mut hworks::http::HeaderMap) {
        step("finish");
        headers.insert("x-finished", "yes".parse().unwrap());
    }
}

struct Spy;

impl Authenticator for Spy {
    fn scheme(&self) -> SignInScheme {
        SignInScheme::Custom("spy".into())
    }

    fn applies(&self, head: &RequestHead) -> bool {
        head.headers.contains_key("x-spy")
    }

    async fn authenticate(&self, _: &RequestHead) -> Result<Option<Principal>> {
        step("sign_in");
        Ok(Some(Principal::new("spy")))
    }
}

#[tokio::test]
async fn steps_run_in_order() {
    let app = App::new()
        .without_discovery()
        .endpoint::<Ordered>()
        .authenticator(Spy)
        .before_auth(LimitHook)
        .around(WrapHook)
        .on_finish(FinishHook)
        .global_post_processor::<GlobalPostLast>(Order::After)
        .global_pre_processor::<GlobalAfter>(Order::After)
        .global_pre_processor::<GlobalBefore>(Order::Before)
        .global_post_processor::<GlobalPostFirst>(Order::Before);
    let app = TestApp::new(app).await;

    let res = app
        .request(Method::POST, "/ordered")
        .header("x-spy", "1")
        .json(&json!({"name": "n"}))
        .send()
        .await;
    assert_eq!(res.status(), 200, "{}", res.text());
    assert_eq!(res.header("x-finished"), Some("yes"));
    assert_eq!(
        *ORDER.lock().unwrap(),
        [
            "before_auth",
            "sign_in",
            "access",
            "around:in",
            "validate",
            "global_pre_before",
            "pre_a",
            "pre_b",
            "global_pre_after",
            "handle",
            "global_post_before",
            "post_a",
            "post_b",
            "global_post_after",
            "around:out",
            "finish",
        ]
    );
}

#[derive(Clone, Default)]
pub struct Journal(std::sync::Arc<Mutex<Vec<String>>>);

impl Journal {
    fn write(&self, line: impl fmt::Display) {
        self.0.lock().unwrap().push(line.to_string());
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

#[derive(Default)]
pub struct Notes(Vec<String>);

#[request]
pub struct ActRequest {
    pub what: String,
}

#[processor]
pub struct Gate {
    journal: Journal,
    notes: RequestState<Notes>,
}

impl<E: Endpoint<Request = ActRequest>> PreProcessor<E> for Gate {
    async fn run(&self, ctx: &mut PreContext<'_, E>) -> Result<()> {
        self.notes
            .lock()
            .0
            .push(format!("gate saw {}", ctx.request.what));
        match ctx.request.what.as_str() {
            "block" => Err(ApiError::forbidden()),
            "pre-panic" => panic!("secret detail in a processor"),
            "rename" => {
                ctx.request.what = "renamed".into();
                Ok(())
            }
            _ => {
                self.journal.write(format!(
                    "gate {} {} {}",
                    ctx.method(),
                    ctx.route(),
                    ctx.header("x-extra").unwrap_or("-")
                ));
                Ok(())
            }
        }
    }
}

#[processor]
pub struct Rewrite {
    journal: Journal,
    notes: RequestState<Notes>,
}

impl<E: Endpoint<Response = String>> PostProcessor<E> for Rewrite {
    async fn run(&self, ctx: &mut PostContext<'_, E>) -> Result<()> {
        let outcome = match &ctx.result {
            Ok(body) => format!("ok {body}"),
            Err(error) => format!("error {}", error.status()),
        };
        self.journal
            .write(format!("rewrite {outcome}; {:?}", self.notes.lock().0));
        match &ctx.result {
            Err(error) if error.status() == 404 => ctx.result = Ok("recovered".into()),
            Err(error) if error.status() == 409 => return Err(ApiError::bad_request("changed")),
            Ok(body) if body == "veto" => ctx.result = Err(ApiError::conflict("vetoed")),
            _ => {}
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct Unmapped;

impl fmt::Display for Unmapped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("secret detail of a failure")
    }
}

impl std::error::Error for Unmapped {}

#[derive(Debug)]
pub struct Missing;

impl fmt::Display for Missing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("row not found in table users")
    }
}

impl std::error::Error for Missing {}

#[endpoint]
pub struct Act {
    journal: Journal,
    notes: RequestState<Notes>,
}

impl Endpoint for Act {
    type Request = ActRequest;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/act")
            .allow_anonymous()
            .pre_processor::<Gate>()
            .post_processor::<Rewrite>();
    }

    async fn handle(&self, req: ActRequest) -> Result<String> {
        self.journal
            .write(format!("handle {}; {:?}", req.what, self.notes.lock().0));
        match req.what.as_str() {
            "missing" => Err(ApiError::not_found()),
            "conflict" => Err(ApiError::conflict("twice")),
            "panic" => panic!("secret detail in handle"),
            "unmapped" => Err(Unmapped.into()),
            "mapped" => Err(Missing.into()),
            _ => Ok(req.what),
        }
    }
}

#[processor]
pub struct Stamp {
    journal: Journal,
}

impl GlobalPreProcessor for Stamp {
    async fn run(&self, ctx: &mut GlobalPreContext<'_>) -> Result<()> {
        if let Some(request) = ctx.request_as_mut::<ActRequest>()
            && request.what == "shout"
        {
            request.what = "SHOUT".into();
        }
        assert!(ctx.request_as::<OrderedRequest>().is_none());
        self.journal.write("stamp");
        Ok(())
    }
}

#[processor]
pub struct Watch {
    journal: Journal,
}

impl GlobalPostProcessor for Watch {
    async fn run(&self, ctx: &mut GlobalPostContext<'_>) -> Result<()> {
        let detail = ctx
            .error()
            .and_then(ApiError::detail)
            .unwrap_or("-")
            .to_owned();
        self.journal
            .write(format!("watch {} {detail}", ctx.status().as_u16()));
        if ctx.header("x-fail").is_some() {
            ctx.fail(ApiError::new(
                hworks::StatusCode::IM_A_TEAPOT,
                "replaced globally",
            ));
        }
        Ok(())
    }
}

async fn act_app(journal: &Journal) -> TestApp {
    let app = App::new()
        .without_discovery()
        .endpoint::<Act>()
        .service(journal.clone())
        .map_error::<Missing>(|_| ApiError::new(hworks::StatusCode::GONE, "it is gone"))
        .global_pre_processor::<Stamp>(Order::Before)
        .global_post_processor::<Watch>(Order::After);
    TestApp::new(app).await
}

async fn act(app: &TestApp, what: &str) -> hworks::TestResponse<hworks::serde_json::Value> {
    app.request(Method::POST, "/act")
        .header("x-extra", "e")
        .json(&json!({"what": what}))
        .send()
        .await
}

#[tokio::test]
async fn processors_see_the_request_and_share_state() {
    let journal = Journal::default();
    let app = act_app(&journal).await;
    for _ in 0..2 {
        let res = act(&app, "rename").await;
        assert_eq!(res.json(), "renamed");
        assert_eq!(
            journal.take(),
            [
                "stamp",
                "handle renamed; [\"gate saw rename\"]",
                "rewrite ok renamed; [\"gate saw rename\"]",
                "watch 200 -",
            ]
        );
    }

    let res = act(&app, "shout").await;
    assert_eq!(res.json(), "SHOUT");
    assert_eq!(journal.take()[1], "gate POST /act e");
}

#[tokio::test]
async fn an_error_in_a_pre_processor_stops_the_request() {
    let journal = Journal::default();
    let app = act_app(&journal).await;
    let res = act(&app, "block").await;
    assert_eq!(res.status(), 403);
    assert_eq!(journal.take(), ["stamp"]);
}

#[tokio::test]
async fn processors_do_not_run_for_a_rejected_request() {
    let journal = Journal::default();
    let app = act_app(&journal).await;
    let res = app
        .request(Method::POST, "/act")
        .json(&json!({}))
        .send()
        .await;
    assert_eq!(res.status(), 400);
    assert!(journal.take().is_empty());
}

#[tokio::test]
async fn post_processors_can_replace_the_outcome() {
    let journal = Journal::default();
    let app = act_app(&journal).await;

    let res = act(&app, "missing").await;
    assert_eq!(
        (res.status().as_u16(), res.json()),
        (200, json!("recovered"))
    );
    assert_eq!(journal.take().last().unwrap(), "watch 200 -");

    let res = act(&app, "veto").await;
    assert_eq!(res.status(), 409);
    assert_eq!(res.problem().detail.as_deref(), Some("vetoed"));

    let res = act(&app, "conflict").await;
    assert_eq!(res.status(), 400);
    assert_eq!(res.problem().detail.as_deref(), Some("changed"));

    journal.take();
    let res = app
        .request(Method::POST, "/act")
        .header("x-fail", "1")
        .json(&json!({"what": "fine"}))
        .send()
        .await;
    assert_eq!(res.status(), 418);
    assert_eq!(res.problem().detail.as_deref(), Some("replaced globally"));
    assert_eq!(journal.take().last().unwrap(), "watch 200 -");
}

#[tokio::test]
async fn failures_that_are_not_api_errors_reveal_nothing() {
    let journal = Journal::default();
    let app = act_app(&journal).await;
    for what in ["panic", "pre-panic", "unmapped"] {
        let res = act(&app, what).await;
        assert_eq!(res.status(), 500, "{what}");
        assert_eq!(res.header("content-type"), Some("application/problem+json"));
        assert_eq!(
            res.json(),
            json!({
                "type": "about:blank",
                "title": "Internal Server Error",
                "status": 500,
                "code": "internal_server_error",
            }),
            "{what}"
        );
        assert!(!res.text().contains("secret"), "{what}");
    }
    let lines = journal.take();
    assert!(lines.iter().any(|l| l.starts_with("rewrite error 500")));

    // The application keeps serving after a panic.
    assert_eq!(act(&app, "fine").await.status(), 200);
}

#[tokio::test]
async fn a_mapped_error_reaches_the_client_as_its_mapping() {
    let journal = Journal::default();
    let app = act_app(&journal).await;
    let res = act(&app, "mapped").await;
    assert_eq!(res.status(), 410, "{}", res.text());
    assert_eq!(res.problem().detail.as_deref(), Some("it is gone"));
    let lines = journal.take();
    assert!(
        lines.iter().any(|l| l.starts_with("rewrite error 410")),
        "{lines:?}"
    );
    assert_eq!(lines.last().unwrap(), "watch 410 it is gone");
}

#[tokio::test]
async fn a_later_mapping_for_the_same_type_wins() {
    let app = App::new()
        .without_discovery()
        .endpoint::<Act>()
        .service(Journal::default())
        .map_error::<Missing>(|_| ApiError::new(hworks::StatusCode::GONE, "the first"))
        .map_error::<Missing>(|_| ApiError::new(hworks::StatusCode::LOCKED, "the later"));
    let res = act(&TestApp::new(app).await, "mapped").await;
    assert_eq!(res.status(), 423, "{}", res.text());
}

// Cloned out of the services each time something that holds it is built.
pub struct Probe(Journal);

impl Clone for Probe {
    fn clone(&self) -> Self {
        self.0.write("endpoint built");
        Probe(self.0.clone())
    }
}

#[processor]
pub struct Early {
    journal: Journal,
}

impl<E: Endpoint> PreProcessor<E> for Early {
    async fn run(&self, _: &mut PreContext<'_, E>) -> Result<()> {
        self.journal.write("pre-processor");
        Ok(())
    }
}

#[endpoint]
pub struct Built {
    probe: Probe,
}

impl Endpoint for Built {
    type Request = ();
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/built").allow_anonymous().pre_processor::<Early>();
    }

    async fn handle(&self, _: ()) -> Result<NoContent> {
        self.probe.0.write("handle");
        Ok(NoContent)
    }
}

#[tokio::test]
async fn the_endpoint_is_built_before_the_pre_processors_run() {
    let journal = Journal::default();
    let app = App::new()
        .without_discovery()
        .endpoint::<Built>()
        .service(journal.clone())
        .service(Probe(journal.clone()));
    let app = TestApp::new(app).await;
    journal.take();
    let res = app.request(Method::GET, "/built").send().await;
    assert_eq!(res.status(), 204, "{}", res.text());
    assert_eq!(
        journal.take(),
        ["endpoint built", "pre-processor", "handle"]
    );
}
