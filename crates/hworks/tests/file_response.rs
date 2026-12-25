#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::ThreadId;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use hworks::axum::body::{Body, BodyDataStream, Bytes};
use hworks::http::{Method, Request};
use hworks::prelude::*;
use hworks::{Reply, RequestHead, Respond, ResponseDoc, StatusCode, TestResponse};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tower::ServiceExt;

#[request]
pub struct FileRequest {
    // What a file response does with a NUL is tested here, so validation lets it through.
    #[validate(skip)]
    pub path: String,
    #[validate(skip)]
    pub name: Option<String>,
}

fn file(req: FileRequest) -> Result<FileResponse> {
    let response = FileResponse::path(req.path);
    Ok(match req.name {
        Some(name) => response.download_as(name),
        None => response,
    })
}

// The status each request had when the post-processors saw it.
#[derive(Clone, Default)]
pub struct Seen(Arc<Mutex<Vec<u16>>>);

#[processor]
pub struct Audit {
    seen: Seen,
}

impl GlobalPostProcessor for Audit {
    async fn run(&self, context: &mut GlobalPostContext<'_>) -> Result<()> {
        self.seen.0.lock().unwrap().push(context.status().as_u16());
        Ok(())
    }
}

#[endpoint]
pub struct FromDisk;

impl Endpoint for FromDisk {
    type Request = FileRequest;
    type Response = FileResponse;

    fn configure(c: &mut Config<Self>) {
        c.get("/disk").allow_anonymous();
    }

    async fn handle(&self, req: FileRequest) -> Result<FileResponse> {
        file(req)
    }
}

#[request]
pub struct PostedRequest {
    #[query]
    pub path: String,
}

#[endpoint]
pub struct FromDiskByPost;

impl Endpoint for FromDiskByPost {
    type Request = PostedRequest;
    type Response = FileResponse;

    fn configure(c: &mut Config<Self>) {
        c.post("/disk").allow_anonymous();
    }

    async fn handle(&self, req: PostedRequest) -> Result<FileResponse> {
        Ok(FileResponse::path(req.path))
    }
}

#[request]
pub struct HeldRequest {
    pub content_type: String,
    #[validate(skip)]
    pub name: Option<String>,
}

#[endpoint]
pub struct Held;

impl Endpoint for Held {
    type Request = HeldRequest;
    type Response = FileResponse;

    fn configure(c: &mut Config<Self>) {
        c.get("/held").allow_anonymous();
    }

    async fn handle(&self, req: HeldRequest) -> Result<FileResponse> {
        let response = FileResponse::bytes(b"held bytes".to_vec(), req.content_type);
        Ok(match req.name {
            Some(name) => response.download_as(name),
            None => response,
        })
    }
}

#[request]
pub struct NamedRequest {
    #[validate(skip)]
    pub name: String,
    pub dir: String,
}

#[endpoint]
pub struct Named;

impl Endpoint for Named {
    type Request = NamedRequest;
    type Response = FileResponse;

    fn configure(c: &mut Config<Self>) {
        c.get("/files/{name}").allow_anonymous();
    }

    async fn handle(&self, req: NamedRequest) -> Result<FileResponse> {
        Ok(FileResponse::in_dir(req.dir, req.name))
    }
}

pub struct Unready;

impl Respond for Unready {
    type Body = ();

    fn doc() -> ResponseDoc {
        ResponseDoc::empty(StatusCode::OK)
    }

    fn status(&self) -> StatusCode {
        StatusCode::OK
    }

    async fn prepare(&mut self, _: &RequestHead) -> Result<()> {
        panic!("SECRET in prepare")
    }

    async fn respond(self, _: &RequestHead) -> Result<Reply> {
        Ok(Reply::empty(StatusCode::OK))
    }
}

#[endpoint]
pub struct Panicking;

impl Endpoint for Panicking {
    type Request = ();
    type Response = Unready;

    fn configure(c: &mut Config<Self>) {
        c.get("/panicking").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<Unready> {
        Ok(Unready)
    }
}

// Renames the download after the file was opened.
#[processor]
pub struct Rename;

impl PostProcessor<Renamed> for Rename {
    async fn run(&self, context: &mut PostContext<'_, Renamed>) -> Result<()> {
        let result = std::mem::replace(&mut context.result, Err(ApiError::not_found()));
        context.result = result.map(|file| file.download_as("late.txt"));
        Ok(())
    }
}

#[endpoint]
pub struct Renamed;

impl Endpoint for Renamed {
    type Request = ();
    type Response = FileResponse;

