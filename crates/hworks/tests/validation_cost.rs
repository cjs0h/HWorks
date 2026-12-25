// What a hostile body costs validation. One test, in a binary of its own, because the allocator
// counts for the whole process. A busy machine must not fail it: work is counted where it can
// be, and a time is only held against another taken in the same run.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use cap::Cap;
use hworks::ValidationError;
use hworks::http::Method;
use hworks::prelude::*;
use peak_alloc::PeakAlloc;

// `Cap` counts all that is ever allocated. `PeakAlloc` under it has a peak that can be reset.
#[global_allocator]
static ALLOCATOR: Cap<PeakAlloc> = Cap::new(PeakAlloc, usize::MAX);

// How often a rule ran, which no load on the machine changes.
static RUNS: AtomicUsize = AtomicUsize::new(0);

fn counted(_: &str) -> std::result::Result<(), ValidationError> {
    RUNS.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

// `seen` is in no body: it is there for its rule, which runs once on each value.
#[dto]
pub struct Line {
    #[validate(length(min = 1))]
    pub n: String,
    #[serde(default)]
    #[validate(custom(function = counted))]
    pub seen: String,
}

#[dto]
pub struct Comment {
    #[validate(length(min = 1))]
    pub t: String,
    #[serde(default)]
    #[validate(custom(function = counted))]
    pub seen: String,
    #[serde(default)]
    pub replies: Vec<Comment>,
}

#[request]
pub struct AttackRequest {
    #[serde(default)]
    pub sheets: HashMap<String, Vec<Line>>,
    pub root: Option<Comment>,
}

#[endpoint]
pub struct Attack;

impl Endpoint for Attack {
    type Request = AttackRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/attack").allow_anonymous();
    }

    async fn handle(&self, _: AttackRequest) -> Result<NoContent> {
        Ok(NoContent)
    }
}

// Checks itself: it is read and walked as a `String` is, without the rule against NUL.
#[derive(hworks::serde::Serialize, hworks::serde::Deserialize, hworks::schemars::JsonSchema)]
#[serde(crate = "hworks::serde")]
#[schemars(crate = "hworks::schemars")]
pub struct Unchecked(String);

impl hworks::Validate for Unchecked {}

#[request]
pub struct TextRequest {
    #[serde(default)]
    pub on: Vec<String>,
    #[serde(default)]
    pub no: Vec<Unchecked>,
}

#[endpoint]
pub struct Text;

impl Endpoint for Text {
    type Request = TextRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/text").allow_anonymous();
    }

    async fn handle(&self, _: TextRequest) -> Result<NoContent> {
        Ok(NoContent)
    }
}

// The default limit on a body, a little short.
const LIMIT: usize = 2 * 1024 * 1024 - 64;

// How often each of two bodies is sent, in turns, for the best time of each.
const ROUNDS: usize = 3;

// More than the values that are walked before the hundred errors that are kept are full.
const WALKED: usize = 100 + 60;

enum Shape {
    // Many lines under one long map key.
    LongKey(usize),
    // Many replies, this many levels down.
    Deep(usize),
}

