#![forbid(unsafe_code)]

// Values whose text says little of what it costs to read them, or to use them.

use hworks::http::Method;
use hworks::prelude::*;
use hworks::serde_json::{Value, json};
use hworks::url::Url;

macro_rules! endpoint {
    ($name:ident, $request:ty, $method:ident $path:literal) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = $request;
            type Response = NoContent;

            fn configure(c: &mut Config<Self>) {
                c.$method($path).allow_anonymous();
            }

            async fn handle(&self, _: $request) -> Result<NoContent> {
                Ok(NoContent)
            }
        }
    };
}

#[request]
pub struct Links {
    #[serde(default)]
    pub site: Option<Url>,
    #[serde(default)]
    pub all: Vec<Url>,
}

endpoint!(PostLinks, Links, post "/links");

async fn answer(app: &TestApp, path: &str, body: String) -> (u16, Value) {
    let request = app.request(Method::POST, path);
    let request = request.header("content-type", "application/json");
    let response: hworks::TestResponse<Value> = request.body(body).send().await;
    let errors = match response.status().as_u16() {
        400 => json!(response.problem().errors),
        _ => Value::Null,
    };
    (response.status().as_u16(), errors)
}

#[tokio::test]
async fn a_url_has_a_host_that_can_be_one() {
    let app = TestApp::new(App::new().without_discovery().endpoint::<PostLinks>()).await;
    let site = |url: &str| json!({"site": url}).to_string();
    for url in [
        "https://example.com/path".to_owned(),
        "https://bücher.example".to_owned(),
        // Only the host is short.
        format!("https://example.com/{}", "é".repeat(100_000)),
        format!("data:text/plain,{}", "a".repeat(100_000)),
        format!("file:///{}", "a".repeat(100_000)),
        format!("http://{}/", "a.".repeat(126)),
    ] {
        let (status, errors) = answer(&app, "/links", site(&url)).await;
        assert_eq!(status, 204, "{} {errors}", &url[..20]);
    }
    let invalid = (400, json!({"site": ["is invalid"]}));
    for (scheme, letters) in [
        ("http://", "a"),
        ("HTTPS:", "é"),
        ("ftp:\\\\", "字"),
        ("file://", "é"),
        ("w\ts://user@", "é"),
    ] {
        let url = format!("{scheme}{}/", letters.repeat(1_100 / letters.len()));
        assert_eq!(
            answer(&app, "/links", site(&url)).await,
            invalid,
            "{scheme}"
        );
    }
}

#[tokio::test]
async fn a_request_holds_only_so_many_international_hosts() {
    let app = TestApp::new(App::new().without_discovery().endpoint::<PostLinks>()).await;
    for (letters, most) in [("é", 32), ("%C3%A9", 32), ("xn--4ca.", 32), ("a.", 1_000)] {
        // 1,000 bytes of host each.
        let url = format!("http://{}/", letters.repeat(1_000 / letters.len()));
        for (count, status) in [(most, 204), (most + 1, 413)] {
            let body = json!({"all": vec![&url; count]}).to_string();
            let expected = if letters == "a." { 204 } else { status };
            let (status, errors) = answer(&app, "/links", body).await;
            assert_eq!(status, expected, "{count} of {letters}: {errors}");
        }
    }
}

#[dto]
#[serde(untagged)]
pub enum Small {
    One(f32),
    Many(Vec<f32>),
    Named { x: Option<f32> },
}

#[dto]
#[serde(tag = "kind")]
pub enum Tagged {
    Point { x: f32 },
}

#[request]
pub struct Floats {
    pub plain: Option<f32>,
    pub list: Option<Vec<f32>>,
    pub either: Option<Small>,
    pub tagged: Option<Tagged>,
    pub wide: Option<f64>,
}

#[endpoint]
pub struct PostFloats;

impl Endpoint for PostFloats {
    type Request = Floats;
    type Response = bool;

    fn configure(c: &mut Config<Self>) {
        c.post("/floats").allow_anonymous();
    }

    async fn handle(&self, r: Floats) -> Result<bool> {
        let mut all: Vec<f32> = r
            .plain
            .into_iter()
            .chain(r.list.into_iter().flatten())
            .collect();
        match r.either {
            Some(Small::One(one)) => all.push(one),
            Some(Small::Many(many)) => all.extend(many),
            Some(Small::Named { x }) => all.extend(x),
            None => {}
        }
        all.extend(r.tagged.map(|Tagged::Point { x }| x));
        Ok(all.iter().all(|one| one.is_finite()))
    }
}

