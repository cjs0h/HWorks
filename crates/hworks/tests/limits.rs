#![forbid(unsafe_code)]
// What a body costs, in a server of its own, by what the kernel counted: at most twice the budget,
// which is 8 times the body limit, whether the body is bound or refused, and at most a second in a
// release build. Each type here once took far more, or ended the process.
#![cfg(target_os = "linux")]
#![allow(clippy::large_enum_variant)]

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use hworks::prelude::*;
use hworks::serde_json::Value;
use indexmap::IndexMap;

const MB: usize = 1024 * 1024;
// The default body limit is 2 MiB.
const TWICE_THE_BUDGET: usize = 2 * 8 * 2 * MB;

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

// 1. A number builds an item of the enum's largest size.

#[dto]
#[serde(untagged)]
pub enum Kilobyte {
    Block([[u64; 32]; 4]),
    Number(u32),
}

#[dto]
#[serde(untagged)]
pub enum Small {
    Block([u64; 18]),
    Number(u32),
}

#[dto]
#[serde(tag = "type")]
pub enum Cells<T> {
    Grid { cells: Vec<T> },
}

#[request]
pub struct Sheet {
    pub large: Option<Cells<Kilobyte>>,
    pub small: Option<Cells<Small>>,
}

endpoint!(PostSheet, Sheet, "/cells");

// 2. A request that flattens a map of itself.

#[request]
pub struct Nest {
    #[serde(flatten)]
    pub rest: HashMap<String, Nest>,
}

endpoint!(PostNest, Nest, "/nest");

// 3. Recursion behind a type macro, and behind an alias of a map that is not validated.

macro_rules! listed {
    ($item:ty) => {
        Vec<$item>
    };
}

#[dto]
#[serde(untagged)]
pub enum Chain {
    More(listed!(Chain)),
    Leaf(u32),
}

pub type Branches = IndexMap<String, Branching>;