// The body, and how many values in it have the counted rule. The good and the bad item are
// equally long, so both bodies hold the same number of them.
fn body(shape: &Shape, size: usize, bad: bool) -> (String, usize) {
    let (head, item, tail, above) = match shape {
        Shape::LongKey(key) => (
            format!(r#"{{"sheets":{{"{}":["#, "k".repeat(key * size / LIMIT)),
            if bad { r#"{"n":""} "# } else { r#"{"n":"a"}"# },
            "]}}".to_owned(),
            0,
        ),
        // A reply is 72 bytes, so a body of the shortest ones there are builds into more than a
        // request may take.
        Shape::Deep(depth) => (
            format!(r#"{{"root":{}"#, r#"{"t":"x","replies":["#.repeat(*depth)),
            if bad {
                r#"{"t":""           }"#
            } else {
                r#"{"t":"aaaaaaaaaaa"}"#
            },
            format!("{}}}", "]}".repeat(*depth)),
            *depth,
        ),
    };
    let count = (size - head.len() - tail.len()) / (item.len() + 1);
    (head + &vec![item; count].join(",") + &tail, count + above)
}

struct Cost {
    length: usize,
    status: u16,
    response: usize,
    runs: usize,
    peak: usize,
    total: usize,
    time: Duration,
}

async fn cost(app: &TestApp, path: &str, body: &str) -> Cost {
    let body = body.to_owned();
    let length = body.len();
    let runs = RUNS.load(Ordering::Relaxed);
    let before = PeakAlloc.current_usage();
    PeakAlloc.reset_peak_usage();
    let total = ALLOCATOR.total_allocated();
    let start = Instant::now();
    let res = app
        .request(Method::POST, path)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await;
    Cost {
        length,
        status: res.status().as_u16(),
        response: res.text().len(),
        runs: RUNS.load(Ordering::Relaxed) - runs,
        time: start.elapsed(),
        peak: PeakAlloc.peak_usage() - before,
        total: ALLOCATOR.total_allocated() - total,
    }
}

// The two bodies in turns, so that whatever else the machine does weighs on both. The best time
// of each is kept. The rest is the same every time, and is taken from the first.
async fn in_turns(app: &TestApp, path: &str, one: &str, other: &str) -> (Cost, Cost) {
    let mut first = cost(app, path, one).await;
    let mut second = cost(app, path, other).await;
    for _ in 1..ROUNDS {
        first.time = first.time.min(cost(app, path, one).await.time);
        second.time = second.time.min(cost(app, path, other).await.time);
    }
    (first, second)
}

#[tokio::test]
async fn a_hostile_body_costs_in_proportion_to_its_size() {
    let app = TestApp::new(App::new()).await;
    let mut totals = Vec::new();
    for (name, shape) in [
        ("a 20 KB key", Shape::LongKey(20_000)),
        ("a 1 MB key", Shape::LongKey(1_000_000)),
        ("1 level", Shape::Deep(1)),
        ("60 levels", Shape::Deep(60)),
    ] {
        let (small, few) = body(&shape, LIMIT / 4, false);
        let (large, many) = body(&shape, LIMIT, false);
        let (small_good, good) = in_turns(&app, "/attack", &small, &large).await;
        let (small, _) = body(&shape, LIMIT / 4, true);
        let (large, _) = body(&shape, LIMIT, true);
        let (quarter, bad) = in_turns(&app, "/attack", &small, &large).await;
        assert_eq!(
            (small_good.status, good.status, quarter.status, bad.status),
            (204, 204, 400, 400)
        );

        // A rule runs once on each value: four times the values, four times the runs.
        assert_eq!((small_good.runs, good.runs), (few, many), "{name}");
        // A failing body is walked only until its errors are full, however long it is.
        assert_eq!(quarter.runs, bad.runs, "{name}");
        assert!((1..=WALKED).contains(&bad.runs), "{name}: {}", bad.runs);

        // A hundred errors, each with a key and a message of at most 259 characters.
        assert!(bad.response < 64 * 1024, "{name}: {}", bad.response);

        // Failing costs no more than passing, beyond one body's worth for the errors.
        assert!(bad.peak < good.peak + bad.length, "{name}: {}", bad.peak);
        assert!(bad.total < good.total + bad.length, "{name}: {}", bad.total);
        // What it costs either way is the parsed body, and stays in proportion.
        assert!(bad.peak < 100 * bad.length, "{name}: {}", bad.peak);

        // Four times the body is about four times the work. Quadratic work would be sixteen.
        assert!(bad.total < 5 * quarter.total, "{name}: {}", bad.total);
        for (large, small) in [(&good, &small_good), (&bad, &quarter)] {
            assert!(
                large.time < 10 * small.time,
                "{name}: {:?} against {:?}",
                large.time,
                small.time
            );
        }
        totals.push(bad.total);
    }

    // The shortest replies are refused as they are read: no rule runs, and they cost no more
    // than twice what a request may take, which is 8 times the limit on a body.
    let replies = vec![r#"{"t":"a"}"#; LIMIT / 10 - 8].join(",");
    let dense = format!(r#"{{"root":{{"t":"x","replies":[{replies}]}}}}"#);
    let refused = cost(&app, "/attack", &dense).await;
    assert_eq!((refused.status, refused.runs), (413, 0));
    assert!(refused.peak < 16 * LIMIT, "{}", refused.peak);

    // Sixty levels of nesting once took seconds: every level rebuilt the keys of all the errors
    // below it. Depth now costs nothing.
    let (shallow, deep) = (totals[2], totals[3]);
    assert!(deep < shallow + shallow / 20, "{deep} against {shallow}");

    // The rule against NUL allocates nothing and reads each byte of a string once, so a body
    // of strings costs what it costs without the rule.
    let strings = |field: &str, text: &str| {
        let item = format!(r#""{text}""#);
        let count = LIMIT / (item.len() + 1) - 1;
        format!(r#"{{"{field}":[{}]}}"#, vec![item; count].join(","))
    };
    let text = "a".repeat(13);
    let (checked, unchecked) =
        in_turns(&app, "/text", &strings("on", &text), &strings("no", &text)).await;
    assert_eq!((checked.status, unchecked.status), (204, 204));
    assert_eq!(checked.length, unchecked.length);
    for (with, without) in [
        (checked.peak, unchecked.peak),
        (checked.total, unchecked.total),
    ] {
        assert!(with < without + 4096, "{with} against {without}");
    }
    assert!(
        checked.time < 2 * unchecked.time,
        "{:?} against {:?}",
        checked.time,
        unchecked.time
    );

    // Every string broken costs no more than the hundred errors that are kept.
    let broken = strings("on", r"aaaaaaa\u0000");
    let answer = app
        .request(Method::POST, "/text")
        .header("content-type", "application/json")
        .body(broken)
        .send()
        .await;
    assert_eq!(answer.status(), 400);
    assert!(answer.text().len() < 64 * 1024, "{}", answer.text().len());
    assert_eq!(
        answer.json()["errors"]["on[0]"][0],
        "must not contain the NUL character"
    );
}
