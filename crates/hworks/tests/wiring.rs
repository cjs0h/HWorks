#![forbid(unsafe_code)]

// Features that have to work together.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use hworks::http::{Method, StatusCode};
use hworks::prelude::*;
use hworks::serde_json::{Value, json};
use hworks::{CacheSettings, Problem, TestResponse};

const SECRET: &str = "a-test-secret-that-is-long-enough-for-hs256";
const COOKIE_KEY: &str = "a-test-cookie-key-of-at-least-32-bytes";

#[derive(Clone, Default)]
pub struct Log(Arc<Mutex<Vec<String>>>);

impl Log {
    fn add(&self, line: impl Into<String>) {
        self.0.lock().unwrap().push(line.into());
    }

    fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

fn bare() -> App {
    App::new().without_discovery()
}

fn cookies() -> CookieAuth {
    CookieAuth::new(COOKIE_KEY).valid_for(Duration::from_secs(600))
}

// Idempotency refuses what it cannot replay.

#[request(form)]
pub struct ImportRequest {
    pub rows: UploadStream,
}

macro_rules! refused {
    ($name:ident, $request:ty, $response:ty) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = $request;
            type Response = $response;

            fn configure(c: &mut Config<Self>) {
                c.post("/work").allow_anonymous().idempotent();
            }

            async fn handle(&self, _: $request) -> Result<$response> {
                Err(ApiError::not_found())
            }
        }
    };
}

refused!(Feed, (), EventStream<u32>);
refused!(Report, (), FileResponse);
refused!(Import, ImportRequest, NoContent);

#[test]
fn idempotent_refuses_event_streams_files_and_upload_streams() {
    let problems = |app: App| app.assemble().problems().to_vec();
    let not_kept = |name: &str, response: &str| {
        format!(
            "`{name}` is idempotent, but its response `{response}` cannot be stored and sent \
             again: remove idempotent() or use another response type"
        )
    };
    assert_eq!(
        problems(bare().endpoint::<Feed>()),
        [not_kept("Feed", "EventStream<u32>")]
    );
    assert_eq!(
        problems(bare().endpoint::<Report>()),
        [not_kept("Report", "FileResponse")]
    );
    assert_eq!(
        problems(bare().endpoint::<Import>()),
        [
            "`Import` is idempotent, but the field `rows` of `ImportRequest` streams its upload, \
             so a repeat cannot be compared: remove idempotent() or take the file as an \
             `UploadedFile`"
        ]
    );
}

// A stream call is built as a typed call is.

#[request(form)]
pub struct WatchRequest {
    pub symbol: String,
    #[claim("sub")]
    pub caller: String,
    pub logo: UploadedFile,
}

#[response]
#[derive(Debug, PartialEq)]
pub struct Watched {
    pub symbol: String,
    pub caller: String,
    pub logo: Vec<u8>,
}

#[endpoint]
pub struct Watch;

impl Endpoint for Watch {
    type Request = WatchRequest;
    type Response = EventStream<Watched>;

    fn configure(c: &mut Config<Self>) {
        // The test client has to name itself, or the request is refused.
        c.post("/watch")
            .throttle_by_header("x-client-id", 10, Duration::from_secs(60));
    }

    async fn handle(&self, req: WatchRequest) -> Result<EventStream<Watched>> {
        let watched = Watched {
            symbol: req.symbol,
            caller: req.caller,
            logo: req.logo.bytes().to_vec(),
        };
        Ok(EventStream::new("watched", |out| async move {
            out.send(watched).await
        }))
    }
}

#[tokio::test]
async fn a_stream_call_sends_a_form_the_user_and_the_client_name() {
    let app = TestApp::new(bare().jwt(Jwt::hs256(SECRET)).endpoint::<Watch>()).await;
    let mut events = app
        .as_user(Principal::new("ann"))
        .stream::<Watch>(WatchRequest {
            symbol: "A & B".to_owned(),
            caller: String::new(),
            logo: UploadedFile::new("logo.png", "image/png", vec![1, 2, 3]),
        })
        .await;
    assert_eq!(
        events.next().await,
        Some(Watched {
            symbol: "A & B".to_owned(),
            caller: "ann".to_owned(),
            logo: vec![1, 2, 3],
        })
    );
    assert_eq!(events.next().await, None);
}

// A cookie that cannot be set is a failure to every post-processor.

#[response]
pub struct Welcome {
    pub name: String,
}

#[processor]
pub struct Typed {
    log: Log,
}

impl PostProcessor<Oversized> for Typed {
    async fn run(&self, ctx: &mut PostContext<'_, Oversized>) -> Result<()> {
        self.log.add(match &ctx.result {
            Ok(_) => "typed: ok".to_owned(),
            Err(error) => format!("typed: {}", error.status().as_u16()),
        });
        Ok(())
    }
}

#[processor]
pub struct Global {
    log: Log,
}

