#![forbid(unsafe_code)]

use hworks::axum::response::Redirect;
use hworks::http::{HeaderName, HeaderValue, Method, header};
use hworks::prelude::*;
use hworks::serde_json::{Value, json};
use hworks::{Problem, Reply, RequestHead, Respond, ResponseDoc, StatusCode};

#[response]
#[derive(Debug, PartialEq)]
pub struct User {
    pub id: u32,
}

macro_rules! get {
    ($name:ident at $path:literal -> $response:ty $body:block) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = ();
            type Response = $response;

            fn configure(c: &mut Config<Self>) {
                c.get($path).allow_anonymous();
            }

            async fn handle(&self, _: ()) -> Result<$response> $body
        }
    };
}

get!(One at "/one" -> User { Ok(User { id: 1 }) });
get!(Many at "/many" -> Vec<User> { Ok(vec![User { id: 1 }, User { id: 2 }]) });
get!(Made at "/made" -> Created<User> { Ok(Created(User { id: 3 })) });
get!(MadeAt at "/made-at" -> Created<User> { Ok(Created::at("/users/4", User { id: 4 })) });
get!(Queued at "/queued" -> Accepted<User> { Ok(Accepted(User { id: 5 })) });
get!(Gone at "/gone" -> NoContent { Ok(NoContent) });
get!(Moved at "/moved" -> Raw { Ok(Raw::new(Redirect::to("/elsewhere"))) });
get!(BadLocation at "/bad-location" -> Created<User> {
    Ok(Created::at("line\nbreak", User { id: 6 }))
});

pub struct Csv(Vec<User>);

impl Respond for Csv {
    type Body = Value;

    fn doc() -> ResponseDoc {
        let mut doc = ResponseDoc::empty(StatusCode::OK);
        doc.content_type = Some("text/csv");
        doc.headers.push(("Content-Disposition", "The file name"));
        doc.storable = false;
        doc
    }

    fn status(&self) -> StatusCode {
        StatusCode::OK
    }

    async fn respond(self, head: &RequestHead) -> Result<Reply> {
        let rows: Vec<String> = self.0.iter().map(|u| u.id.to_string()).collect();
        let mut reply = Reply::new(StatusCode::OK, Default::default(), rows.join("\n"));
        reply
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/csv"));
        let path = HeaderValue::try_from(head.uri.path()).map_err(ApiError::internal)?;
        reply.headers_mut().insert("x-path", path);
        Ok(reply)
    }
}

get!(Export at "/export" -> Csv { Ok(Csv(vec![User { id: 7 }, User { id: 8 }])) });

#[request]
pub struct FailRequest {
    pub how: String,
}

#[endpoint]
pub struct Fail;

impl Endpoint for Fail {
    type Request = FailRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/fail").allow_anonymous();
    }

    async fn handle(&self, req: FailRequest) -> Result<NoContent> {
        Err(match req.how.as_str() {
            "bad_request" => ApiError::bad_request("that is not right"),
            "invalid" => ApiError::invalid("email", "is already registered"),
            "unauthorized" => ApiError::unauthorized(),
            "forbidden" => ApiError::forbidden(),
            "not_found" => ApiError::not_found(),
            "conflict" => ApiError::conflict("already done"),
            "teapot" => ApiError::new(StatusCode::IM_A_TEAPOT, "no coffee").with_header(
                HeaderName::from_static("retry-after"),
                HeaderValue::from_static("9"),
            ),
            "internal" => ApiError::internal("the disk at /var/secret is full"),
            "fields" => {
                let mut errors = FieldErrors::new();
                errors.add("name", "is taken");
                errors.add("name", "is too long");
                errors.add("email", "is taken");
                errors.into_result()?;
                unreachable!()
            }
            "relayed" => ApiError::from(Problem {
                kind: "about:blank".into(),
                title: "Payment Required".into(),
                status: 402,
                code: "payment_required".into(),
                detail: Some("top up first".into()),
                errors: Default::default(),
            }),
            _ => {
                let number: u8 = req.how.parse()?;
                ApiError::bad_request(number.to_string())
            }
        })
    }
}

async fn app() -> TestApp {
    TestApp::new(App::new()).await
}

