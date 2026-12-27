// The document HWorks itself produces for its sample application, fed to the generator.

// Only the application is used here, not every helper beside it.
#[allow(dead_code)]
#[path = "../../hworks/tests/sample/mod.rs"]
mod sample;

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use cargo_hworks::typescript::{Generated, generate};

fn client(release: Option<&str>) -> Generated {
    let assembled = sample::app_with_forms().assemble();
    let document = assembled.model().openapi_document(release).unwrap();
    generate(&document).unwrap()
}

fn functions(code: &str) -> BTreeSet<&str> {
    let client = code.split("export function createClient").nth(1).unwrap();
    client
        .lines()
        .filter_map(|line| line.strip_prefix("    "))
        .filter(|line| !line.starts_with(' ') && !line.starts_with('}'))
        .filter_map(|line| line.split_once('(').map(|(name, _)| name))
        .collect()
}

const ALWAYS: [&str; 16] = [
    "createUser",
    "deleteUser",
    "downloadFile",
    "getUser",
    "health",
    "importRows",
    "listMembers",
    "listUsers",
    "login",
    "placeOrder",
    "redirect",
    "runAction",
    "signUp",
    "updateUser",
    "uploadAvatar",
    "watchPrices",
];

#[test]
fn the_sample_document_becomes_a_client_without_warnings() {
    for (release, versioned) in [
        (None, &["statsV3"][..]),
        (Some("release-1"), &["reportsV1", "statsV1"]),
        (Some("release-2"), &["reportsV2", "statsV1"]),
    ] {
        let generated = client(release);
        assert_eq!(generated.warnings, Vec::<String>::new(), "{release:?}");
        let expected: BTreeSet<&str> = ALWAYS.iter().chain(versioned).copied().collect();
        assert_eq!(functions(&generated.code), expected, "{release:?}");
    }
}

#[test]
fn the_functions_take_and_return_what_the_endpoints_do() {
    let code = client(None).code;
    for expected in [
        "createUser(request: CreateUserRequest, options?: CallOptions): Promise<User> {",
        "deleteUser(request: DeleteUserRequest, options?: CallOptions): Promise<void> {",
        "downloadFile(request: DownloadFileRequest, options?: CallOptions): Promise<Blob> {",
        "health(options?: CallOptions): Promise<string> {",
        "placeOrder(request: PlaceOrderRequest, options?: IdempotentOptions): Promise<Order> {",
        "watchPrices(request: WatchPricesRequest, options?: CallOptions): EventStream<PriceTick> {",
        "export interface GetUserRequest {\n  id: number;\n  tenantId: string;\n  \
         includeDeleted?: boolean;\n}",
        "  image: File | Blob;\n",
        "  extras: (File | Blob)[];\n",
        "body: { as: \"multipart\"",
        "body: { as: \"form\"",
        "headers: [[\"x-tenant-id\", \"tenantId\"]]",
        "idempotent: true",
        "address?: AddressInput | null;",
    ] {
        assert!(code.contains(expected), "missing {expected:?} in:\n{code}");
    }
}

#[hworks::prelude::response]
pub struct Failure {
    pub code: String,
    pub message: String,
}

#[test]
fn the_client_throws_the_shape_that_the_application_answers_with() {
    let app = sample::app_with_forms().error_body(|problem| Failure {
        code: problem.code,
        message: problem.detail.unwrap_or(problem.title),
    });
    let document = app.assemble().model().openapi_document(None).unwrap();
    let generated = generate(&document).unwrap();
    assert_eq!(generated.warnings, Vec::<String>::new());
    let code = generated.code;
    for expected in [
        "  body: Failure | undefined;",
        "export interface Failure {\n  code: string;\n  message: string;\n}",
    ] {
        assert!(code.contains(expected), "missing {expected:?} in:\n{code}");
    }
    assert!(!code.contains("Problem"), "{code}");
}

#[hworks::prelude::request]
pub struct ReplaceLogoRequest {
    pub org: i64,
    pub file: hworks::RawBody,
}

#[hworks::prelude::endpoint]
pub struct ReplaceLogo;

impl hworks::Endpoint for ReplaceLogo {
    type Request = ReplaceLogoRequest;
    type Response = hworks::NoContent;

