// The column types of the database layer on an endpoint that is cached and idempotent, as the
// OpenAPI document and the generated TypeScript client give them.

#![forbid(unsafe_code)]

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use cargo_hworks::typescript::generate;
use hworks::TestApp;
use hworks::chrono::{DateTime, NaiveDate, Utc};
use hworks::http::Method;
use hworks::prelude::*;
use hworks::rust_decimal::Decimal;
use hworks::serde_json::{Value, json};
use hworks::uuid::Uuid;

#[request]
struct QuoteRequest {
    id: Uuid,
    since: DateTime<Utc>,
    day: NaiveDate,
    at_least: Decimal,
}

#[response]
struct Quote {
    id: Uuid,
    since: DateTime<Utc>,
    day: NaiveDate,
    price: Decimal,
}

#[endpoint]
struct GetQuote;

impl Endpoint for GetQuote {
    type Request = QuoteRequest;
    type Response = Quote;

    fn configure(c: &mut Config<Self>) {
        c.get("/quotes/{id}")
            .allow_anonymous()
            .cache(Duration::from_secs(60))
            .idempotent();
    }

    async fn handle(&self, req: QuoteRequest) -> Result<Quote> {
        Ok(Quote {
            id: req.id,
            since: req.since,
            day: req.day,
            price: req.at_least,
        })
    }
}

fn app() -> App {
    App::new()
        .without_discovery()
        .endpoint::<GetQuote>()
        .openapi("Quotes", "1.0.0")
}

fn document() -> Value {
    app().assemble().model().openapi_document(None).unwrap()
}

// What a `$ref` names, or the schema itself.
fn resolved<'a>(document: &'a Value, schema: &'a Value) -> &'a Value {
    match schema["$ref"].as_str() {
        Some(path) => document.pointer(path.trim_start_matches('#')).unwrap(),
        None => schema,
    }
}

#[test]
fn the_document_gives_the_column_types_their_formats() {
    let document = document();
    let operation = &document["paths"]["/quotes/{id}"]["get"];
    let parameters = operation["parameters"].as_array().unwrap();
    let parameter = |name: &str| {
        let found = parameters.iter().find(|p| p["name"] == name);
        let found = found.unwrap_or_else(|| panic!("no {name}: {parameters:#?}"));
        resolved(&document, &found["schema"])
    };
    assert_eq!(parameter("id")["format"], "uuid");
    assert_eq!(parameter("since")["format"], "date-time");
    assert_eq!(parameter("day")["format"], "date");
    assert_eq!(parameter("at_least")["type"], json!(["string", "number"]));
    assert!(parameter("at_least")["pattern"].is_string());
    assert!(parameters.iter().any(|p| p["name"] == "Idempotency-Key"));

    let body = &operation["responses"]["200"]["content"]["application/json"]["schema"];
    let properties = &resolved(&document, body)["properties"];
    let property = |name: &str| resolved(&document, &properties[name]);
    for (name, format) in [("id", "uuid"), ("since", "date-time"), ("day", "date")] {
        assert_eq!(property(name)["type"], "string", "{name}");
        assert_eq!(property(name)["format"], format, "{name}");
    }
    assert_eq!(property("price")["type"], "string");
    assert!(property("price")["pattern"].is_string());
}

#[tokio::test]
async fn the_column_types_survive_a_replay_of_a_cached_response() {
    let app = TestApp::new(app()).await;
    let path = "/quotes/67e55044-10b1-426f-9247-bb680e5fe0c8\
                ?since=2026-12-24T10:30:00Z&day=2026-12-24&at_least=12.50";
    let expected = json!({
        "id": "67e55044-10b1-426f-9247-bb680e5fe0c8",
        "since": "2026-12-24T10:30:00Z",
        "day": "2026-12-24",
        "price": "12.50",
    });
    for replayed in [None, Some("true")] {
        let request = app.request(Method::GET, path);
        let response = request.header("idempotency-key", "quote-1").send().await;
        assert_eq!(response.status(), 200, "{}", response.text());
        assert_eq!(response.json(), expected);
        assert_eq!(response.header("cache-control"), Some("public, max-age=60"));
        assert_eq!(response.header("idempotent-replayed"), replayed);
    }
}

#[test]
#[ignore = "needs npm and fetches TypeScript"]
fn the_generated_client_of_the_column_types_passes_tsc() {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("column-types");
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    let generated = generate(&document()).unwrap();
    assert!(generated.warnings.is_empty(), "{:?}", generated.warnings);
    fs::write(directory.join("api.ts"), generated.code).unwrap();
    fs::write(directory.join("usage.ts"), USAGE).unwrap();
    let output = Command::new("npx")
        .args([
            "--yes",
            "-p",
            "typescript@5",
            "tsc",
            "--strict",
            "--noEmit",
            "--target",
            "es2022",
            "--lib",
            "es2022,dom",
            "--module",
            "esnext",
            "--moduleResolution",
            "bundler",
            "--allowImportingTsExtensions",
            "--erasableSyntaxOnly",
            "--verbatimModuleSyntax",
            "--exactOptionalPropertyTypes",
            "--noUnusedLocals",
            "--noUnusedParameters",
            "api.ts",
            "usage.ts",
        ])
        .current_dir(&directory)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

// Ids, times and dates are strings, and a decimal is given as a string or a number and answered
// as a string.
const USAGE: &str = r#"
import { createClient } from "./api.ts";
import type { Quote } from "./api.ts";

export async function use(): Promise<string> {
  const client = createClient({ baseUrl: "http://localhost" });
  const id = "67e55044-10b1-426f-9247-bb680e5fe0c8";
  const request = { id, since: "2026-12-24T10:30:00Z", day: "2026-12-24" };
  await client.getQuote({ ...request, at_least: 12.5 }, { idempotencyKey: "quote-1" });
  const quote: Quote = await client.getQuote({ ...request, at_least: "12.50" });
  // @ts-expect-error a decimal is not a boolean
  await client.getQuote({ ...request, at_least: true });
  // @ts-expect-error an id is a string
  await client.getQuote({ ...request, at_least: "1", id: 1 });
  // @ts-expect-error a price is answered as a string
  const price: number = quote.price;
  void price;
  return quote.id + quote.since + quote.day + quote.price;
}
"#;