#[tokio::test]
async fn every_response_shape() {
    let app = app().await;
    let res = app.call::<One>(()).await;
    assert_eq!(res.status(), 200);
    assert_eq!(res.header("content-type"), Some("application/json"));
    assert_eq!(res.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(res.body(), User { id: 1 });

    assert_eq!(app.call::<Many>(()).await.body().len(), 2);

    let res = app.call::<Made>(()).await;
    assert_eq!((res.status().as_u16(), res.header("location")), (201, None));
    let res = app.call::<MadeAt>(()).await;
    assert_eq!(
        (res.status().as_u16(), res.header("location")),
        (201, Some("/users/4"))
    );
    assert_eq!(res.body(), User { id: 4 });

    assert_eq!(app.call::<Queued>(()).await.status(), 202);

    let res = app.call::<Gone>(()).await;
    assert_eq!(res.status(), 204);
    assert!(res.bytes().is_empty());
    assert_eq!(res.json(), Value::Null);
    res.body();

    let res = app.call::<Moved>(()).await;
    assert_eq!(
        (res.status().as_u16(), res.header("location")),
        (303, Some("/elsewhere"))
    );

    let res = app.call::<BadLocation>(()).await;
    assert_eq!(res.status(), 500);

    let res = app.call::<Export>(()).await;
    assert_eq!(res.header("content-type"), Some("text/csv"));
    assert_eq!(res.header("x-path"), Some("/export"));
    assert_eq!(res.text(), "7\n8");
}

#[tokio::test]
async fn every_error_becomes_a_problem_body() {
    let app = app().await;
    let fail = async |how: &str| {
        app.request(Method::GET, format!("/fail?how={how}"))
            .send()
            .await
    };
    let cases = [
        ("bad_request", 400, "Bad Request", Some("that is not right")),
        ("unauthorized", 401, "Unauthorized", None),
        ("forbidden", 403, "Forbidden", None),
        ("not_found", 404, "Not Found", None),
        ("conflict", 409, "Conflict", Some("already done")),
        ("teapot", 418, "I'm a teapot", Some("no coffee")),
        ("internal", 500, "Internal Server Error", None),
        ("relayed", 402, "Payment Required", Some("top up first")),
        ("x", 500, "Internal Server Error", None),
    ];
    for (how, status, title, detail) in cases {
        let res = fail(how).await;
        assert_eq!(res.status(), status, "{how}");
        assert_eq!(
            res.header("content-type"),
            Some("application/problem+json"),
            "{how}"
        );
        let code = title.to_lowercase().replace(' ', "_").replace('\'', "");
        let mut expected =
            json!({"type": "about:blank", "title": title, "status": status, "code": code});
        if let Some(detail) = detail {
            expected["detail"] = detail.into();
        }
        assert_eq!(res.json(), expected, "{how}");
    }
    assert_eq!(fail("teapot").await.header("retry-after"), Some("9"));

    let res = fail("invalid").await;
    assert_eq!(
        res.json(),
        json!({
            "type": "about:blank", "title": "One or more fields are invalid", "status": 400,
            "code": "validation_failed",
            "errors": {"email": ["is already registered"]},
        })
    );
    assert_eq!(
        fail("fields").await.problem().errors["name"],
        ["is taken", "is too long"]
    );
}

#[tokio::test]
async fn unknown_paths_and_methods_answer_with_problems() {
    let app = app().await;
    let res = app.request(Method::GET, "/nowhere").send().await;
    assert_eq!(res.status(), 404);
    assert_eq!(res.problem().title, "Not Found");
    let res = app.request(Method::DELETE, "/one").send().await;
    assert_eq!(res.status(), 405);
    assert_eq!(res.problem().status, 405);
    assert!(
        res.header("allow")
            .is_some_and(|allow| allow.contains("GET"))
    );

    let res = app.request(Method::HEAD, "/one").send().await;
    assert_eq!(res.status(), 200);
}

#[tokio::test]
async fn each_response_type_describes_itself() {
    let app = app().await;
    let doc = |name: &str| {
        let model = app.model();
        let meta = model.endpoints().iter().find(|e| e.name == name).unwrap();
        meta.response.doc.clone()
    };
    let one = doc("One");
    assert_eq!(one.status, 200);
    assert_eq!(one.content_type, Some("application/json"));
    let mut generator = hworks::schemars::SchemaGenerator::default();
    let schema = (one.schema.unwrap())(&mut generator);
    assert!(schema.get("$ref").is_some());

    assert_eq!(doc("Made").status, 201);
    assert_eq!(doc("Made").headers[0].0, "Location");
    assert_eq!(doc("Queued").status, 202);
    assert_eq!(doc("Gone").status, 204);
    assert!(doc("Gone").schema.is_none());
    assert!(doc("Moved").schema.is_none());
    let export = doc("Export");
    assert_eq!(export.content_type, Some("text/csv"));
    assert!(!export.storable);
}
