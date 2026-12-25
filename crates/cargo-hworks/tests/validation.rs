// A validation rule narrows the values a field takes; the generated client keeps its type.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::LazyLock;

use cargo_hworks::typescript::{Generated, generate};
use hworks::ValidationError;
use hworks::prelude::*;
use hworks::regex::Regex;

static CODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Z]{2}\d{3}$").unwrap());

const NEEDLE: &str = "x";

fn text(_: &str) -> Result<(), ValidationError> {
    Ok(())
}

fn number(_: u32) -> Result<(), ValidationError> {
    Ok(())
}

fn texts(_: &[String]) -> Result<(), ValidationError> {
    Ok(())
}

fn inner(_: &Inner) -> Result<(), ValidationError> {
    Ok(())
}

#[dto]
struct Inner {
    #[validate(length(min = 1, max = 9))]
    length: String,
    #[validate(range(min = 1, max = 9))]
    range: u32,
    #[validate(email)]
    email: String,
    #[validate(url)]
    url: String,
    #[validate(regex(path = *CODE))]
    regex: String,
    #[validate(contains(pattern = "-"))]
    contains: String,
    #[validate(does_not_contain(pattern = " "))]
    does_not_contain: String,
    #[validate(required)]
    required: Option<String>,
    original: String,
    #[validate(must_match(other = original))]
    must_match: String,
    #[validate(custom(function = text))]
    custom: String,
}

#[request]
struct PlainRequest {
    #[validate(length(min = 1, max = 9))]
    length: String,
    #[validate(range(min = 1, max = 9))]
    range: u32,
    #[validate(range(exclusive_min = 0.0, exclusive_max = 1.0))]
    ratio: f64,
    #[validate(email)]
    email: String,
    #[validate(url)]
    url: String,
    #[validate(regex(path = *CODE))]
    regex: String,
    #[validate(contains(pattern = "-"))]
    contains: String,
    #[validate(does_not_contain(pattern = " "))]
    does_not_contain: String,
    #[validate(does_not_contain(pattern = NEEDLE, message = "no"), length(max = 9))]
    several: String,
    #[validate(credit_card)]
    credit_card: String,
    original: String,
    #[validate(must_match(other = original))]
    must_match: String,
    #[validate(custom(function = text))]
    custom: String,
    #[validate(custom(function = number))]
    custom_number: u32,
    #[validate(custom(function = inner))]
    custom_dto: Inner,

    #[validate(length(min = 1))]
    optional_length: Option<String>,
    #[validate(range(min = 1))]
    optional_range: Option<u32>,
    #[validate(email)]
    optional_email: Option<String>,
    #[validate(url)]
    optional_url: Option<String>,
    #[validate(regex(path = *CODE))]
    optional_regex: Option<String>,
    #[validate(contains(pattern = "-"))]
    optional_contains: Option<String>,
    #[validate(does_not_contain(pattern = " "))]
    optional_does_not_contain: Option<String>,
    #[validate(required)]
    required_text: Option<String>,
    #[validate(required)]
    required_number: Option<u32>,
    #[validate(required)]
    required_list: Option<Vec<String>>,
    #[validate(required)]
    required_dto: Option<Inner>,
    optional_original: Option<String>,
    #[validate(must_match(other = optional_original))]
    optional_must_match: Option<String>,
    #[validate(custom(function = text))]
    optional_custom: Option<String>,

    #[validate(length(min = 1))]
    list_length: Vec<String>,
    originals: Vec<String>,
    #[validate(must_match(other = originals))]
    list_must_match: Vec<String>,
    #[validate(custom(function = texts))]
    list_custom: Vec<String>,

    #[validate(length(min = 1))]
    map_length: HashMap<String, u32>,
    #[validate(contains(pattern = "a"))]
    map_contains: HashMap<String, u32>,
    #[validate(does_not_contain(pattern = "a"))]
    map_does_not_contain: HashMap<String, u32>,

    #[validate(length(min = 1))]
    nested_list: Vec<Inner>,
    nested: Inner,
    optional_nested: Option<Inner>,
    nested_map: HashMap<String, Inner>,
}

#[request]
struct SearchRequest {
    #[validate(does_not_contain(pattern = " "))]
    path: String,
    #[header("x-tag")]
    #[validate(does_not_contain(pattern = " "))]
    header: String,
    #[validate(length(min = 1))]
    length: String,
    #[validate(range(min = 1))]
    range: Option<u32>,
    #[validate(email)]
    email: Option<String>,
    #[validate(url)]
    url: String,
    #[validate(regex(path = *CODE))]
    regex: String,
    #[validate(contains(pattern = "-"))]
    contains: String,
    #[validate(does_not_contain(pattern = " "))]
    does_not_contain: Option<String>,
    #[validate(required)]
    required: Option<u32>,
    original: String,
    #[validate(must_match(other = original))]
    must_match: String,
    #[validate(custom(function = text))]
    custom: String,
    #[validate(length(min = 1), custom(function = texts))]
    list: Vec<String>,
}

#[request(form)]
struct FormRequest {
    #[validate(does_not_contain(pattern = " "))]
    does_not_contain: String,
    #[validate(email)]
    email: Option<String>,
    #[validate(required)]
    required: Option<u32>,
    #[validate(length(min = 1))]
    list: Vec<String>,
}

#[request(form)]
struct UploadRequest {
    #[validate(does_not_contain(pattern = " "))]
    does_not_contain: String,
    #[validate(required)]
    file: Option<UploadedFile>,
    #[validate(length(min = 1))]
    files: Vec<UploadedFile>,
}