impl GlobalPostProcessor for Global {
    async fn run(&self, ctx: &mut GlobalPostContext<'_>) -> Result<()> {
        self.log.add(format!("global: {}", ctx.status().as_u16()));
        Ok(())
    }
}

#[endpoint]
pub struct Oversized {
    cookies: CookieAuth,
}

impl Endpoint for Oversized {
    type Request = ();
    type Response = SignedIn<Welcome>;

    fn configure(c: &mut Config<Self>) {
        c.post("/login").allow_anonymous().post_processor::<Typed>();
    }

    async fn handle(&self, _: ()) -> Result<SignedIn<Welcome>> {
        let who = Principal::new("ann").claim("padding", "x".repeat(5000));
        let name = "ann".to_owned();
        Ok(self.cookies.sign_in(&who, Welcome { name }))
    }
}

#[tokio::test]
async fn post_processors_see_a_cookie_that_is_too_large_as_a_failure() {
    let log = Log::default();
    let app = bare()
        .cookie_auth(cookies())
        .service(log.clone())
        .global_post_processor::<Global>(Order::After)
        .endpoint::<Oversized>();
    let res = TestApp::new(app).await.call::<Oversized>(()).await;
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(res.header("set-cookie"), None);
    assert_eq!(res.problem().detail, None);
    assert_eq!(log.lines(), ["typed: 500", "global: 500"]);
}

// Validation of form requests.

#[dto]
pub struct Dimensions {
    #[validate(range(min = 1))]
    pub width: u32,
}

#[request(form)]
pub struct ProfileRequest {
    #[serde(rename = "display-name")]
    #[validate(length(min = 2))]
    pub display_name: String,
    #[header("x-tenant")]
    #[validate(length(min = 3))]
    pub tenant: String,
    pub size: Dimensions,
    pub sizes: Vec<Dimensions>,
}

#[request(form)]
pub struct GalleryRequest {
    #[serde(rename = "cover-title")]
    #[validate(length(min = 2))]
    pub title: String,
    pub size: Option<Dimensions>,
    #[validate(length(max = 1))]
    pub photos: Vec<UploadedFile>,
}

macro_rules! refusing {
    ($name:ident, $request:ty, $path:literal) => {
        #[endpoint]
        pub struct $name {
            log: Log,
        }

        impl Endpoint for $name {
            type Request = $request;
            type Response = NoContent;

            fn configure(c: &mut Config<Self>) {
                c.post($path).allow_anonymous();
            }

            async fn handle(&self, _: $request) -> Result<NoContent> {
                self.log.add(stringify!($name));
                Ok(NoContent)
            }
        }
    };
}

refusing!(Profile, ProfileRequest, "/profile");
refusing!(Gallery, GalleryRequest, "/gallery");

fn multipart(boundary: &str, parts: &[(&str, Option<&str>, &str)]) -> Vec<u8> {
    let mut body = String::new();
    for (name, file, data) in parts {
        body.push_str(&format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\""
        ));
        if let Some(file) = file {
            body.push_str(&format!("; filename=\"{file}\""));
        }
        body.push_str(&format!("\r\n\r\n{data}\r\n"));
    }
    body.push_str(&format!("--{boundary}--\r\n"));
    body.into_bytes()
}

fn errors(problem: &Problem) -> Vec<(&str, usize)> {
    let errors = problem.errors.iter();
    errors
        .map(|(name, all)| (name.as_str(), all.len()))
        .collect()
}

#[tokio::test]
async fn form_requests_are_validated_under_the_names_the_client_sends() {
    let log = Log::default();
    let app = bare()
        .service(log.clone())
        .endpoint::<Profile>()
        .endpoint::<Gallery>();
    let app = TestApp::new(app).await;

    let res = app
        .request(Method::POST, "/profile")
        .header("x-tenant", "ab")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(
            "display-name=a&size=%7B%22width%22%3A0%7D&\
             sizes=%7B%22width%22%3A1%7D&sizes=%7B%22width%22%3A0%7D",
        )
        .send()
        .await;
    assert_eq!(res.status(), 400);
    assert_eq!(
        errors(&res.problem()),
        [
            ("display-name", 1),
            ("size.width", 1),
            ("sizes[1].width", 1),
            ("x-tenant", 1),
        ]
    );

    let body = multipart(
        "b",
        &[
            ("cover-title", None, "a"),
            ("size", None, r#"{"width":0}"#),
            ("photos", Some("one.png"), "1"),
            ("photos", Some("two.png"), "2"),
        ],
    );
    let res = app
        .request(Method::POST, "/gallery")
        .header("content-type", "multipart/form-data; boundary=b")
        .body(body)
        .send()
        .await;
    assert_eq!(res.status(), 400);
    assert_eq!(
        errors(&res.problem()),
        [("cover-title", 1), ("photos", 1), ("size.width", 1)]
    );
    assert_eq!(log.lines(), Vec::<String>::new(), "no handler ran");
}

// Caching with cookie sign-in.

macro_rules! cached {
    ($name:ident, $path:literal, |$c:ident| $configure:expr) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = ();
            type Response = String;

            fn configure($c: &mut Config<Self>) {
                $c.get($path);
                $configure;
            }

            async fn handle(&self, _: ()) -> Result<String> {
                Ok("ok".to_owned())
            }
        }
    };
}

