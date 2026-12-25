#![forbid(unsafe_code)]

// A deeply nested body must not overflow the stack, which would end the whole process. Each level
// of a wide type takes much stack in a debug build.

use std::collections::HashMap;

use hworks::http::Method;
use hworks::prelude::*;
use hworks::serde_json::{Value, json};

macro_rules! wide {
    ($($field:ident)*) => {
        #[dto]
        pub struct Wide {
            pub next: Option<Box<Wide>>,
            pub list: Option<Vec<Wide>>,
            $(pub $field: Option<String>,)*
        }

        #[request]
        pub struct Tree {
            pub next: Option<Box<Tree>>,
            $(pub $field: Option<String>,)*
        }

        // serde keeps what it buffers to pick a variant, and reads that with its own recursion,
        // which a type that holds itself sends all the way down.
        #[dto]
        #[serde(tag = "kind")]
        #[allow(clippy::large_enum_variant)]
        pub enum Loose {
            Branch {
                next: Box<Loose>,
                $($field: Option<String>,)*
            },
            Leaf,
        }

        #[dto]
        #[serde(untagged)]
        #[allow(clippy::large_enum_variant)]
        pub enum Either {
            Wide(Wide),
            Number(u32),
        }
    };
}

wide!(
    a0 a1 a2 a3 a4 a5 a6 a7 a8 a9 b0 b1 b2 b3 b4 b5 b6 b7 b8 b9 c0 c1 c2 c3 c4 c5 c6 c7 c8 c9
    d0 d1 d2 d3 d4 d5 d6 d7 d8 d9 e0 e1 e2 e3 e4 e5 e6 e7 e8 e9 f0 f1 f2 f3 f4 f5 f6 f7 f8 f9
);

// 8 KB held inline, which a debug build moves through many places on the stack.
type Pad = [[u64; 32]; 32];

#[dto]
#[serde(tag = "kind")]
#[allow(clippy::large_enum_variant)]
pub enum Heavy {
    Branch { next: Box<Heavy>, pad: Option<Pad> },
    Leaf,
}

#[dto]
pub struct Padded {
    pub next: Option<Box<Padded>>,
    pub pad: Option<Pad>,
}

#[dto]
#[serde(untagged)]
#[allow(clippy::large_enum_variant)]
pub enum Buffered {
    Padded(Padded),
    Number(u32),
}

#[request]
pub struct Holder {
    pub wide: Option<Wide>,
    pub loose: Option<Loose>,
    pub either: Option<Either>,
}

#[request]
pub struct Large {
    pub heavy: Option<Heavy>,
    pub buffered: Option<Buffered>,
}

#[request(form)]
pub struct Formed {
    pub wide: Option<Wide>,
}

macro_rules! endpoint {
    ($name:ident, $request:ty, $path:literal) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = $request;
            type Response = NoContent;

            fn configure(c: &mut Config<Self>) {
                c.post($path).allow_anonymous();
            }

            async fn handle(&self, _: $request) -> Result<NoContent> {
                Ok(NoContent)
            }
        }
    };
}

endpoint!(PostTree, Tree, "/tree");
endpoint!(PostHolder, Holder, "/holder");
endpoint!(PostFormed, Formed, "/formed");
endpoint!(PostLarge, Large, "/large");

const TAGGED: &str = "{\"kind\":\"Branch\",\"next\":";
const LEAF: &str = "{\"kind\":\"Leaf\"}";

fn nested(levels: usize, open: &str, inner: &str, close: &str) -> String {
    format!("{}{inner}{}", open.repeat(levels), close.repeat(levels))
}

async fn attack() {
    let app = App::new()
        .without_discovery()
        .endpoint::<PostTree>()
        .endpoint::<PostHolder>()
        .endpoint::<PostFormed>();
    let app = TestApp::new(app).await;
    let post = async |path: &str, body: String| {
        app.request(Method::POST, path)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
    };
    let next = |levels, inner| nested(levels, "{\"next\":", inner, "}");
    let listed = |levels, inner| nested(levels, "{\"list\":[", inner, "]}");
    let tagged = |levels, inner| nested(levels, TAGGED, inner, "}");

    // Right all the way down, wrong at the bottom, and deeper than is read at all.
    for (path, body, status) in [
        ("/tree", next(126, "{}"), 204),
        ("/tree", next(126, "{\"a0\":1}"), 400),
        ("/tree", next(100_000, "{}"), 400),
        ("/holder", format!("{{\"wide\":{}}}", next(125, "{}")), 204),
        (
            "/holder",
            format!("{{\"wide\":{}}}", next(125, "{\"a0\":1}")),
            400,
        ),
        ("/holder", format!("{{\"wide\":{}}}", listed(62, "{}")), 204),
        (
            "/holder",
            format!("{{\"wide\":{}}}", listed(62, "{\"a0\":1}")),
            400,
        ),
        // 32 tagged values are read inside each other, the leaf among them, and no more.
        (
            "/holder",
            format!("{{\"loose\":{}}}", tagged(31, LEAF)),
            204,
        ),
        (
            "/holder",
            format!("{{\"loose\":{}}}", tagged(32, LEAF)),
            413,
        ),
        (
            "/holder",
            format!("{{\"loose\":{}}}", tagged(31, "true")),
            400,
        ),
        (
            "/holder",
            format!("{{\"either\":{}}}", next(125, "{}")),
            204,
        ),
    ] {
        let response = post(path, body).await;
        assert_eq!(response.status(), status, "{path}: {}", response.text());
    }

    for (inner, status) in [("{}", 204), ("{\"a0\":1}", 400)] {
        let mut body = form_urlencoded::Serializer::new(String::new());
        body.append_pair("wide", &next(126, inner));
        let response = app
            .request(Method::POST, "/formed")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body.finish())
            .send()
            .await;
        assert_eq!(response.status(), status, "{}", response.text());
    }
    let response: Value = post("/tree", next(100_000, "{}")).await.json();
    assert_eq!(
        response["errors"],
        json!({"next": ["is nested too deeply"]})
    );
}