#[dto]
#[serde(untagged)]
pub enum Branching {
    More(#[validate(skip)] Branches),
    Leaf(u32),
}

#[request]
pub struct Behind {
    pub chain: Option<Chain>,
    pub branching: Option<Branching>,
}

endpoint!(PostBehind, Behind, "/behind");

// 4. Four variants that share the inner field, each tried in turn at every level.

#[dto]
#[serde(untagged)]
pub enum Retry {
    A { inner: Box<Retry>, a: u32 },
    B { inner: Box<Retry>, b: u32 },
    C { inner: Box<Retry>, c: u32 },
    D { inner: Box<Retry>, d: u32 },
    Leaf(Vec<u32>),
}

#[request]
pub struct Retried {
    pub retry: Retry,
}

endpoint!(PostRetried, Retried, "/retried");

// 5. A node of a map for each of many small maps.

#[dto]
#[serde(tag = "type")]
pub enum Maps {
    All {
        maps: Vec<BTreeMap<String, Kilobyte>>,
    },
}

#[request]
pub struct Mapped {
    pub maps: Maps,
}

endpoint!(PostMapped, Mapped, "/maps");

// 6. A flattened struct that holds itself: through a part, whose fields serde moves, and into
// itself, which is read again for as long as there is a key that nothing takes.

#[dto]
pub struct Part {
    pub children: Option<Vec<Branchy>>,
}

#[dto]
pub struct Branchy {
    pub value: Option<u32>,
    #[serde(flatten)]
    pub part: Part,
}

#[dto]
pub struct Flattening {
    pub value: u32,
    #[serde(flatten)]
    pub next: Option<Box<Flattening>>,
}

// Each level of this one is content with nothing, so it never ends.
#[dto]
pub struct Endless {
    pub value: Option<u32>,
    #[serde(flatten)]
    pub next: Option<Box<Endless>>,
}

#[request]
pub struct Flattened {
    pub branchy: Option<Branchy>,
    pub flattening: Option<Flattening>,
    pub endless: Option<Endless>,
}

endpoint!(PostFlattened, Flattened, "/flattened");

// 7. 128 KB held inline, at every level.

#[dto]
pub struct Slab {
    pub next: Option<Box<Slab>>,
    pub pad: Option<[[[u64; 32]; 32]; 16]>,
}

#[dto]
#[serde(untagged)]
pub enum Buffered {
    Slab(Box<Slab>),
    Number(u32),
}

#[dto]
#[serde(tag = "kind")]
pub enum Tagged {
    Slab {
        next: Option<Box<Tagged>>,
        pad: Option<[[[u64; 32]; 32]; 16]>,
    },
}

// Boxed here: a request that holds 128 KB inline overflows the stack whatever is sent to it.
#[request]
pub struct Slabs {
    pub slab: Option<Box<Slab>>,
    pub buffered: Option<Box<Buffered>>,
    pub tagged: Option<Box<Tagged>>,
}

endpoint!(PostSlabs, Slabs, "/slabs");

// 8. One long text, copied or handed on again at each level.

#[dto]
#[serde(untagged)]
pub enum Twice {
    A { inner: Box<Twice>, a: u32 },
    B { inner: Box<Twice>, b: u32 },
    Leaf(String),
}

#[dto]
#[serde(tag = "kind")]
pub enum Wrapped {
    Around { inner: Box<Wrapped> },
    Text { text: String },
}

// 9. A large value behind a box, for each item of a list.

// 10. A map of large values, which holds more room than entries.

// 11. A list that is content before it is told what it is, which is copied once more.

#[dto]
#[serde(tag = "t", content = "c")]
pub enum Sent {
    Numbers(Vec<u32>),
}

// 12. A large type that is tried for each item, and never built.

#[dto]
#[serde(untagged)]
pub enum Tried {
    Big(Box<[[[u64; 32]; 32]; 8]>),
    Small(u32),
}

#[request]
pub struct More {
    pub twice: Option<Twice>,
    pub wrapped: Option<Wrapped>,
    pub cells: Option<Vec<Box<Kilobyte>>>,
    pub keyed: Option<HashMap<String, Kilobyte>>,
    pub sent: Option<Sent>,
    pub tried: Option<Vec<Tried>>,
}

endpoint!(PostMore, More, "/more");

// Honest bodies.

#[dto]
pub struct Record {
    pub id: u64,
    pub name: String,
    pub email: String,
    pub active: bool,
    pub tags: Vec<String>,
}

#[dto]
#[serde(tag = "type")]
pub enum Event {
    Click { x: u32, y: u32 },
    Key { code: String, held: bool },
}

#[dto]
#[serde(tag = "type")]
pub enum Series {
    Numbers { values: Vec<u32> },
}

#[dto]
#[serde(tag = "kind")]
pub enum Tree {
    Node { children: Vec<Tree> },
    Leaf { value: u32 },
}

#[request]
pub struct Honest {
    pub records: Option<Vec<Record>>,
    pub base64: Option<String>,
    pub map: Option<HashMap<String, String>>,
    pub value: Option<Value>,
    pub events: Option<Vec<Event>>,
    pub series: Option<Series>,
    pub tree: Option<Tree>,
}

endpoint!(PostHonest, Honest, "/honest");

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[ignore = "the server process of the tests in this file"]
async fn server_process() {
    if std::env::var_os("HWORKS_LIMITS_SERVER").is_some() {
        App::new().serve("127.0.0.1:0").await.unwrap();
    }
}

struct Server(Child, String);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Server {
    fn start() -> Self {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "server_process", "--ignored", "--nocapture"])
            .env("HWORKS_LIMITS_SERVER", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut server = Server(child, String::new());
        let mut log = BufReader::new(server.0.stderr.take().unwrap())
            .lines()
            .map(Result::unwrap);
        server.1 = log
            .find_map(|line| Some(line.split_once("listening on ")?.1.to_owned()))
            .expect("the server did not start");
        // Read to the end, so that the server can always write.
        std::thread::spawn(move || log.for_each(drop));
        server
    }

    // The status, which is 0 if the server went away instead of answering.
    fn post(&self, path: &str, body: &str) -> u16 {
        let mut client = TcpStream::connect(&self.1).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let head = format!(
            "POST {path} HTTP/1.1\r\nhost: test\r\nconnection: close\r\n\
             content-type: application/json\r\ncontent-length: {}\r\n\r\n",
            body.len()
        );
        let mut response = String::new();
        let sent = client
            .write_all(head.as_bytes())
            .and_then(|()| client.write_all(body.as_bytes()));
        if sent.is_err() || client.read_to_string(&mut response).is_err() {
            return 0;
        }
        let status = response.split(' ').nth(1);
        status.and_then(|s| s.parse().ok()).unwrap_or(0)
    }

    // The most that the process has held so far.
    fn peak(&self) -> usize {
        let status = std::fs::read_to_string(format!("/proc/{}/status", self.0.id()));
        let status = status.expect("the server ended");
        let line = status.lines().find_map(|l| l.strip_prefix("VmHWM:"));
        let kilobytes = line.unwrap().trim().trim_end_matches(" kB");
        kilobytes.parse::<usize>().unwrap() * 1024
    }
}