macro_rules! endpoint {
    ($name:ident, $request:ty, $method:ident, $path:literal) => {
        #[endpoint]
        struct $name;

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

endpoint!(Plain, PlainRequest, post, "/plain");
endpoint!(Search, SearchRequest, get, "/search/{path}");
endpoint!(Form, FormRequest, post, "/form");
endpoint!(Upload, UploadRequest, post, "/upload");

fn client() -> Generated {
    let assembled = App::new().openapi("rules", "1").assemble();
    generate(&assembled.model().openapi_document(None).unwrap()).unwrap()
}

fn members<'a>(code: &'a str, name: &str) -> Vec<&'a str> {
    let start = format!("export interface {name} {{\n");
    let body = code.split_once(&start).unwrap().1;
    let body = body.split_once("\n}").unwrap().0;
    let mut members: Vec<&str> = body.lines().map(str::trim).collect();
    members.sort_unstable();
    members
}

#[track_caller]
fn has_members(code: &str, name: &str, expected: &[&str]) {
    let mut expected = expected.to_vec();
    expected.sort_unstable();
    let found = members(code, name);
    // `required` on a nested dto writes the dto out in place.
    let found: Vec<&str> = found
        .into_iter()
        .filter(|member| !member.starts_with("required_dto: { "))
        .collect();
    assert_eq!(found, expected, "{name}");
}

const INNER: [&str; 11] = [
    "contains: string;",
    "custom: string;",
    "does_not_contain: string;",
    "email: string;",
    "length: string;",
    "must_match: string;",
    "original: string;",
    "range: number;",
    "regex: string;",
    "required: string;",
    "url: string;",
];

#[test]
fn every_field_with_a_rule_keeps_its_type() {
    let Generated { code, warnings } = client();
    assert_eq!(warnings, Vec::<String>::new());
    has_members(&code, "Inner", &INNER);
    has_members(
        &code,
        "PlainRequest",
        &[
            "contains: string;",
            "credit_card: string;",
            "custom: string;",
            "custom_dto: Inner;",
            "custom_number: number;",
            "does_not_contain: string;",
            "email: string;",
            "length: string;",
            "list_custom: string[];",
            "list_length: string[];",
            "list_must_match: string[];",
            "map_contains: { a: number; [key: string]: number };",
            "map_does_not_contain: { [key: string]: number };",
            "map_length: { [key: string]: number };",
            "must_match: string;",
            "nested: Inner;",
            "nested_list: Inner[];",
            "nested_map: { [key: string]: Inner };",
            "optional_contains?: string | null;",
            "optional_custom?: string | null;",
            "optional_does_not_contain?: string | null;",
            "optional_email?: string | null;",
            "optional_length?: string | null;",
            "optional_must_match?: string | null;",
            "optional_nested?: Inner | null;",
            "optional_original?: string | null;",
            "optional_range?: number | null;",
            "optional_regex?: string | null;",
            "optional_url?: string | null;",
            "original: string;",
            "originals: string[];",
            "range: number;",
            "ratio: number;",
            "regex: string;",
            "required_list: string[];",
            "required_number: number;",
            "required_text: string;",
            "several: string;",
            "url: string;",
        ],
    );
    assert!(code.contains("  required_dto: { contains: string; "));
    has_members(
        &code,
        "SearchRequest",
        &[
            "contains: string;",
            "custom: string;",
            "does_not_contain?: string;",
            "email?: string;",
            "header: string;",
            "length: string;",
            "list: string[];",
            "must_match: string;",
            "original: string;",
            "path: string;",
            "range?: number;",
            "regex: string;",
            "required: number;",
            "url: string;",
        ],
    );
    has_members(
        &code,
        "FormRequest",
        &[
            "does_not_contain: string;",
            "email?: string;",
            "list: string[];",
            "required: number;",
        ],
    );
    has_members(
        &code,
        "UploadRequest",
        &[
            "does_not_contain: string;",
            "file: File | Blob;",
            "files: (File | Blob)[];",
        ],
    );
}

// `Loose` is true when some part of a type takes anything, as `unknown` and `any` do.
const USAGE: &str = r#"
import type { FormRequest, Inner, PlainRequest, SearchRequest, UploadRequest } from "./api.ts";

type Loose<T> = unknown extends T
  ? true
  : T extends Blob
    ? false
    : T extends readonly (infer U)[]
      ? Loose<U>
      : T extends object
        ? { [K in keyof T]-?: Loose<T[K]> }[keyof T]
        : false;
type Typed<T> = [Loose<T>] extends [false] ? true : never;

export const inner: Typed<Inner> = true;
export const plain: Typed<PlainRequest> = true;
export const search: Typed<SearchRequest> = true;
export const form: Typed<FormRequest> = true;
export const upload: Typed<UploadRequest> = true;

// @ts-expect-error the check sees an unknown deep inside
export const unknownInside: Typed<{ a?: { b: unknown }[] }> = true;
// @ts-expect-error the check sees an any
export const anyInside: Typed<{ a: { [key: string]: any } }> = true;
"#;

#[test]
#[ignore = "needs npm and fetches TypeScript"]
fn the_client_with_rules_passes_tsc() {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("tsc-validation");
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("api.ts"), client().code).unwrap();
    fs::write(directory.join("usage.ts"), USAGE).unwrap();
    let output = Command::new("npx")
        .args(["--yes", "-p", "typescript@5", "tsc", "--strict", "--noEmit"])
        .args(["--target", "es2022", "--lib", "es2022,dom"])
        .args(["--module", "esnext", "--moduleResolution", "bundler"])
        .args(["--allowImportingTsExtensions", "usage.ts"])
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