    fn configure(c: &mut Config<Self>) {
        c.get("/renamed")
            .allow_anonymous()
            .post_processor::<Rename>();
    }

    async fn handle(&self, _: ()) -> Result<FileResponse> {
        Ok(FileResponse::path("Cargo.toml").download_as("early.txt"))
    }
}

#[endpoint]
pub struct Broken;

impl Endpoint for Broken {
    type Request = ();
    type Response = FileResponse;

    fn configure(c: &mut Config<Self>) {
        c.get("/broken").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<FileResponse> {
        let parts = [
            Ok(Bytes::from("part")),
            Err(std::io::Error::other("the source failed")),
        ];
        let stream = futures_util::stream::iter(parts);
        Ok(FileResponse::stream(stream, "text/plain"))
    }
}

// Puts a file in place of what `handle` chose.
#[processor]
pub struct Swap;

impl PostProcessor<Swapped> for Swap {
    async fn run(&self, context: &mut PostContext<'_, Swapped>) -> Result<()> {
        context.result = Ok(FileResponse::path("Cargo.toml"));
        Ok(())
    }
}

#[endpoint]
pub struct Swapped;

impl Endpoint for Swapped {
    type Request = ();
    type Response = FileResponse;

    fn configure(c: &mut Config<Self>) {
        c.get("/swapped").allow_anonymous().post_processor::<Swap>();
    }

    async fn handle(&self, _: ()) -> Result<FileResponse> {
        Ok(FileResponse::bytes("first", "text/plain"))
    }
}

#[endpoint]
pub struct Streamed;

impl Endpoint for Streamed {
    type Request = ();
    type Response = FileResponse;