#[track_caller]
fn costs(what: &str, path: &str, body: String, status: u16) {
    assert!(body.len() <= 2 * MB, "{what}: {}", body.len());
    let server = Server::start();
    assert_eq!(server.post("/honest", "{}"), 204);
    let before = server.peak();
    let started = Instant::now();
    let answered = server.post(path, &body);
    let taken = started.elapsed();
    assert_eq!(answered, status, "{what}");
    let extra = server.peak().saturating_sub(before);
    println!(
        "{what}: {} bytes, {answered}, {} KB, {taken:?}",
        body.len(),
        extra / 1024
    );
    assert!(extra <= TWICE_THE_BUDGET, "{what}: {extra} bytes");
    let most = if cfg!(debug_assertions) { 10 } else { 1 };
    assert!(taken < Duration::from_secs(most), "{what}: {taken:?}");
}

fn repeated(count: usize, item: &str) -> String {
    vec![item; count].join(",")
}

// `count` copies of `item` in the middle of `head` and `tail`, to come to `size` bytes.
fn filled(size: usize, head: &str, item: &str, tail: &str) -> String {
    let count = (size - head.len() - tail.len()) / (item.len() + 1);
    format!("{head}{}{tail}", repeated(count, item))
}

fn nested(levels: usize, open: &str, inner: &str, close: &str) -> String {
    format!("{}{inner}{}", open.repeat(levels), close.repeat(levels))
}