    fn configure(c: &mut hworks::Config<Self>) {
        c.put("/orgs/{org}/logo").accepts(["image/png"]);
    }

    async fn handle(&self, _: ReplaceLogoRequest) -> hworks::Result<hworks::NoContent> {
        Ok(hworks::NoContent)
    }
}

#[hworks::prelude::processor]
pub struct ActiveOrg;

impl hworks::CallerProcessor for ActiveOrg {
    const HEADER: &'static str = "x-org-id";

    async fn run(
        &self,
        who: hworks::Principal,
        _: hworks::CallerContext<'_>,
    ) -> hworks::Result<hworks::Principal> {
        Ok(who)
    }
}

#[test]
fn a_raw_body_and_the_header_of_a_caller_processor_reach_the_client() {
    let app = sample::app_with_forms()
        .endpoint::<ReplaceLogo>()
        .caller_processor::<ActiveOrg>();
    let document = app.assemble().model().openapi_document(None).unwrap();
    let generated = generate(&document).unwrap();
    assert_eq!(generated.warnings, Vec::<String>::new());
    for expected in [
        "export interface ReplaceLogoRequest {\n  org: number;\n  file: File | Blob;\n}",
        "body: { as: \"raw\", from: \"file\", type: \"image/png\" }",
        "\"x-org-id\"?: string | (() => string | Promise<string>)",
        "keys: [[\"x-org-id\", \"x-org-id\"]]",
    ] {
        let code = &generated.code;
        assert!(code.contains(expected), "missing {expected:?} in:\n{code}");
    }
}

const USAGE: &str = r#"
import { createClient } from "./api.ts";
import type { User } from "./api.ts";

const api = createClient({ baseUrl: "http://localhost", token: "t" });

export async function use(file: Blob): Promise<User[]> {
  const created: User = await api.createUser({
    name: "Ann",
    email: "ann@example.com",
    role: "Member",
    address: { city: "Oslo" },
  });
  const listed: User[] = await api.listUsers({ active: true, tag: ["a"] });
  const one: User = await api.getUser({ id: 1, tenantId: "acme" });
  await api.updateUser({ id: 1, dryRun: true, requestId: "r", displayName: null });
  await api.deleteUser({ id: 1 });
  await api.listMembers({ orgId: 1 });
  await api.login({ email: "a", password: "b" });
  const health: string = await api.health();
  await api.signUp({ name: health, age: 3 });
  await api.uploadAvatar({ id: 1, image: file, extras: [file], meta: { width: 1 } });
  await api.importRows({ upload: [file] });
  await api.placeOrder({ item: "x", quantity: 1 }, { idempotencyKey: "k" });
  for await (const tick of api.watchPrices({ symbol: "A" })) {
    const price: number = tick.price;
    if (price > 0) break;
  }
  const download: Blob = await api.downloadFile({ path: "a/b" });
  await api.statsV3();
  await api.runAction({ id: 1, kind: "Resize", width: 2 });
  await api.runAction({ id: 1, kind: "Rename", name: "n" });
  // @ts-expect-error a flattened choice brings its own fields
  await api.runAction({ id: 1, kind: "Resize" });
  await api.redirect();
  // @ts-expect-error the tenant header is required
  await api.getUser({ id: 1 });
  // @ts-expect-error a claim is not part of a request
  await api.getUser({ id: 1, tenantId: "a", callerId: String(download.size) });
  return [created, one, ...listed];
}
"#;

#[test]
#[ignore = "needs npm and fetches TypeScript"]
fn the_sample_client_passes_tsc() {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("tsc-openapi");
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("api.ts"), client(None).code).unwrap();
    fs::write(directory.join("usage.ts"), USAGE).unwrap();
    let output = Command::new("npx")
        .args(["--yes", "-p", "typescript@5", "tsc", "--strict", "--noEmit"])
        .args(["--target", "es2022", "--lib", "es2022,dom"])
        .args(["--module", "esnext", "--moduleResolution", "bundler"])
        .args([
            "--allowImportingTsExtensions",
            "--exactOptionalPropertyTypes",
        ])
        .args(["--noUnusedLocals", "--noUnusedParameters", "usage.ts"])
        .current_dir(&directory)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "tsc failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