cached!(Shared, "/shared", |c| c.cache_with(
    CacheSettings::new(Duration::from_secs(60)).public()
));
cached!(Guest, "/guest", |c| c
    .allow_anonymous()
    .cache(Duration::from_secs(60)));
cached!(Own, "/own", |c| c.cache(Duration::from_secs(60)));

fn cached_app() -> App {
    bare()
        .jwt(Jwt::hs256(SECRET))
        .endpoint::<Shared>()
        .endpoint::<Guest>()
        .endpoint::<Own>()
}

fn vary(res: &TestResponse<Value>) -> Vec<String> {
    let values = res.headers().get_all("vary").iter();
    values
        .flat_map(|value| value.to_str().unwrap().split(','))
        .map(|name| name.trim().to_ascii_lowercase())
        .collect()
}

#[tokio::test]
async fn public_responses_vary_by_cookie_when_cookies_sign_in() {
    let app = TestApp::new(cached_app().cookie_auth(cookies())).await;
    let ann = app.as_user(Principal::new("ann"));
    let count = |res: &TestResponse<Value>, name: &str| {
        vary(res).iter().filter(|found| *found == name).count()
    };

    for (app, path) in [(&ann, "/shared"), (&app, "/guest"), (&ann, "/guest")] {
        let res = app.request(Method::GET, path).send().await;
        assert_eq!(res.status(), 200, "{path}");
        let control = res.header("cache-control").unwrap();
        if control.starts_with("public") {
            assert_eq!(count(&res, "cookie"), 1, "{path}: {:?}", vary(&res));
        }
    }
    let res = ann.request(Method::GET, "/shared").send().await;
    assert_eq!(res.header("cache-control"), Some("public, max-age=60"));
    assert_eq!(count(&res, "cookie"), 1);
    let res = app.request(Method::GET, "/guest").send().await;
    assert_eq!(res.header("cache-control"), Some("public, max-age=60"));
    assert_eq!(count(&res, "cookie"), 1);

    let res = ann.request(Method::GET, "/own").send().await;
    assert_eq!(res.header("cache-control"), Some("private, max-age=60"));
    assert_eq!(vary(&res), ["authorization", "cookie"]);
}

#[tokio::test]
async fn without_cookie_sign_in_public_responses_do_not_vary_by_cookie() {
    let app = TestApp::new(cached_app()).await;
    let ann = app.as_user(Principal::new("ann"));
    let res = ann.request(Method::GET, "/shared").send().await;
    assert_eq!(res.header("cache-control"), Some("public, max-age=60"));
    assert_eq!(vary(&res), Vec::<String>::new());
    let res = app.request(Method::GET, "/guest").send().await;
    assert_eq!(vary(&res), ["authorization"]);
}

// Idempotency compares multipart uploads by what they hold.

#[request(form)]
pub struct AvatarRequest {
    pub file: UploadedFile,
}

#[response]
pub struct Stored {
    pub text: String,
}

#[endpoint]
pub struct Avatar {
    log: Log,
}

impl Endpoint for Avatar {
    type Request = AvatarRequest;
    type Response = Stored;

    fn configure(c: &mut Config<Self>) {
        c.post("/avatar").allow_anonymous().idempotent();
    }

    async fn handle(&self, req: AvatarRequest) -> Result<Stored> {
        let text = String::from_utf8_lossy(req.file.bytes()).into_owned();
        self.log.add(text.clone());
        Ok(Stored { text })
    }
}

#[tokio::test]
async fn a_repeated_upload_is_recognised_whatever_its_boundary() {
    let log = Log::default();
    let app = bare().service(log.clone()).endpoint::<Avatar>();
    let app = TestApp::new(app).await;
    let send = async |boundary: &str, data: &str| {
        let body = multipart(boundary, &[("file", Some("a.txt"), data)]);
        app.request(Method::POST, "/avatar")
            .header("idempotency-key", "avatar-1")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send()
            .await
    };

    let first = send("first", "face").await;
    assert_eq!(first.status(), 200);
    let repeat = send("second", "face").await;
    assert_eq!(repeat.status(), 200);
    assert_eq!(repeat.json(), json!({ "text": "face" }));
    let changed = send("third", "other face").await;
    assert_eq!(changed.status(), 422);
    assert_eq!(log.lines(), ["face"], "the handler ran once");
}

// Forms and idempotency read multipart bodies with the same library.
#[test]
fn one_version_of_multer_is_built() {
    let lock = include_str!("../../../Cargo.lock");
    assert_eq!(lock.matches("name = \"multer\"\n").count(), 1);
}
