#![forbid(unsafe_code)]

// What a body costs in memory beyond itself. One test, so that nothing else allocates meanwhile.

use std::collections::{BTreeMap, HashMap};

use hworks::axum::body::{Body, Bytes};
use hworks::axum::extract::Request;
use hworks::prelude::*;
use peak_alloc::PeakAlloc;
use serde_json::{Map, Value};
use tower::ServiceExt;

#[global_allocator]
static ALLOCATED: PeakAlloc = PeakAlloc;

const MB: usize = 1024 * 1024;
const BOUNDARY: &str = "X-TEST";

#[dto]
pub struct Nothing {}

// 384 bytes each, however little of it is sent.
macro_rules! wide {
    ($($field:ident)*) => {
        #[dto]
        pub struct Wide {
            $(pub $field: Option<String>,)*
        }
    };
}

wide!(a0 a1 a2 a3 a4 a5 a6 a7 a8 a9 b0 b1 b2 b3 b4 b5);

#[request]
pub struct Typed {
    pub wide: Option<Vec<Wide>>,
    pub boxed: Option<Vec<Box<Wide>>>,
    pub numbers: Option<Vec<u64>>,
}

// serde buffers what goes into an untagged or internally tagged enum, and what a dto flattens,
// and builds the lists from that.
#[dto]
#[serde(untagged)]
pub enum Either {
    Many(Vec<Wide>),
    One(u8),
}

#[dto]
#[serde(tag = "type")]
pub enum Tagged {
    Many { items: Vec<Wide> },
}

#[dto]
pub struct Part {
    pub items: Vec<Wide>,
}

#[dto]
pub struct Outer {
    #[serde(flatten)]
    pub part: Part,
}

#[request]
pub struct Loose {
    pub either: Option<Either>,
    pub points: Option<Either2>,
    pub tagged: Option<Tagged>,
    pub outer: Option<Outer>,
}

#[dto]
#[serde(untagged)]
pub enum Either2 {
    Pairs(Vec<(f64, f64)>),
    One(u8),
}

// A list makes room for four items with its first, and a node of a map for eleven entries.
#[request]
pub struct Free {
    pub values: Option<Vec<Value>>,
    pub value: Option<Value>,
    pub object: Option<Map<String, Value>>,
    pub maps: Option<Vec<BTreeMap<String, u32>>>,
    pub keyed: Option<Vec<BTreeMap<String, Wide>>>,
    pub rows: Option<Vec<Vec<Wide>>>,
    #[serde(flatten)]
    pub rest: HashMap<String, Value>,
}

// Three untagged enums inside each other: serde has three copies of the list at once.
#[dto]
#[serde(untagged)]
pub enum Innermost {
    Numbers(Vec<u32>),
    Flag(bool),
}

#[dto]
#[serde(untagged)]
pub enum Middle {
    Inner(Innermost),
    Text(String),
}

#[dto]
#[serde(untagged)]
pub enum Outermost {
    Middle(Middle),
    Nothing(()),
}

#[request]
pub struct Layered {
    pub layered: Outermost,
}

// Over a kilobyte, which an empty list or object builds.
#[dto]
#[derive(Default)]
#[serde(default)]
pub struct Big {
    pub pad: [[u64; 32]; 4],
    pub name: Option<String>,
}

#[dto]
#[serde(untagged)]
pub enum Bigs {
    Many(Vec<Big>),
    One(u8),
}

#[dto]
#[serde(tag = "type")]
pub enum TaggedBigs {
    Many { items: Vec<Big> },
}

#[dto]
#[serde(untagged)]
pub enum Boxes {
    Many(Vec<Box<Big>>),
    One(u8),
}

#[request]
pub struct Defaults {
    pub bigs: Option<Bigs>,
    pub tagged: Option<TaggedBigs>,
    pub boxes: Option<Boxes>,
}

// A type that holds itself through a tagged enum: serde moves what it buffered, level by level.
#[dto]
#[serde(tag = "kind")]
pub enum Shape {
    Group { items: Vec<Shape> },
    Dot { x: u32 },
}

#[request]
pub struct Drawing {
    pub shape: Shape,
}

#[dto]
pub struct Tree {
    pub c: Option<Vec<Tree>>,
}