    fn configure(c: &mut Config<Self>) {
        c.get("/streamed").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<FileResponse> {
        let parts =
            ["one,", "two,", "three"].map(|part| Ok::<_, std::io::Error>(Bytes::from(part)));
        let stream = futures_util::stream::iter(parts);
        Ok(FileResponse::stream(stream, "text/csv").download_as("numbers.csv"))
    }
}

fn application() -> App {
    App::new()
        .without_discovery()
        .endpoint::<FromDisk>()
        .endpoint::<FromDiskByPost>()
        .endpoint::<Held>()
        .endpoint::<Swapped>()
        .endpoint::<Streamed>()
        .endpoint::<Named>()
        .endpoint::<Panicking>()
        .endpoint::<Renamed>()
        .endpoint::<Broken>()
        .global_post_processor::<Audit>(Order::After)
        .service(Seen::default())
}

async fn app() -> TestApp {
    TestApp::new(application()).await
}

const DIGITS: &str = "0123456789";

// A fresh folder for each test, under the build directory.
fn folder(test: &str) -> PathBuf {
    let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("file-response-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

fn written(test: &str, name: &str, content: impl AsRef<[u8]>) -> String {
    let path = folder(test).join(name);
    std::fs::write(&path, content).unwrap();
    path.to_str().unwrap().to_owned()
}

async fn get(app: &TestApp, path: &str) -> TestResponse<()> {
    app.call::<FromDisk>(FileRequest {
        path: path.into(),
        name: None,
    })
    .await
}

#[derive(Debug, PartialEq)]
struct Answer {
    status: u16,
    range: Option<String>,
    length: Option<String>,
    text: String,
}

async fn ranged(app: &TestApp, path: &str, method: Method, headers: &[(&str, &str)]) -> Answer {
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("path", path)
        .finish();
    let mut request = app.request(method, format!("/disk?{query}"));
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let res = request.send().await;
    Answer {
        status: res.status().as_u16(),
        range: res.header("content-range").map(str::to_owned),
        length: res.header("content-length").map(str::to_owned),
        text: res.text(),
    }
}

fn part(range: &str, text: &str) -> Answer {
    Answer {
        status: 206,
        range: Some(range.into()),
        length: Some(text.len().to_string()),
        text: text.into(),
    }
}

fn whole() -> Answer {
    Answer {
        status: 200,
        range: None,
        length: Some("10".into()),
        text: DIGITS.into(),
    }
}

#[tokio::test]
async fn a_file_is_sent_with_the_type_of_its_extension_and_its_length() {
    let app = app().await;
    for (name, content_type) in [
        ("report.pdf", "application/pdf"),
        ("page.HTML", "text/html"),
        ("picture.png", "image/png"),
        ("data.unheard-of", "application/octet-stream"),
        ("no-extension", "application/octet-stream"),
    ] {
        let path = written("types", name, DIGITS);
        let res = get(&app, &path).await;
        assert_eq!(res.status(), StatusCode::OK, "{name}");
        assert_eq!(res.header("content-type"), Some(content_type), "{name}");
        assert_eq!(res.header("content-length"), Some("10"), "{name}");
        assert_eq!(res.header("accept-ranges"), Some("bytes"), "{name}");
        assert_eq!(res.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(res.header("content-disposition"), None);
        assert_eq!(res.text(), DIGITS);
    }
}

#[tokio::test]
async fn a_large_file_and_a_large_part_arrive_intact() {
    let app = app().await;
    let content: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let path = written("large", "large.bin", &content);
    let res = get(&app, &path).await;
    assert_eq!(res.header("content-length"), Some("300000"));
    assert!(res.bytes() == content);

    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("path", &path)
        .finish();
    let res = app
        .request(Method::GET, format!("/disk?{query}"))
        .header("range", "bytes=1000-200999")
        .send()
        .await;
    assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
    assert!(res.bytes() == &content[1000..201_000]);
}

#[tokio::test]
async fn each_form_of_range_gets_that_part() {
    let app = app().await;
    let path = written("ranges", "digits.txt", DIGITS);
    for (header, range, text) in [
        ("bytes=2-5", "bytes 2-5/10", "2345"),
        ("bytes=0-0", "bytes 0-0/10", "0"),
        ("bytes=7-", "bytes 7-9/10", "789"),
        ("bytes=-3", "bytes 7-9/10", "789"),
        ("bytes=5-500", "bytes 5-9/10", "56789"),
        ("bytes=-500", "bytes 0-9/10", DIGITS),
        ("BYTES=9-99999999999999999999999", "bytes 9-9/10", "9"),
    ] {
        let answer = ranged(&app, &path, Method::GET, &[("range", header)]).await;
        assert_eq!(answer, part(range, text), "{header}");
    }
}

#[tokio::test]
async fn a_range_outside_the_file_gets_416() {
    let app = app().await;
    let path = written("outside", "digits.txt", DIGITS);
    let empty = written("outside-empty", "empty.txt", "");
    for (path, header, length) in [
        (&path, "bytes=10-", 10),
        (&path, "bytes=50-60", 10),
        (&path, "bytes=-0", 10),
        (&path, "bytes=99999999999999999999999-", 10),
        (&empty, "bytes=0-", 0),
        (&empty, "bytes=-5", 0),
    ] {
        let query = form_urlencoded::Serializer::new(String::new())
            .append_pair("path", path)
            .finish();
        let res = app
            .request(Method::GET, format!("/disk?{query}"))
            .header("range", header)
            .send()
            .await;
        assert_eq!(res.status(), StatusCode::RANGE_NOT_SATISFIABLE, "{header}");
        let total = format!("bytes */{length}");
        assert_eq!(res.header("content-range"), Some(&*total), "{header}");
        assert_eq!(res.problem().status, 416);
    }
    let res = get(&app, &empty).await;
    assert_eq!(res.header("content-length"), Some("0"));
    assert_eq!(res.text(), "");
}

#[tokio::test]
async fn lists_and_ranges_that_cannot_be_read_get_the_whole_file() {
    let app = app().await;
    let path = written("whole", "digits.txt", DIGITS);
    let many = format!("bytes={}", "0-9,".repeat(5000));
    for header in [
        "bytes=0-1,3-4",
        "bytes=0-9,0-9,0-9",
        &many,
        "items=0-1",
        "bytes=5-2",
        "bytes=-",
        "bytes=a-b",
        "bytes=+1-2",
        "bytes=1-x",
        "bytes=x-1",
        "bytes",
    ] {
        let answer = ranged(&app, &path, Method::GET, &[("range", header)]).await;
        assert_eq!(answer, whole(), "{header}");
    }
    let twice = [("range", "bytes=0-1"), ("range", "bytes=3-4")];
    assert_eq!(ranged(&app, &path, Method::GET, &twice).await, whole());
    // No validator is sent, so a condition on one cannot hold.
    let conditional = [("range", "bytes=0-1"), ("if-range", "\"old\"")];
    assert_eq!(
        ranged(&app, &path, Method::GET, &conditional).await,
        whole()
    );
}

#[tokio::test]
async fn only_get_takes_a_range() {
    let app = app().await;
    let path = written("methods", "digits.txt", DIGITS);
    let range = [("range", "bytes=0-1")];
    assert_eq!(ranged(&app, &path, Method::POST, &range).await, whole());
    let head = ranged(&app, &path, Method::HEAD, &range).await;
    let expected = Answer {
        text: String::new(),
        ..whole()
    };
    assert_eq!(head, expected);
}

#[tokio::test]
async fn what_is_not_a_regular_file_is_not_found() {
    let app = app().await;
    let inside = written("missing", "digits.txt", DIGITS);
    let directory = PathBuf::from(&inside).parent().unwrap().to_owned();
    let directory = directory.to_str().unwrap();
    let folder_name = directory.rsplit('/').next().unwrap();
    let mut paths = vec![
        format!("{directory}/missing.txt"),
        directory.to_owned(),
        format!("{directory}/"),
        format!("{inside}/below-a-file"),
        format!("{inside}/"),
        format!("{directory}/nul\0byte"),
        format!("{directory}/{}", "x".repeat(5000)),
        String::new(),
        // Refused even though they name a file that is there.
        format!("{directory}/../{folder_name}/digits.txt"),
        "../hworks/Cargo.toml".to_owned(),
    ];
    if cfg!(unix) {
        paths.push("/dev/null".to_owned());
    }
    for path in paths {
        let res = get(&app, &path).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{path:?}");
        assert_eq!(res.header("content-type"), Some("application/problem+json"));
        assert_eq!(res.header("content-disposition"), None);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_socket_is_not_served() {
    let app = app().await;
    // A socket path has a short length limit, which the build directory may exceed.
    let path = std::env::temp_dir().join(format!("hworks-socket-{}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let res = get(&app, path.to_str().unwrap()).await;
    std::fs::remove_file(&path).unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

fn seen(app: &TestApp) -> Vec<u16> {
    app.services()
        .get::<Seen>()
        .unwrap()
        .0
        .lock()
        .unwrap()
        .clone()
}

#[tokio::test]
async fn post_processors_see_the_status_that_is_sent() {
    let app = app().await;
    let path = written("seen", "digits.txt", DIGITS);
    get(&app, &path).await;
    ranged(&app, &path, Method::GET, &[("range", "bytes=0-1")]).await;
    ranged(&app, &path, Method::GET, &[("range", "bytes=50-")]).await;
    get(&app, &format!("{path}.missing")).await;
    let res = app.call::<Held>(held("text/plain\n", None)).await;
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(seen(&app), [200, 206, 416, 404, 500]);
}

#[tokio::test]
async fn a_panic_while_preparing_still_reaches_the_post_processors() {
    let app = app().await;
    let res = app.call::<Panicking>(()).await;
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!res.text().contains("SECRET"));
    assert_eq!(seen(&app), [500]);
}

#[tokio::test]
async fn a_download_name_can_still_change_after_the_file_was_opened() {
    let app = app().await;
    let res = app.call::<Renamed>(()).await;
    assert_eq!(
        res.header("content-disposition"),
        Some("attachment; filename=\"late.txt\"")
    );
}

#[tokio::test]
async fn a_name_from_a_client_stays_inside_its_folder() {
    let app = app().await;
    let base = folder("in-dir");
    let root = base.join("root");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("a.txt"), "inside").unwrap();
    std::fs::write(root.join("sub/b.txt"), "below").unwrap();
    std::fs::write(base.join("secret.txt"), "secret").unwrap();
    let secret = base.join("secret.txt").to_str().unwrap().to_owned();
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(&secret, root.join("out")).unwrap();
        symlink(&base, root.join("up")).unwrap();
        symlink("../secret.txt", root.join("climbs")).unwrap();
        symlink(root.join("a.txt"), root.join("absolute")).unwrap();
        symlink("a.txt", root.join("alias")).unwrap();
        symlink("../a.txt", root.join("sub/back")).unwrap();
        symlink(&root, base.join("linked-root")).unwrap();
        symlink("loop", root.join("loop")).unwrap();
        symlink("there", root.join("here")).unwrap();
        symlink("here", root.join("there")).unwrap();
    }
    let ask = |dir: &std::path::Path, name: &str| {
        let (app, dir) = (app.clone(), dir.to_str().unwrap().to_owned());
        let name = name.to_owned();
        async move { app.call::<Named>(NamedRequest { name, dir }).await }
    };

    for (name, content, content_type) in [
        ("a.txt", "inside", "text/plain"),
        ("sub/b.txt", "below", "text/plain"),
    ] {
        let res = ask(&root, name).await;
        assert_eq!(res.status(), StatusCode::OK, "{name}");
        assert_eq!(res.text(), content);
        assert_eq!(res.header("content-type"), Some(content_type));
    }
    let mut refused = vec![
        secret.as_str(),
        "../secret.txt",
        "sub/../a.txt",
        "./a.txt",
        "/etc/hostname",
        "a.txt\0",
        "",
        "sub",
        "missing.txt",
        "a.txt/below",
    ];
    if cfg!(unix) {
        refused.extend(["out", "up/secret.txt", "climbs", "absolute"]);
        refused.extend(["loop", "here", "loop/below"]);
    }
    for name in refused {
        let res = ask(&root, name).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{name:?}");
        assert!(!res.text().contains("secret.txt"), "{name:?}");
    }
    if cfg!(unix) {
        assert_eq!(ask(&root, "alias").await.text(), "inside");
        assert_eq!(ask(&root, "sub/back").await.text(), "inside");
        let linked = base.join("linked-root");
        assert_eq!(ask(&linked, "a.txt").await.text(), "inside");
    }
    let res = ask(&base.join("no-such-folder"), "a.txt").await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_swapped_in_while_a_file_is_opened_does_not_lead_out() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let app = app().await;
    let base = folder("swap");
    let root = base.join("root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.txt"), "inside").unwrap();
    std::fs::write(base.join("secret.txt"), "secret").unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let swapping = std::thread::spawn({
        let (done, name, next) = (done.clone(), root.join("a.txt"), root.join("next"));
        move || {
            while !done.load(Ordering::Relaxed) {
                std::os::unix::fs::symlink("../secret.txt", &next).unwrap();
                std::fs::rename(&next, &name).unwrap();
                std::fs::write(&next, "inside").unwrap();
                std::fs::rename(&next, &name).unwrap();
            }
        }
    });
    let dir = root.to_str().unwrap();
    for _ in 0..4000 {
        let request = NamedRequest {
            name: "a.txt".into(),
            dir: dir.into(),
        };
        let res = app.call::<Named>(request).await;
        match res.status() {
            StatusCode::OK => assert_eq!(res.text(), "inside"),
            status => assert_eq!(status, StatusCode::NOT_FOUND),
        }
    }
    done.store(true, Ordering::Relaxed);
    swapping.join().unwrap();
}

fn changed_at(path: &str, time: SystemTime) {
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(time).unwrap();
}

// Half a second after the date `AT`.
fn then() -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(1_000_000_000_500)
}

const BEFORE: &str = "Sun, 09 Sep 2001 01:46:39 GMT";
const AT: &str = "Sun, 09 Sep 2001 01:46:40 GMT";
const AFTER: &str = "Sun, 09 Sep 2001 01:46:41 GMT";

#[tokio::test]
async fn preconditions_are_answered_in_the_order_of_the_standard() {
    let app = app().await;
    let path = written("preconditions", "digits.txt", DIGITS);
    changed_at(&path, then());
    let res = get(&app, &path).await;
    assert_eq!(res.header("last-modified"), Some(AT));
    let tag = res.header("etag").unwrap();
    let weak = format!("W/{tag}");
    let listed = format!("\"x\", {tag}");
    let stale = "\"stale\"";
    let commas = format!("\"a,b\", {tag}");
    let (im, ius) = ("if-match", "if-unmodified-since");
    let (inm, ims) = ("if-none-match", "if-modified-since");

    let cases: &[(&[(&str, &str)], u16)] = &[
        (&[(im, stale)], 412),
        (&[(im, &weak)], 412),
        (&[(im, tag)], 206),
        (&[(im, &listed)], 206),
        (&[(im, "*")], 206),
        (&[(ius, BEFORE)], 412),
        (&[(ius, AT)], 206),
        (&[(ius, AFTER)], 206),
        (&[(ius, "yesterday")], 206),
        (&[(im, tag), (ius, BEFORE)], 206),
        (&[(inm, tag)], 304),
        (&[(inm, &weak)], 304),
        (&[(inm, &listed)], 304),
        (&[(inm, "*")], 304),
        (&[(inm, stale)], 206),
        (&[(ims, BEFORE)], 206),
        (&[(ims, AT)], 304),
        (&[(ims, AFTER)], 304),
        (&[(ims, "yesterday")], 206),
        (&[(inm, stale), (ims, AT)], 206),
        (&[(im, stale), (inm, tag)], 412),
        (&[(ius, BEFORE), (inm, tag)], 412),
        (&[(im, tag), (inm, tag)], 304),
        (&[(inm, tag), ("if-range", stale)], 304),
        // A comma inside the quotes is part of the tag, and so is an asterisk.
        (&[(inm, "\"a,*,b\"")], 206),
        (&[(im, "\"a,*,b\"")], 412),
        (&[(im, &commas)], 206),
    ];
    for (headers, status) in cases {
        let headers = [&[("range", "bytes=0-3")], *headers].concat();
        let answer = ranged(&app, &path, Method::GET, &headers).await;
        assert_eq!(answer.status, *status, "{headers:?}");
        if *status == 304 {
            assert_eq!(answer.text, "", "{headers:?}");
        }
    }
    assert_eq!(seen(&app)[1..4], [412, 412, 206]);

    let unchanged = [(inm, tag)];
    let head = ranged(&app, &path, Method::HEAD, &unchanged).await;
    assert_eq!(head.status, 304);
    // Any other method has done its work by now.
    let posted = [(im, stale)];
    assert_eq!(ranged(&app, &path, Method::POST, &posted).await, whole());
}

#[tokio::test]
async fn a_304_over_a_socket_has_no_body_and_leaves_the_connection_usable() {
    // Before the application would set up logging of its own.
    log();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(application().serve_listener(listener, std::future::pending()));
    let path = written("socket-304", "digits.txt", DIGITS);
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("path", &path)
        .append_pair("name", "saved.txt")
        .finish();
    let get = format!("GET /disk?{query} HTTP/1.1\r\nhost: x\r\n");
    let head = get.replacen("GET", "HEAD", 1);
    let unchanged = "if-none-match: *\r\n\r\n";
    let requests = format!("{get}{unchanged}{head}{unchanged}{get}connection: close\r\n\r\n");

    let mut client = TcpStream::connect(address).await.unwrap();
    client.write_all(requests.as_bytes()).await.unwrap();
    let mut received = String::new();
    timeout(Duration::from_secs(5), client.read_to_string(&mut received))
        .await
        .expect("the answers did not end")
        .unwrap();

    let (first, rest) = received.split_once("\r\n\r\n").unwrap();
    let (headed, second) = rest.split_once("\r\n\r\n").unwrap();
    for answer in [first, headed] {
        assert!(answer.starts_with("HTTP/1.1 304 "), "{received}");
        assert!(answer.contains("\r\netag: \""), "{received}");
        // Any other length, zero included, would be wrong about the file.
        let length = answer.split_once("\r\ncontent-length: ");
        let length = length.map(|(_, rest)| rest.lines().next().unwrap());
        assert!(matches!(length, None | Some("10")), "{received}");
        assert!(!answer.contains("content-disposition"), "{received}");
    }
    assert!(second.starts_with("HTTP/1.1 200 "), "{received}");
    assert!(second.ends_with(DIGITS), "{received}");
}

#[tokio::test]
async fn a_date_does_not_resume_a_download_of_a_file_that_has_just_changed() {
    let app = app().await;
    let path = written("fresh", "digits.txt", DIGITS);
    let first = get(&app, &path).await;
    let date = first.header("last-modified").unwrap();
    // A second change within that second would carry the same date.
    assert_eq!(conditional(&app, &path, date).await, whole());
    let tag = first.header("etag").unwrap();
    assert_eq!(
        conditional(&app, &path, tag).await,
        part("bytes 0-3/10", "0123")
    );
}

#[tokio::test]
async fn two_versions_written_within_one_second_have_different_tags() {
    let app = app().await;
    let path = written("within", "digits.txt", DIGITS);
    let mut tags = Vec::new();
    for later in [1, 2] {
        changed_at(&path, then() + Duration::from_millis(later));
        let res = get(&app, &path).await;
        tags.push(res.header("etag").unwrap().to_owned());
    }
    assert_ne!(tags[0], tags[1]);
}

async fn conditional(app: &TestApp, path: &str, if_range: &str) -> Answer {
    let headers = [("range", "bytes=0-3"), ("if-range", if_range)];
    ranged(app, path, Method::GET, &headers).await
}

#[tokio::test]
async fn a_download_resumes_only_while_the_file_is_unchanged() {
    let app = app().await;
    let path = written("resume", "digits.txt", DIGITS);
    changed_at(&path, then());
    let first = get(&app, &path).await;
    let tag = first.header("etag").unwrap().to_owned();
    let date = first.header("last-modified").unwrap().to_owned();
    assert!(tag.starts_with('"') && tag.ends_with('"'), "{tag}");
    assert!(date.ends_with(" GMT"), "{date}");

    for condition in [&tag, &date] {
        let answer = conditional(&app, &path, condition).await;
        assert_eq!(answer, part("bytes 0-3/10", "0123"), "{condition}");
    }
    for condition in [
        "\"a-0.0\"",
        "Thu, 01 Jan 1970 00:00:00 GMT",
        &format!("W/{tag}"),
    ] {
        let answer = conditional(&app, &path, condition).await;
        assert_eq!(answer, whole(), "{condition}");
    }

    // The same length, written a second later.
    let file = std::fs::File::options().write(true).open(&path).unwrap();
    let modified = file.metadata().unwrap().modified().unwrap();
    file.set_modified(modified + Duration::from_secs(1))
        .unwrap();
    assert_eq!(conditional(&app, &path, &tag).await, whole());
    assert_eq!(conditional(&app, &path, &date).await, whole());
}

#[tokio::test]
async fn a_date_http_cannot_express_is_left_out() {
    let app = app().await;
    let path = written("old", "digits.txt", DIGITS);
    let file = std::fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(UNIX_EPOCH - Duration::from_secs(1000))
        .unwrap();
    let res = get(&app, &path).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.header("last-modified"), None);
    assert_eq!(res.header("etag"), None);
    assert_eq!(conditional(&app, &path, "\"any\"").await, whole());
}

#[tokio::test]
async fn a_long_download_name_is_shortened_before_its_extension() {
    let app = app().await;
    let name = format!("{}.pdf", "é".repeat(5_000));
    let res = app.call::<Held>(held("text/plain", Some(&name))).await;
    let header = res.header("content-disposition").unwrap();
    assert!(header.len() < 1100, "{} bytes", header.len());
    let (_, encoded) = header.split_once("filename*=UTF-8''").unwrap();
    // 125 two-byte characters and the extension make 254 bytes; a 126th would not fit.
    assert_eq!(encoded, format!("{}.pdf", "%C3%A9".repeat(125)));

    let name = "x".repeat(300);
    let res = app.call::<Held>(held("text/plain", Some(&name))).await;
    let expected = format!("attachment; filename=\"{}\"", "x".repeat(255));
    assert_eq!(res.header("content-disposition"), Some(&*expected));
}

type Lines = Vec<(ThreadId, String)>;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Lines>>);

// One subscriber for the whole test binary: `tracing` caches whether a line is wanted, and a
// subscriber of one thread races with the other tests for that.
fn log() -> &'static Log {
    static LOG: OnceLock<Log> = OnceLock::new();
    LOG.get_or_init(|| {
        let log = Log::default();
        tracing::subscriber::set_global_default(log.clone()).unwrap();
        log
    })
}

impl tracing::Subscriber for Log {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Message<'a>(&'a mut Lines);
        impl tracing::field::Visit for Message<'_> {
            fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                let thread = std::thread::current().id();
                self.0.push((thread, format!("{value:?}")));
            }
        }
        event.record(&mut Message(&mut self.0.lock().unwrap()));
    }
}