fn on_a_stack_of<F: Future<Output = ()> + 'static>(bytes: usize, run: fn() -> F) {
    let thread = std::thread::Builder::new()
        .stack_size(bytes)
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            runtime.block_on(run());
        });
    thread.unwrap().join().unwrap();
}

#[test]
fn a_deeply_nested_body_does_not_overflow_the_stack() {
    on_a_stack_of(512 * 1024, attack);
}

// 120 levels of 60 fields and more, on a thread of 2 MB, once ended the process.
async fn levels_that_ended_the_process() {
    let app = App::new().without_discovery().endpoint::<PostHolder>();
    let app = TestApp::new(app).await;
    for (inner, status) in [("{}", 204), ("{\"a0\":1}", 400)] {
        let wide = nested(119, "{\"next\":", inner, "}");
        let response = app
            .request(Method::POST, "/holder")
            .header("content-type", "application/json")
            .body(format!("{{\"wide\":{wide}}}"))
            .send()
            .await;
        assert_eq!(response.status(), status, "{}", response.text());
    }
}

#[test]
fn a_hundred_and_twenty_levels_of_a_wide_type_are_bound_on_a_2_mb_stack() {
    on_a_stack_of(2 * 1024 * 1024, levels_that_ended_the_process);
}

// Types that hold themselves and much inline, read from serde's buffer, whose recursion nothing
// grows the stack for on the way.
async fn large_values_read_from_the_buffer() {
    let app = App::new().without_discovery().endpoint::<PostLarge>();
    let app = TestApp::new(app).await;
    for (what, body) in [
        (
            "tagged",
            format!("{{\"heavy\":{}}}", nested(31, TAGGED, LEAF, "}")),
        ),
        (
            "plain inside untagged",
            format!("{{\"buffered\":{}}}", nested(125, "{\"next\":", "{}", "}")),
        ),
    ] {
        let response = app
            .request(Method::POST, "/large")
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await;
        assert_eq!(response.status(), 204, "{what}: {}", response.text());
    }
}

#[test]
fn large_values_in_serdes_buffer_do_not_overflow_the_stack() {
    on_a_stack_of(2 * 1024 * 1024, large_values_read_from_the_buffer);
}

// Every way in which one value can lie in another, each with much inline.
#[dto]
#[allow(clippy::large_enum_variant)]
pub enum Chain {
    One(Box<Chain>),
    Two(Box<Chain>, Option<Pad>),
    Named { next: Box<Chain>, pad: Option<Pad> },
    Shell(Shell),
    Map(HashMap<String, Chain>),
    List(Vec<Chain>),
    End,
}

#[dto]
pub struct Shell(Box<Chain>);

#[request]
pub struct Linked {
    pub chain: Option<Chain>,
    pub padded: Option<Padded>,
    pub free: Option<Value>,
}

endpoint!(PostLinked, Linked, "/linked");

async fn every_way_to_nest() {
    let app = App::new().without_discovery().endpoint::<PostLinked>();
    let app = TestApp::new(app).await;
    for (what, body) in [
        ("One", nested(120, "{\"One\":", "\"End\"", "}")),
        ("Two", nested(60, "{\"Two\":[", "\"End\"", ",null]}")),
        (
            "Named",
            nested(60, "{\"Named\":{\"next\":", "\"End\"", "}}"),
        ),
        ("Shell", nested(120, "{\"Shell\":", "\"End\"", "}")),
        ("Map", nested(60, "{\"Map\":{\"k\":", "\"End\"", "}}")),
        ("List", nested(60, "{\"List\":[", "\"End\"", "]}")),
    ]
    .map(|(what, chain)| (what, format!("{{\"chain\":{chain}}}")))
    .into_iter()
    .chain([
        (
            "padded",
            format!("{{\"padded\":{}}}", nested(120, "{\"next\":", "{}", "}")),
        ),
        (
            "free",
            format!("{{\"free\":{}}}", nested(120, "[", "1", "]")),
        ),
    ]) {
        let response = app
            .request(Method::POST, "/linked")
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await;
        assert_eq!(response.status(), 204, "{what}: {}", response.text());
    }
}

#[test]
fn no_way_to_nest_overflows_the_stack() {
    on_a_stack_of(2 * 1024 * 1024, every_way_to_nest);
}