#[request]
pub struct Hostile {
    pub text: Option<String>,
    pub items: Option<Vec<Nothing>>,
    pub tree: Option<Tree>,
    pub map: Option<HashMap<String, String>>,
}

#[request]
pub struct Open {
    #[serde(flatten)]
    pub rest: HashMap<String, String>,
}

#[request]
#[serde(deny_unknown_fields)]
pub struct Strict {
    pub text: Option<String>,
}

#[request(form)]
pub struct Note {
    pub text: Option<String>,
}

#[request(form)]
pub struct Upload {
    pub file: UploadedFile,
}

macro_rules! endpoint {
    ($name:ident, $request:ty, $path:literal $(, $limit:expr)?) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = $request;
            type Response = NoContent;

            fn configure(c: &mut Config<Self>) {
                c.post($path).allow_anonymous();
                $(c.max_body($limit);)?
            }

            async fn handle(&self, _: $request) -> Result<NoContent> {
                Ok(NoContent)
            }
        }
    };
}

endpoint!(PostHostile, Hostile, "/hostile");
endpoint!(PostOpen, Open, "/open");
endpoint!(PostStrict, Strict, "/strict");
endpoint!(PostNote, Note, "/note");
endpoint!(PostUpload, Upload, "/upload", 30 * MB);
endpoint!(PostTyped, Typed, "/typed");
endpoint!(PostLoose, Loose, "/loose");
endpoint!(PostFree, Free, "/free");
endpoint!(PostLayered, Layered, "/layered");
endpoint!(PostDefaults, Defaults, "/defaults");
endpoint!(PostDrawing, Drawing, "/drawing");

// A `BigDecimal` holds exactly what a float does: 750 digits of `1e-300`.
#[cfg(feature = "bigdecimal")]
#[request]
pub struct Exact {
    pub amounts: Vec<hworks::bigdecimal::BigDecimal>,
}

#[cfg(feature = "bigdecimal")]
endpoint!(PostExact, Exact, "/exact");

#[endpoint]
pub struct PostOnce;

impl Endpoint for PostOnce {
    type Request = Note;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/once").allow_anonymous().idempotent();
    }

    async fn handle(&self, _: Note) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[derive(Clone, Copy)]
enum Frames {
    Whole,
    Of(usize),
    // In pieces, with the length said up front.
    Announced(usize),
    // In pieces, with a greater length said up front.
    Claiming(usize, usize),
    // Whole, and then a frame with nothing in it.
    Trailed,
}

// What the request took at its peak beyond what was held before it.
async fn cost(
    app: &TestApp,
    path: &str,
    content_type: &str,
    body: Bytes,
    frames: Frames,
) -> (u16, usize) {
    let length = body.len();
    let pieces = |size: usize| {
        let body = body.clone();
        let count = body.len().div_ceil(size);
        Body::from_stream(futures_util::stream::iter((0..count).map(move |n| {
            let start = n * size;
            let end = (start + size).min(body.len());
            Ok::<_, std::io::Error>(body.slice(start..end))
        })))
    };
    let mut request = Request::post(path)
        .header("content-type", content_type)
        .header("idempotency-key", "k");
    let body = match frames {
        Frames::Whole => Body::from(body.clone()),
        Frames::Of(size) => pieces(size),
        Frames::Announced(size) => {
            request = request.header("content-length", length);
            pieces(size)
        }
        Frames::Claiming(size, claimed) => {
            request = request.header("content-length", claimed);
            pieces(size)
        }
        Frames::Trailed => Body::from_stream(futures_util::stream::iter(
            [body.clone(), Bytes::new()].map(Ok::<_, std::io::Error>),
        )),
    };
    let request = request.body(body).unwrap();
    let router = app.router();
    let before = ALLOCATED.current_usage();
    ALLOCATED.reset_peak_usage();
    let response = router.oneshot(request).await.unwrap();
    let peak = ALLOCATED.peak_usage();
    (response.status().as_u16(), peak.saturating_sub(before))
}

// `head`, then `piece` as often as fits under the default limit, then `tail`.
fn filled(head: &str, piece: &str, tail: &str) -> Bytes {
    let count = (2 * MB - head.len() - tail.len()) / piece.len();
    format!("{head}{}{tail}", piece.repeat(count)).into()
}