#[test]
fn numbers_pay_for_the_items_built_from_them() {
    for (what, field) in [("1 KB cells", "large"), ("144-byte cells", "small")] {
        let head = format!(r#"{{"{field}":{{"type":"Grid","cells":["#);
        costs(what, "/cells", filled(MB, &head, "1", "]}}"), 413);
    }
}

#[test]
fn a_request_that_flattens_a_map_of_itself_is_bounded() {
    let keys: Vec<String> = (0..)
        .map(|n| format!("\"{n}\":{{}}"))
        .take(26_000)
        .collect();
    let bottom = format!("{{{}}}", keys.join(","));
    let body = nested(100, "{\"a\":", &bottom, "}");
    assert!((250_000..300_000).contains(&body.len()), "{}", body.len());
    costs("a map of itself", "/nest", body, 413);
}

#[test]
fn recursion_behind_a_macro_or_an_alias_is_bounded() {
    let numbers = filled(MB - 300, "[", "1", "]");
    let body = format!("{{\"chain\":{}}}", nested(120, "[", &numbers, "]"));
    costs("behind a type macro", "/behind", body, 413);

    let keys: Vec<String> = (0..).map(|n| format!("\"{n}\":1")).take(100_000).collect();
    let bottom = format!("{{{}}}", keys.join(","));
    let body = format!("{{\"branching\":{}}}", nested(120, "{\"a\":", &bottom, "}"));
    costs("behind an alias", "/behind", body, 413);
}

#[test]
fn variants_tried_again_at_every_level_run_out_of_values() {
    let leaf = filled(40_000, "[", "1", "]");
    let body = format!(
        "{{\"retry\":{}}}",
        nested(8, "{\"inner\":", &leaf, ",\"d\":1}")
    );
    costs("four variants, 8 deep", "/retried", body, 413);
}

#[test]
fn a_map_node_costs_what_it_holds() {
    let head = r#"{"maps":{"type":"All","maps":["#;
    let body = filled(51_000, head, r#"{"":1}"#, "]}}");
    costs("small maps", "/maps", body, 413);
}

#[test]
fn a_flattened_struct_that_holds_itself_starts_and_is_bounded() {
    let children = filled(200_000, "[", r#"{"value":1}"#, "]");
    let open = r#"{"value":1,"children":["#;
    let bottom = format!("{{\"children\":{children}}}");
    let branchy = nested(20, open, &bottom, "]}");
    let body = format!("{{\"branchy\":{branchy}}}");
    costs("a flattened part that holds it", "/flattened", body, 204);
    let body = r#"{"flattening":{"value":1,"more":1}}"#.to_owned();
    costs("a struct flattened into itself", "/flattened", body, 204);
    let body = r#"{"endless":{"value":1}}"#.to_owned();
    costs("one that never ends", "/flattened", body, 400);
    let padding = " ".repeat(MB);
    let body = format!(r#"{{"endless":{{"value":1}}{padding}}}"#);
    costs("one that never ends, padded", "/flattened", body, 400);
}

#[test]
fn large_values_held_inline_do_not_overflow_the_stack() {
    let plain = nested(60, "{\"next\":", "{}", "}");
    for field in ["slab", "buffered"] {
        let body = format!("{{\"{field}\":{plain}}}");
        costs(field, "/slabs", body, 400);
    }
    let tagged = nested(60, "{\"kind\":\"Slab\",\"next\":", "null", "}");
    costs("tagged", "/slabs", format!("{{\"tagged\":{tagged}}}"), 400);
}

#[test]
fn text_that_is_copied_or_handed_on_is_work() {
    let text = format!("\"{}\"", "x".repeat(2 * MB - 1000));
    let body = format!(
        "{{\"twice\":{}}}",
        nested(20, "{\"inner\":", &text, ",\"b\":1}")
    );
    costs("untagged, 20 deep", "/more", body, 413);

    // 30 tagged values hand the text on 30 times.
    let open = r#"{"kind":"Around","inner":"#;
    let bottom = format!("{{\"kind\":\"Text\",\"text\":{text}}}");
    let body = format!("{{\"wrapped\":{}}}", nested(30, open, &bottom, "}"));
    costs("tagged, 30 deep", "/more", body, 413);
}

#[test]
fn white_space_earns_no_work() {
    let leaf = filled(20_000, "[", "1", "]");
    let tried = nested(3, "{\"inner\":", &leaf, ",\"d\":1}");
    let padding = " ".repeat(2 * MB - 100 - tried.len());
    let body = format!("{{\"retry\":{tried}{padding}}}");
    costs("variants tried, padded", "/retried", body, 413);
}

#[test]
fn a_box_pays_for_what_it_holds() {
    for size in [400_000, 2 * MB] {
        let body = filled(size, "{\"cells\":[", "1", "]}");
        costs("boxed untagged values", "/more", body, 413);
    }
}

#[test]
fn a_map_pays_for_the_room_it_makes() {
    // 15,000 entries of 1 KB come to less than the budget, and the room made for them to twice it.
    let entries = (0..15_000).map(|n| format!("\"{n:05}\":1"));
    let entries: Vec<String> = entries.collect();
    let body = format!("{{\"keyed\":{{{}}}}}", entries.join(","));
    costs("a map of large values", "/more", body, 413);
}

#[test]
fn a_buffer_given_away_is_paid_for_while_it_is_there() {
    let head = r#"{"sent":{"c":["#;
    let body = filled(530_000, head, "1", r#"],"t":"Numbers"}}"#);
    costs("content before its tag", "/more", body, 413);
}

#[test]
fn a_large_type_that_is_tried_costs_work_each_time() {
    for size in [800_000, 2 * MB] {
        let body = filled(size, "{\"tried\":[", "1", "]}");
        costs("64 KB tried for each item", "/more", body, 413);
    }
}

#[test]
fn honest_bodies_fit() {
    let record = r#"{"id":1234567,"name":"Ada Lovelace","email":"ada@example.com","active":true,"tags":["one","two"]}"#;
    let body = filled(2_000_000, "{\"records\":[", record, "]}");
    costs("2 MB of records", "/honest", body, 204);

    let body = format!("{{\"base64\":\"{}\"}}", "QUJD".repeat(500_000 - 4));
    costs("2 MB of base64", "/honest", body, 204);

    let entries = (0..90_000).map(|n| format!("\"key-{n:06}\":\"{n:06}\""));
    let entries: Vec<String> = entries.collect();
    let body = format!("{{\"map\":{{{}}}}}", entries.join(","));
    costs("2 MB of a HashMap", "/honest", body, 204);

    let item = r#"{"id":12345,"name":"a","ok":true,"at":null}"#;
    let body = filled(MB, "{\"value\":[", item, "]}");
    costs("1 MB of Value", "/honest", body, 204);

    let events = r#"{"type":"Click","x":10,"y":20},{"type":"Key","code":"KeyA","held":false}"#;
    let body = filled(2_000_000, "{\"events\":[", events, "]}");
    costs("2 MB of tagged values", "/honest", body, 204);

    let head = r#"{"series":{"type":"Numbers","values":["#;
    let body = filled(MB, head, "7", "]}}");
    costs("1 MB of numbers in a tagged enum", "/honest", body, 204);

    let leaves = repeated(1_000, r#"{"kind":"Leaf","value":1}"#);
    let open = format!(r#"{{"kind":"Node","children":[{leaves},"#);
    let tree = nested(19, &open, r#"{"kind":"Leaf","value":1}"#, "]}");
    let body = format!("{{\"tree\":{tree}}}");
    costs("a tagged tree 20 deep", "/honest", body, 204);
}