impl Log {
    // What this test's own thread logged about a broken response.
    fn broken(&self) -> Vec<String> {
        let mine = std::thread::current().id();
        let lines = self.0.lock().unwrap();
        let broken = lines
            .iter()
            .filter(|(thread, line)| *thread == mine && line.contains("broke off"));
        broken.map(|(_, line)| line.clone()).collect()
    }
}

// The body itself, which `send` could not read to the end.
async fn body(app: &TestApp, path: &str) -> BodyDataStream {
    let request = Request::get(path).body(Body::empty()).unwrap();
    let response = app.router().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.into_body().into_data_stream()
}

#[tokio::test]
async fn a_response_that_breaks_off_is_logged_with_what_was_sent() {
    let log = log();
    let app = app().await;

    let mut broken = body(&app, "/broken").await;
    assert_eq!(broken.next().await.unwrap().unwrap(), "part");
    assert!(broken.next().await.unwrap().is_err());

    let path = written("truncated", "large.bin", vec![7; 1_000_000]);
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("path", &path)
        .finish();
    let mut truncated = body(&app, &format!("/disk?{query}")).await;
    let mut sent = truncated.next().await.unwrap().unwrap().len();
    let file = std::fs::File::options().write(true).open(&path).unwrap();
    file.set_len(sent as u64 + 10).unwrap();
    while let Ok(chunk) = truncated.next().await.expect("it ends with an error") {
        sent += chunk.len();
    }

    let lines = log.broken();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].contains("`Broken` broke off after 4 bytes: the source failed"));
    let expected = format!("`FromDisk` broke off after {sent} bytes");
    assert!(lines[1].contains(&expected), "{lines:?}");
}