fn nested(head: &str, open: &str, close: &str, tail: &str) -> Bytes {
    let levels = (2 * MB - head.len() - tail.len()) / (open.len() + close.len());
    format!(
        "{head}{}{}{tail}",
        open.repeat(levels),
        close.repeat(levels)
    )
    .into()
}

#[tokio::test]
async fn hostile_bodies_cost_little_memory() {
    let app = App::new()
        .without_discovery()
        .endpoint::<PostHostile>()
        .endpoint::<PostOpen>()
        .endpoint::<PostStrict>()
        .endpoint::<PostNote>()
        .endpoint::<PostUpload>()
        .endpoint::<PostTyped>()
        .endpoint::<PostLoose>()
        .endpoint::<PostFree>()
        .endpoint::<PostLayered>()
        .endpoint::<PostDefaults>()
        .endpoint::<PostDrawing>()
        .endpoint::<PostOnce>();
    #[cfg(feature = "bigdecimal")]
    let app = app.endpoint::<PostExact>();
    let app = TestApp::new(app).await;
    let json = "application/json";

    let cases = [
        // Many tiny objects, where text belongs, where a list does, and under no field.
        ("/hostile", 400, filled("{\"text\":[", "{},", "{}]}")),
        ("/hostile", 204, filled("{\"items\":[", "{\"\":0},", "{}]}")),
        ("/hostile", 400, filled("{\"items\":[", "{},", "7]}")),
        ("/hostile", 204, filled("{\"junk\":[", "{\"\":0},", "{}]}")),
        ("/hostile", 400, filled("{\"tree\":[", "{\"\":0},", "{}]}")),
        ("/open", 400, filled("{\"junk\":[", "{\"\":0},", "{}]}")),
        // Deep nesting.
        ("/hostile", 204, nested("{\"junk\":", "[", "]", "}")),
        ("/hostile", 400, nested("{\"text\":", "[", "]", "}")),
        ("/hostile", 400, nested("{\"tree\":", "{\"c\":[", "]}", "}")),
        ("/open", 400, nested("{\"junk\":", "[", "]", "}")),
        // Many duplicate keys.
        ("/hostile", 204, filled("{", "\"\":0,", "\"\":0}")),
        ("/hostile", 400, filled("{", "\"text\":\"\",", "\"\":0}")),
        // A map cannot be told to have kept one of them, so each key takes room as a new one
        // does.
        (
            "/hostile",
            413,
            filled("{\"map\":{", "\"a\":\"\",", "\"a\":\"\"}}"),
        ),
        ("/open", 413, filled("{", "\"a\":\"\",", "\"a\":\"\"}")),
        // One very long key, which the answer must not repeat in full.
        ("/strict", 400, filled("{\"", "k", "\":0}")),
    ];
    for (number, (path, status, body)) in cases.into_iter().enumerate() {
        let size = body.len();
        let (answered, extra) = cost(&app, path, json, body, Frames::Whole).await;
        assert_eq!(answered, status, "case {number}");
        assert!(
            extra < 4 * size,
            "case {number}: {extra} bytes for a body of {size}"
        );
    }

    // A repeat is told by what is in the parts of a form, which are read before it is refused.
    let part = "--x\r\na:\r\n\r\n\r\n";
    let parts = filled("", part, "--x--\r\n");
    let size = parts.len();
    let form = "multipart/form-data; boundary=x";
    let (answered, extra) = cost(&app, "/once", form, parts, Frames::Whole).await;
    assert_eq!(answered, 400);
    assert!(extra < 2 * size, "{extra} bytes for a form of {size}");

    // What a list's items take in Rust has a budget, so it cannot grow far past the body.
    let numbers = {
        let ones = "1,".repeat(MB / 2 - 16);
        Bytes::from(format!("{{\"numbers\":[{ones}1]}}"))
    };
    for (status, body) in [
        (413, filled("{\"wide\":[", "{},", "{}]}")),
        (413, filled("{\"boxed\":[", "{},", "{}]}")),
        (204, numbers),
    ] {
        let size = body.len();
        let (answered, extra) = cost(&app, "/typed", json, body, Frames::Whole).await;
        assert_eq!(answered, status);
        // Twenty times the default limit.
        assert!(extra < 20 * 2 * MB, "{extra} bytes for a body of {size}");
    }

    #[cfg(feature = "bigdecimal")]
    for (status, number) in [
        (413, "1e-300,"),
        (413, "1e300,"),
        (413, "0.1,"),
        (413, "1,"),
    ] {
        let body = filled("{\"amounts\":[", number, "1]}");
        let (answered, extra) = cost(&app, "/exact", json, body, Frames::Whole).await;
        assert_eq!(answered, status, "{number}");
        assert!(extra < 20 * 2 * MB, "{number} {extra} bytes");
    }

    // What is buffered before it is built pays at once, for what it may become.
    let many = |key: &str, count: usize, item: &str| {
        let items = format!("{item},").repeat(count - 1);
        Bytes::from(format!("{{\"{key}\":[{items}{item}]}}"))
    };
    let wrapped = |start: &str, count: usize| {
        let items = "{},".repeat(count - 1);
        Bytes::from(format!("{{{start}[{items}{{}}]}}}}"))
    };
    for (status, body) in [
        (413, many("either", 500_000, "{}")),
        (
            413,
            wrapped("\"tagged\":{\"type\":\"Many\",\"items\":", 500_000),
        ),
        (413, wrapped("\"outer\":{\"items\":", 500_000)),
        (413, many("either", 100_000, "{}")),
        (204, many("either", 10_000, "{}")),
        // Lists are cheaper, so that many short ones, such as coordinates, still fit.
        (204, many("points", 60_000, "[1,2]")),
    ] {
        let size = body.len();
        let (answered, extra) = cost(&app, "/loose", json, body, Frames::Whole).await;
        assert_eq!(answered, status, "a body of {size}");
        assert!(extra < 20 * 2 * MB, "{extra} bytes for a body of {size}");
    }

    // A value that describes itself costs what it builds: every object and list in it.
    let keys = {
        let entries = (0..130_000).map(|n| format!("\"{n}\":{{\"\":0}}"));
        let entries = entries.collect::<Vec<_>>().join(",");
        Bytes::from(format!("{{{entries}}}"))
    };
    let small = |field: &str| filled(&format!("{{\"{field}\":["), "{\"\":0},", "{}]}");
    for (what, body) in [
        ("values", small("values")),
        ("a value", small("value")),
        (
            "an object",
            filled("{\"object\":{\"a\":[", "{\"\":0},", "{}]}}"),
        ),
        ("a key of the rest", small("other")),
        ("the rest", keys),
        ("short lists", filled("{\"value\":[", "[[0]],", "[]]}")),
        ("small maps", small("maps")),
        (
            "maps of wide values",
            filled("{\"keyed\":[", "{\"\":{}},", "{}]}"),
        ),
        (
            "short lists of wide items",
            filled("{\"rows\":[", "[{}],", "[]]}"),
        ),
    ] {
        let size = body.len();
        // Within the body limit, which answers 413 too.
        assert!(size <= 2 * MB, "{what}: {size}");
        let (answered, extra) = cost(&app, "/free", json, body, Frames::Whole).await;
        assert_eq!(answered, 413, "{what}: {extra} bytes for a body of {size}");
        assert!(
            extra < 20 * 2 * MB,
            "{what}: {extra} bytes for a body of {size}"
        );
    }

    // An ordinary document of a few hundred kilobytes is far inside that.
    let records = (0..3000).map(|n| {
        format!(
            "{{\"id\":{n},\"name\":\"item number {n}\",\"tags\":[\"a\",\"b\"],\
             \"detail\":{{\"score\":1.5,\"owner\":{{\"id\":7,\"name\":\"someone\"}}}}}}"
        )
    });
    let records = records.collect::<Vec<_>>().join(",");
    for field in ["values", "value", "other"] {
        let body = Bytes::from(format!("{{\"{field}\":[{records}]}}"));
        let size = body.len();
        assert!(size > 300 * 1024, "{size}");
        let (answered, extra) = cost(&app, "/free", json, body, Frames::Whole).await;
        assert_eq!(answered, 204, "{field}: a body of {size}");
        assert!(
            extra < 20 * 2 * MB,
            "{field}: {extra} bytes for a body of {size}"
        );
    }

    // What serde copies is paid for once for each copy, and what a list in its buffer is built
    // into is paid for by its type, however little was sent for it.
    let numbers = |count| many("layered", count, "1");
    let empty = |start: &str, count: usize, item: &str, end: &str| {
        let items = vec![item; count].join(",");
        Bytes::from(format!("{{{start}[{items}]{end}}}"))
    };
    let tagged = "\"tagged\":{\"type\":\"Many\",\"items\":";
    // A drawing of 31 groups inside each other, each with so many dots.
    let drawing = |dots: usize| {
        let dots = "{\"kind\":\"Dot\",\"x\":1},".repeat(dots);
        let open = format!("{{\"kind\":\"Group\",\"items\":[{dots}").repeat(31);
        let close = "]}".repeat(30);
        let body = format!("{{\"shape\":{open}{{\"kind\":\"Dot\",\"x\":1}}]}}{close}}}");
        Bytes::from(body)
    };
    for (what, path, status, body) in [
        ("copied thrice", "/layered", 413, numbers(250_000)),
        ("a few copied thrice", "/layered", 204, numbers(100_000)),
        (
            "empty lists",
            "/defaults",
            413,
            empty("\"bigs\":", 50_000, "[]", ""),
        ),
        (
            "a few of them",
            "/defaults",
            204,
            empty("\"bigs\":", 5_000, "[]", ""),
        ),
        (
            "in a tagged enum",
            "/defaults",
            413,
            empty(tagged, 50_000, "[]", "}"),
        ),
        (
            "boxed",
            "/defaults",
            413,
            empty("\"boxes\":", 50_000, "[]", ""),
        ),
        ("a drawing", "/drawing", 204, drawing(300)),
        ("a large drawing", "/drawing", 204, drawing(2_000)),
    ] {
        let size = body.len();
        assert!(size <= 2 * MB, "{what}: {size}");
        let (answered, extra) = cost(&app, path, json, body, Frames::Whole).await;
        assert_eq!(
            answered, status,
            "{what}: {extra} bytes for a body of {size}"
        );
        assert!(
            extra < 20 * 2 * MB,
            "{what}: {extra} bytes for a body of {size}"
        );
    }

    // A body in pieces of one byte is one buffer all the same.
    let urlencoded = "application/x-www-form-urlencoded";
    let long = "a".repeat(MB / 2);
    for (path, content_type, body) in [
        ("/note", urlencoded, Bytes::from(format!("text={long}"))),
        (
            "/hostile",
            json,
            Bytes::from(format!("{{\"text\":\"{long}\"}}")),
        ),
    ] {
        let size = body.len();
        let (status, extra) = cost(&app, path, content_type, body, Frames::Of(1)).await;
        assert_eq!(status, 204, "{path}");
        assert!(
            extra < 4 * size,
            "{path}: {extra} bytes for a body of {size}"
        );
    }

    // What a client only says it will send is not taken before it sends it.
    let body = Bytes::from(format!("{{\"text\":\"{}\"}}", "a".repeat(1000)));
    let frames = Frames::Claiming(100, 2 * MB);
    let (status, extra) = cost(&app, "/hostile", json, body, frames).await;
    assert_eq!(status, 204);
    assert!(extra < MB / 4, "{extra} bytes for a body of 1 KB");

    // A file is a slice of the body, not a copy of it.
    let mut upload = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a\"\r\n\r\n"
    )
    .into_bytes();
    upload.resize(upload.len() + 20 * MB, b'x');
    upload.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    let upload = Bytes::from(upload);
    let multipart = format!("multipart/form-data; boundary={BOUNDARY}");
    let size = upload.len();

    let (status, extra) = cost(&app, "/upload", &multipart, upload.clone(), Frames::Whole).await;
    assert_eq!(status, 204);
    assert!(
        extra < size * 3 / 10,
        "{extra} bytes beyond a body of {size}"
    );

    // An empty frame does not have it gathered.
    let frames = Frames::Trailed;
    let (status, extra) = cost(&app, "/upload", &multipart, upload.clone(), frames).await;
    assert_eq!(status, 204);
    assert!(
        extra < size * 3 / 10,
        "{extra} bytes beyond a body of {size}"
    );

    // Arriving in pieces, the body is gathered once.
    let frames = Frames::Announced(16 * 1024);
    let (status, extra) = cost(&app, "/upload", &multipart, upload, frames).await;
    assert_eq!(status, 204);
    assert!(extra < size * 13 / 10, "{extra} bytes for a body of {size}");
}
