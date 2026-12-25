// A client generated from an application with its own sign-in scheme sends its key to that
// application.

#![forbid(unsafe_code)]

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use cargo_hworks::typescript::generate;
use hworks::prelude::*;
use hworks::{Authenticator, RequestHead, SignInScheme};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const KEY: &str = "a-partner-key-of-the-test";

struct PartnerKeys;

impl Authenticator for PartnerKeys {
    const HEADER: &'static str = "x-partner-key";

    fn scheme(&self) -> SignInScheme {
        SignInScheme::Custom("partner".into())
    }

    fn applies(&self, head: &RequestHead) -> bool {
        head.headers.contains_key(Self::HEADER)
    }

    async fn authenticate(&self, head: &RequestHead) -> Result<Option<Principal>> {
        let known = head.headers.get(Self::HEADER).is_some_and(|key| key == KEY);
        Ok(known.then(|| Principal::new("acme")))
    }
}

#[request]
struct WhoAmIRequest {
    #[claim("sub")]
    caller: String,
}

#[response]
struct Caller {
    name: String,
}

#[endpoint]
struct WhoAmI;

impl Endpoint for WhoAmI {
    type Request = WhoAmIRequest;
    type Response = Caller;

    fn configure(c: &mut Config<Self>) {
        c.get("/whoami");
    }

    async fn handle(&self, req: WhoAmIRequest) -> Result<Caller> {
        Ok(Caller { name: req.caller })
    }
}

fn app() -> App {
    App::new()
        .without_discovery()
        .endpoint::<WhoAmI>()
        .authenticator(PartnerKeys)
        .openapi("Partners", "1.0.0")
}

// Takes the address of the server and the key.
const CALLS: &str = r#"
import assert from "node:assert/strict";
import { ApiError, createClient } from "./api.ts";

const [baseUrl, key] = process.argv.slice(2);
const refused = (error) => error instanceof ApiError && error.status === 401;

const signedIn = createClient({ baseUrl, keys: { partner: key } });
assert.deepEqual(await signedIn.whoAmI(), { name: "acme" });
await assert.rejects(createClient({ baseUrl }).whoAmI(), refused);
await assert.rejects(createClient({ baseUrl, keys: { partner: "another" } }).whoAmI(), refused);
console.log("ok");
"#;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node"]
async fn the_generated_client_signs_in_to_its_application_with_its_own_key() {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("custom-sign-in");
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    let assembled = app().assemble();
    let document = assembled.model().openapi_document(None).unwrap();
    fs::write(directory.join("api.ts"), generate(&document).unwrap().code).unwrap();
    fs::write(directory.join("calls.mjs"), CALLS).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(app().serve_listener(listener, async {
        let _ = stopped.await;
    }));
    let output = tokio::task::spawn_blocking(move || {
        Command::new("node")
            .args(["calls.mjs", &address, KEY])
            .current_dir(&directory)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "ok\n");
}