// serde makes infinity of a number that an `f32` cannot hold.
#[tokio::test]
async fn a_number_that_a_type_cannot_hold_is_refused_wherever_it_is() {
    let app = TestApp::new(App::new().without_discovery().endpoint::<PostFloats>()).await;
    for (number, status) in [
        ("3.4e38", 200),
        ("-1e-60", 200),
        ("7", 200),
        ("3.5e38", 400),
        ("-1e39", 400),
        (&format!("1{}", "0".repeat(39)), 400),
    ] {
        for (field, body) in [
            ("plain", number.to_owned()),
            ("list", format!("[1, {number}]")),
            ("either", number.to_owned()),
            ("either", format!("[1, {number}]")),
            ("either", format!("{{\"x\": {number}}}")),
            (
                "tagged",
                format!("{{\"x\": {number}, \"kind\": \"Point\"}}"),
            ),
        ] {
            let body = format!("{{\"{field}\": {body}}}");
            let request = app.request(Method::POST, "/floats");
            let request = request.header("content-type", "application/json");
            let response: hworks::TestResponse<Value> = request.body(body.clone()).send().await;
            assert_eq!(response.status(), status, "{body}");
            if status == 200 {
                assert_eq!(response.text(), "true", "{body}");
            }
        }
    }
    assert_eq!(
        answer(&app, "/floats", "{\"wide\":1e39}".to_owned())
            .await
            .0,
        200
    );
}

#[cfg(feature = "bigdecimal")]
mod decimals {
    use std::collections::HashSet;

    use hworks::bigdecimal::BigDecimal;

    use super::*;

    #[request]
    pub struct Amounts {
        #[serde(default)]
        pub one: Option<BigDecimal>,
        #[serde(default)]
        pub all: Vec<BigDecimal>,
        #[serde(default)]
        pub set: HashSet<BigDecimal>,
    }

    #[dto]
    #[serde(untagged)]
    pub enum Either {
        Set(HashSet<BigDecimal>),
        One(BigDecimal),
    }

    // What serde reads out of a buffer of its own.
    #[request]
    pub struct Buffered {
        pub either: Either,
    }

    #[request]
    pub struct Asked {
        pub set: HashSet<BigDecimal>,
    }

    endpoint!(PostAmounts, Amounts, post "/amounts");
    endpoint!(PostBuffered, Buffered, post "/buffered");
    endpoint!(GetAsked, Asked, get "/asked");

    async fn app() -> TestApp {
        let app = App::new().without_discovery();
        let app = app.endpoint::<PostAmounts>().endpoint::<PostBuffered>();
        TestApp::new(app.endpoint::<GetAsked>()).await
    }

    fn out_of_range(field: &str) -> (u16, Value) {
        (400, json!({field: ["is out of range"]}))
    }

    // Putting `1e9000000000000000000` into a set writes all of its zeros, which ends the process.
    #[tokio::test]
    async fn a_decimal_has_only_so_many_digits() {
        let app = app().await;
        for number in [
            "\"12.50\"",
            "\"-1.5e-20\"",
            "0.1",
            "7",
            "1e300",
            "5e-324",
            &format!("\"{}\"", "7".repeat(16_384)),
            "\"1e16383\"",
            "\"1e-16383\"",
        ] {
            for field in [format!("\"one\":{number}"), format!("\"set\":[{number}]")] {
                let (status, errors) = answer(&app, "/amounts", format!("{{{field}}}")).await;
                assert_eq!(status, 204, "{:.40} {errors}", field);
            }
        }
        for number in [
            "1e9000000000000000000",
            "1E9000000000000000000",
            "1e+9000000000000000000",
            "1e-9000000000000000000",
            "1e16384",
            "1e0000000000000000000000016384",
            // The type takes the digits after the point off an exponent of up to 128 bits, and
            // holds what is left in 64.
            "1.5e9223372036854775808",
            "0.00001e+9223372036854775812",
            "1e-9223372036854775808",
            "1e99999999999999999999999999999999999999999999",
            &"7".repeat(16_385),
        ] {
            let body = format!("{{\"one\":\"{number}\"}}");
            let answered = answer(&app, "/amounts", body).await;
            assert_eq!(answered, out_of_range("one"), "{number:.40}");
            let body = format!("{{\"set\":[\"{number}\"]}}");
            let answered = answer(&app, "/amounts", body).await;
            assert_eq!(answered, out_of_range("set[0]"), "{number:.40}");
            let body = format!("{{\"either\":[\"{number}\"]}}");
            let (status, _) = answer(&app, "/buffered", body).await;
            assert_eq!(status, 400, "{number:.40}");
        }
        for (number, status) in [
            ("1.5e3", 204),
            ("1e9000000000000000000", 400),
            ("1.5e9223372036854775808", 400),
        ] {
            let path = format!("/asked?set={number}");
            let request = app.request(Method::GET, &path);
            let response: hworks::TestResponse<Value> = request.send().await;
            assert_eq!(response.status(), status, "{number}");
        }
    }

    // Each of these is short to send, and has thousands of zeros to write.
    #[tokio::test]
    async fn the_zeros_of_a_decimal_are_work() {
        let app = app().await;
        let set = |count: usize| {
            let numbers: Vec<String> = (1..=count).map(|n| format!("{n}e16000")).collect();
            json!({"set": numbers}).to_string()
        };
        assert_eq!(answer(&app, "/amounts", set(4)).await.0, 204);
        assert_eq!(answer(&app, "/amounts", set(5)).await.0, 413);
    }
}