#[tokio::test]
async fn a_file_put_in_place_by_a_post_processor_is_sent() {
    let app = app().await;
    let res = app.call::<Swapped>(()).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(res.text().starts_with("[package]"));
}

fn held(content_type: &str, name: Option<&str>) -> HeldRequest {
    HeldRequest {
        content_type: content_type.into(),
        name: name.map(Into::into),
    }
}

#[tokio::test]
async fn bytes_are_sent_with_the_given_type() {
    let app = app().await;
    let res = app.call::<Held>(held("image/x-test", None)).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.header("content-type"), Some("image/x-test"));
    assert_eq!(res.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(res.header("content-disposition"), None);
    assert_eq!(res.text(), "held bytes");

    let res = app.call::<Held>(held("text/plain\r\nx-bad: 1", None)).await;
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(res.header("x-bad"), None);
    assert_eq!(res.problem().detail, None);
}

#[tokio::test]
async fn a_stream_is_sent_as_it_comes() {
    let app = app().await;
    let res = app.call::<Streamed>(()).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.header("content-type"), Some("text/csv"));
    assert_eq!(res.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(
        res.header("content-disposition"),
        Some("attachment; filename=\"numbers.csv\"")
    );
    assert_eq!(res.text(), "one,two,three");
}

#[tokio::test]
async fn any_download_name_makes_a_safe_header() {
    let app = app().await;
    for (name, disposition) in [
        ("q3.pdf", "attachment; filename=\"q3.pdf\""),
        ("my report.pdf", "attachment; filename=\"my report.pdf\""),
        (
            "a\"; filename=\"b.exe",
            "attachment; filename=\"a_; filename=_b.exe\"; \
             filename*=UTF-8''a%22%3B%20filename%3D%22b.exe",
        ),
        (
            "back\\slash",
            "attachment; filename=\"back_slash\"; filename*=UTF-8''back%5Cslash",
        ),
        (
            "two\r\nSet-Cookie: x=1\0",
            "attachment; filename=\"two__Set-Cookie: x=1_\"; \
             filename*=UTF-8''two%0D%0ASet-Cookie%3A%20x%3D1%00",
        ),
        (
            "naïve-€.txt",
            "attachment; filename=\"na_ve-_.txt\"; filename*=UTF-8''na%C3%AFve-%E2%82%AC.txt",
        ),
        ("", "attachment; filename=\"\""),
    ] {
        let res = app.call::<Held>(held("text/plain", Some(name))).await;
        assert_eq!(res.status(), StatusCode::OK, "{name:?}");
        let header = res.header("content-disposition");
        assert_eq!(header, Some(disposition), "{name:?}");
        assert_eq!(res.header("set-cookie"), None);
    }

    let path = written("download", "q3.pdf", DIGITS);
    let res = app
        .call::<FromDisk>(FileRequest {
            path,
            name: Some("Q3 – final.pdf".into()),
        })
        .await;
    assert_eq!(res.header("content-type"), Some("application/pdf"));
    assert_eq!(
        res.header("content-disposition"),
        Some(
            "attachment; filename=\"Q3 _ final.pdf\"; filename*=UTF-8''Q3%20%E2%80%93%20final.pdf"
        )
    );
}

#[test]
fn the_response_is_described_as_binary_content() {
    let doc = <FileResponse as Respond>::doc();
    assert_eq!(doc.status, StatusCode::OK);
    assert_eq!(doc.content_type, Some("application/octet-stream"));
    assert!(!doc.storable);
    let mut generator = hworks::schemars::SchemaGenerator::default();
    let schema = doc.schema.unwrap()(&mut generator);
    assert_eq!(schema.as_value()["format"], "binary");
}
