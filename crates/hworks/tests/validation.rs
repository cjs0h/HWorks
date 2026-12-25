#![forbid(unsafe_code)]

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, LinkedList, VecDeque};
use std::marker::PhantomData;
use std::net::IpAddr;
use std::num::{NonZeroU32, Wrapping};
use std::ops::{Bound, Range, RangeInclusive};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Duration;

use hworks::ValidationError;
use hworks::http::Method;
use hworks::prelude::*;
use hworks::regex::Regex;
use hworks::schemars::{JsonSchema, SchemaGenerator};
use hworks::serde::{Deserialize, Deserializer};
use hworks::serde_json::{Value, json};

static CODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Z]{2}\d{3}$").unwrap());

const BLANK: &str = "must be at least 1 character long";

fn not_reserved(value: &str) -> Result<(), ValidationError> {
    if value == "root" {
        return Err(ValidationError::new("reserved").with_message("is a reserved name".into()));
    }
    Ok(())
}

fn short(value: &str) -> Result<(), ValidationError> {
    if value.len() > 3 {
        return Err(ValidationError::new("long").with_message("is too long".into()));
    }
    Ok(())
}

fn even(value: u32) -> Result<(), ValidationError> {
    value
        .is_multiple_of(2)
        .then_some(())
        .ok_or_else(|| ValidationError::new("odd"))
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

async fn app() -> TestApp {
    TestApp::new(App::new().jwt(Jwt::hs256("a-test-secret-of-thirty-two-bytes!"))).await
}

async fn post(path: &str, body: Value) -> (u16, Value) {
    let res = app()
        .await
        .request(Method::POST, path)
        .json(&body)
        .send()
        .await;
    let status = res.status().as_u16();
    let json = if status == 204 {
        Value::Null
    } else {
        res.json()
    };
    (status, json)
}

async fn errors(path: &str, body: Value) -> Value {
    let (status, body) = post(path, body).await;
    assert_eq!(status, 400, "{body}");
    body["errors"].clone()
}

async fn accepted(path: &str, body: Value) {
    let (status, body) = post(path, body).await;
    assert_eq!(status, 204, "{body}");
}

// Every rule with its default message.

#[dto]
#[serde(rename_all = "camelCase")]
pub struct Address {
    #[validate(length(equal = 5))]
    pub post_code: String,
}

#[request]
#[serde(rename_all = "camelCase")]
pub struct RulesRequest {
    #[validate(email)]
    pub email: Option<String>,
    #[validate(url)]
    pub home_page: Option<String>,
    #[validate(length(min = 2, max = 4))]
    pub first_name: Option<String>,
    #[validate(length(min = 1, max = 2))]
    pub tags: Option<Vec<String>>,
    #[validate(length(equal = 2))]
    pub pair: Option<Vec<u32>>,
    #[validate(length(max = 1))]
    pub limits: Option<HashMap<String, u32>>,
    #[validate(range(min = 18, max = 99))]
    pub age: Option<u32>,
    #[validate(range(exclusive_min = 0.0, exclusive_max = 1.0))]
    pub ratio: Option<f64>,
    #[validate(contains(pattern = "-"))]
    pub slug: Option<String>,
    #[validate(does_not_contain(pattern = " "))]
    pub handle: Option<String>,
    #[validate(regex(path = *CODE))]
    pub code: Option<String>,
    #[validate(regex(path = "CODE"))]
    pub other_code: Option<String>,
    #[validate(credit_card)]
    pub card_number: Option<String>,
    #[validate(required)]
    pub terms: Option<bool>,
    pub pass_word: Option<String>,
    #[validate(must_match(other = pass_word))]
    pub repeat_word: Option<String>,
    #[validate(length(min = 1))]
    pub nickname: Option<Option<String>>,
}

endpoint!(Rules, RulesRequest, "/rules");

#[tokio::test]
async fn values_that_pass_are_accepted() {
    accepted(
        "/rules",
        json!({
            "email": "ann@example.com", "homePage": "https://example.com", "firstName": "Ann",
            "tags": ["a"], "pair": [1, 2], "limits": {"a": 1}, "age": 18, "ratio": 0.5,
            "slug": "a-b", "handle": "ann", "code": "AB123", "otherCode": "AB123",
            "cardNumber": "4111111111111111", "terms": true, "passWord": "x",
            "repeatWord": "x", "nickname": "a",
        }),
    )
    .await;
    accepted(
        "/rules",
        json!({"firstName": "Anna", "age": 99, "terms": false}),
    )
    .await;
}

#[tokio::test]
async fn every_failed_rule_is_reported_under_the_client_name() {
    let (status, body) = post(
        "/rules",
        json!({
            "email": "nope", "homePage": "nope", "firstName": "A", "tags": [], "pair": [1],
            "limits": {"a": 1, "b": 2}, "age": 17, "ratio": 1.0, "slug": "ab", "handle": "a b",
            "code": "ab", "otherCode": "ab", "cardNumber": "1234", "passWord": "x",
            "repeatWord": "y", "nickname": "",
        }),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(body["title"], "One or more fields are invalid");
    // The list is whole.
    assert_eq!(body["detail"], Value::Null);
    assert_eq!(body["type"], "about:blank");
    assert_eq!(
        body["errors"],
        json!({
            "email": ["must be a valid email address"],
            "homePage": ["must be a valid URL"],
            "firstName": ["must be at least 2 characters long"],
            "tags": ["must have at least 1 item"],
            "pair": ["must have exactly 2 items"],
            "limits": ["must have at most 1 item"],
            "age": ["must be at least 18"],
            "ratio": ["must be less than 1"],
            "slug": ["must contain `-`"],
            "handle": ["must not contain ` `"],
            "code": ["has the wrong format"],
            "otherCode": ["has the wrong format"],
            "cardNumber": ["must be a valid card number"],
            "terms": ["is required"],
            "repeatWord": ["must match `passWord`"],
            "nickname": [BLANK],
        })
    );
}

#[tokio::test]
async fn both_ends_of_a_bound_are_checked() {
    let found = errors(
        "/rules",
        json!({"firstName": "Annie", "tags": ["a", "b", "c"], "age": 100, "ratio": 0, "terms": true}),
    )
    .await;
    assert_eq!(
        found,
        json!({
            "firstName": ["must be at most 4 characters long"],
            "tags": ["must have at most 2 items"],
            "age": ["must be at most 99"],
            "ratio": ["must be greater than 0"],
        })
    );
}

// Every rule with its own message.

const TOO_SHORT: &str = "is too short";

#[request]
pub struct MessagesRequest {
    #[validate(email(message = "give a real address"))]
    pub email: Option<String>,
    #[validate(url(message = "give a link"))]
    pub link: Option<String>,
    #[validate(length(min = 2, max = 3, message = "two or three"))]
    pub word: Option<String>,
    #[validate(length(equal = 2, message = TOO_SHORT))]
    pub pair: Option<Vec<u8>>,
    #[validate(range(min = 1, max = 2, message = "one or two"))]
    pub choice: Option<u8>,
    #[validate(range(exclusive_min = 0, exclusive_max = 10, message = "inside"))]
    pub inside: Option<i32>,
    #[validate(contains(pattern = "-", message = "needs a dash"))]
    pub slug: Option<String>,
    #[validate(does_not_contain(pattern = " ", message = "no spaces"))]
    pub handle: Option<String>,
    #[validate(regex(path = *CODE, message = "bad code"))]
    pub code: Option<String>,
    #[validate(credit_card(message = "bad card"))]
    pub card: Option<String>,
    #[validate(required(message = "accept the terms"))]
    pub terms: Option<bool>,
    pub secret: Option<String>,
    #[validate(must_match(other = secret, message = "type it again"))]
    pub again: Option<String>,
    #[validate(custom(function = not_reserved, message = "pick another"))]
    pub name: Option<String>,
}

endpoint!(Messages, MessagesRequest, "/messages");

#[tokio::test]
async fn a_message_on_a_rule_replaces_the_default() {
    let found = errors(
        "/messages",
        json!({
            "email": "x", "link": "x", "word": "x", "pair": [], "choice": 3, "inside": 10,
            "slug": "x", "handle": "a b", "code": "x", "card": "1", "again": "y", "name": "root",
        }),
    )
    .await;
    assert_eq!(
        found,
        json!({
            "email": ["give a real address"],
            "link": ["give a link"],
            "word": ["two or three"],
            "pair": ["is too short"],
            "choice": ["one or two"],
            "inside": ["inside"],
            "slug": ["needs a dash"],
            "handle": ["no spaces"],
            "code": ["bad code"],
            "card": ["bad card"],
            "terms": ["accept the terms"],
            "again": ["type it again"],
            "name": ["pick another"],
        })
    );
    accepted("/messages", json!({"terms": true})).await;
}

// Custom rules.

#[request]
pub struct CustomRequest {
    #[validate(custom(function = not_reserved), custom(function = short))]
    pub name: String,
    #[validate(custom(function = "even"))]
    pub count: u32,
    #[validate(custom(function = Self::filled))]
    pub note: String,
}

impl CustomRequest {
    fn filled(note: &str) -> Result<(), ValidationError> {
        if note.trim().is_empty() {
            return Err(ValidationError::new("blank").with_message("must say something".into()));
        }
        Ok(())
    }
}

endpoint!(Custom, CustomRequest, "/custom");

#[tokio::test]
async fn custom_rules_report_their_own_message_or_that_the_value_is_invalid() {
    accepted("/custom", json!({"name": "ann", "count": 2, "note": "hi"})).await;
    assert_eq!(
        errors("/custom", json!({"name": "root", "count": 3, "note": " "})).await,
        json!({
            "name": ["is a reserved name", "is too long"],
            "count": ["is invalid"],
            "note": ["must say something"],
        })
    );
}

// Nested types, with no marker on the field that holds them.

#[dto]
#[derive(Clone)]
pub struct Card {
    #[validate(length(min = 1))]
    pub number: String,
}

#[dto]
#[serde(rename_all = "kebab-case")]
pub struct Billing {
    pub home_address: Address,
}

#[derive(PartialEq, Eq, Hash)]
#[dto]
#[serde(rename_all = "lowercase")]
pub enum Colour {
    Red,
}

#[dto]
pub struct Category {
    #[validate(length(min = 1))]
    pub name: String,
    #[serde(default)]
    pub children: Vec<Category>,
    pub next: Option<Box<Category>>,
}

#[dto]
pub struct Bounds<T> {
    #[validate(required)]
    pub from: Option<T>,
    pub rest: Option<Vec<T>>,
}

#[dto]
pub struct Wrapped(Card);

#[dto]
pub struct Duo(Card, String, Card);

#[dto]
#[serde(transparent)]
pub struct Handle {
    #[validate(length(min = 3))]
    pub value: String,
}

#[dto]
pub struct Stored {
    pub card: Card,
}

#[dto]
#[serde(rename_all = "camelCase")]
pub struct Paging {
    #[validate(range(min = 1))]
    pub page_size: Option<u32>,
}

pub type Names = Vec<String>;

#[request]
#[serde(rename_all = "camelCase")]
pub struct NestingRequest {
    pub home_address: Option<Address>,
    pub billing: Option<Billing>,
    pub boxed: Option<Box<Card>>,
    #[validate(length(max = 1))]
    #[serde(default)]
    pub cards: Vec<Card>,
    pub gaps: Option<Vec<Option<Card>>>,
    pub grid: Option<Vec<Vec<Card>>>,
    pub two: Option<[Card; 2]>,
    pub labelled: Option<(String, Card)>,
    #[serde(default)]
    pub by_label: HashMap<String, Card>,
    #[serde(default)]
    pub by_rank: BTreeMap<u32, Card>,
    #[serde(default)]
    pub by_colour: HashMap<Colour, Card>,
    #[serde(default)]
    pub shelves: HashMap<String, Vec<Card>>,
    pub tree: Option<Category>,
    pub words: Option<Bounds<String>>,
    pub hand: Option<Bounds<Card>>,
    pub wrapped: Option<Wrapped>,
    pub duo: Option<Duo>,
    pub handle: Option<Handle>,
    pub stored: Option<Stored>,
    #[validate(nested)]
    pub marked: Option<Card>,
    #[validate(length(min = 1))]
    pub aliased: Option<Names>,
    #[serde(flatten)]
    pub paging: Paging,
    #[serde(skip)]
    pub internal: Option<String>,
}

endpoint!(Nesting, NestingRequest, "/nesting");

#[tokio::test]
async fn rules_run_wherever_a_dto_appears() {
    let bad = || json!({"number": ""});
    let good = || json!({"number": "1"});
    let found = errors(
        "/nesting",
        json!({
            "homeAddress": {"postCode": "1"},
            "billing": {"home-address": {"postCode": "1"}},
            "boxed": bad(),
            "cards": [good(), bad()],
            "gaps": [null, bad()],
            "grid": [[good()], [good(), bad()]],
            "two": [good(), bad()],
            "labelled": ["x", bad()],
            "byLabel": {"kid": bad()},
            "byRank": {"7": bad()},
            "byColour": {"red": bad()},
            "shelves": {"top": [bad()]},
            "tree": {"name": "a", "children": [{"name": "b", "children": [{"name": ""}]}],
                     "next": {"name": ""}},
            "words": {},
            "hand": {"rest": [bad()]},
            "wrapped": bad(),
            "duo": [bad(), "x", bad()],
            "handle": "ab",
            "stored": {"card": bad()},
            "marked": bad(),
            "aliased": [],
            "pageSize": 0,
        }),
    )
    .await;
    assert_eq!(
        found,
        json!({
            "homeAddress.postCode": ["must be exactly 5 characters long"],
            "billing.home-address.postCode": ["must be exactly 5 characters long"],
            "boxed.number": [BLANK],
            "cards": ["must have at most 1 item"],
            "cards[1].number": [BLANK],
            "gaps[1].number": [BLANK],
            "grid[1][1].number": [BLANK],
            "two[1].number": [BLANK],
            "labelled[1].number": [BLANK],
            "byLabel.kid.number": [BLANK],
            "byRank.7.number": [BLANK],
            "byColour.red.number": [BLANK],
            "shelves.top[0].number": [BLANK],
            "tree.children[0].children[0].name": [BLANK],
            "tree.next.name": [BLANK],
            "words.from": ["is required"],
            "hand.from": ["is required"],
            "hand.rest[0].number": [BLANK],
            "wrapped.number": [BLANK],
            "duo[0].number": [BLANK],
            "duo[2].number": [BLANK],
            "handle": ["must be at least 3 characters long"],
            "stored.card.number": [BLANK],
            "marked.number": [BLANK],
            "aliased": ["must have at least 1 item"],
            "pageSize": ["must be at least 1"],
        })
    );
    accepted("/nesting", json!({"handle": "abc", "cards": [good()]})).await;
}

#[derive(hworks::serde::Serialize, Deserialize, JsonSchema)]
#[serde(crate = "hworks::serde")]
#[schemars(crate = "hworks::schemars")]
pub struct Foreign;

impl hworks::Validate for Foreign {}

#[derive(hworks::serde::Serialize, Deserialize, JsonSchema)]
#[serde(crate = "hworks::serde")]
#[schemars(crate = "hworks::schemars")]
pub struct Opaque;

// A response is never validated, so building this is the test: it may hold a generic dto
// whose type argument HWorks cannot validate.
#[response]
pub struct History {
    pub span: Bounds<Opaque>,
}

// A tuple is looked into element by element, whatever stands beside the dto in it.
#[request]
pub struct TupleRequest {
    #[serde(default)]
    pub pairs: Vec<(Foreign, Card)>,
    pub five: Option<(u8, u8, u8, u8, Card)>,
    #[serde(default)]
    pub named: HashMap<String, (Foreign, Box<Card>)>,
    pub nested: Option<[(Foreign, (u8, Card)); 1]>,
}

endpoint!(Tuples, TupleRequest, "/tuples");

#[tokio::test]
async fn a_dto_in_a_tuple_is_checked_whatever_stands_beside_it() {
    let bad = || json!({"number": ""});
    let found = errors(
        "/tuples",
        json!({
            "pairs": [[null, {"number": "1"}], [null, bad()]],
            "five": [1, 2, 3, 4, bad()],
            "named": {"a": [null, bad()]},
            "nested": [[null, [1, bad()]]],
        }),
    )
    .await;
    assert_eq!(
        found,
        json!({
            "pairs[1][1].number": [BLANK],
            "five[4].number": [BLANK],
            "named.a[1].number": [BLANK],
            "nested[0][1][1].number": [BLANK],
        })
    );
}

// A map's keys can be a dto too, or a value object, which does not hide the values.
#[derive(PartialEq, Eq, Hash, PartialOrd, Ord)]
#[dto]
#[serde(transparent)]
pub struct CountryCode {
    #[validate(length(equal = 2))]
    pub code: String,
}

#[derive(hworks::serde::Serialize, Deserialize, JsonSchema, PartialEq, Eq, Hash)]
#[serde(crate = "hworks::serde")]
#[schemars(crate = "hworks::schemars")]
pub struct ForeignId(String);

impl hworks::Validate for ForeignId {}

pub type Rates = HashMap<CountryCode, u32>;

#[request]
pub struct KeysRequest {
    #[serde(default)]
    pub prices: HashMap<CountryCode, u32>,
    pub sorted: Option<Vec<BTreeMap<CountryCode, Card>>>,
    pub aliased: Option<Rates>,
    pub generic: Option<Bounds<HashMap<CountryCode, u32>>>,
    #[serde(default)]
    pub by_id: HashMap<ForeignId, Card>,
}

endpoint!(Keys, KeysRequest, "/keys");

#[tokio::test]
async fn the_keys_of_a_map_are_checked() {
    let code = "must be exactly 2 characters long";
    let found = errors(
        "/keys",
        json!({
            "prices": {"SE": 1, "USA": 2},
            "sorted": [{"X": {"number": ""}}],
            "aliased": {"USA": 1},
            "generic": {"from": {"USA": 1}},
            "by_id": {"a": {"number": ""}},
        }),
    )
    .await;
    assert_eq!(
        found,
        json!({
            "prices.USA": [code],
            "sorted[0].X": [code],
            "sorted[0].X.number": [BLANK],
            "aliased.USA": [code],
            "generic.from.USA": [code],
            "by_id.a.number": [BLANK],
        })
    );
    accepted("/keys", json!({"prices": {"SE": 1}})).await;
}

// Enum variants: the key follows the document, so it depends on how serde tags the enum.

#[dto]
#[serde(rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum Payment {
    Cash,
    ByCard(Card),
    Split(Card, Card),
    BankTransfer {
        payer_card: Card,
    },
    #[serde(rename = "giftCard")]
    Gift {
        card_details: Vec<Card>,
    },
    #[serde(rename_all = "UPPERCASE")]
    Voucher {
        code_card: Option<Card>,
    },
}

#[dto]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Internal {
    Plain(Card),
    HeldBy { holder: Card },
}

#[dto]
#[serde(tag = "kind", content = "data")]
pub enum Adjacent {
    One(Card),
    Two { card: Card },
    Pair(Card, Card),
}

#[dto]
#[serde(untagged)]
pub enum Untagged {
    Card(Card),
    Holder { holder: Card },
}

#[dto]
pub enum Mixed {
    Tagged(Card),
    #[serde(untagged)]
    Bare(Address),
}

#[request]
pub struct EnumsRequest {
    #[serde(default)]
    pub payments: Vec<Payment>,
    #[serde(default)]
    pub internal: Vec<Internal>,
    #[serde(default)]
    pub adjacent: Vec<Adjacent>,
    #[serde(default)]
    pub untagged: Vec<Untagged>,
    #[serde(default)]
    pub mixed: Vec<Mixed>,
}

endpoint!(Enums, EnumsRequest, "/enums");

#[tokio::test]
async fn rules_run_inside_enum_variants() {
    let bad = || json!({"number": ""});
    let found = errors(
        "/enums",
        json!({
            "payments": [
                "cash",
                {"by_card": bad()},
                {"split": [{"number": "1"}, bad()]},
                {"bank_transfer": {"payerCard": bad()}},
                {"giftCard": {"cardDetails": [bad()]}},
                {"voucher": {"CODE_CARD": bad()}},
            ],
            "internal": [{"type": "plain", "number": ""}, {"type": "heldBy", "holder": bad()}],
            "adjacent": [
                {"kind": "One", "data": bad()},
                {"kind": "Two", "data": {"card": bad()}},
                {"kind": "Pair", "data": [bad(), {"number": "1"}]},
            ],
            "untagged": [bad(), {"holder": bad()}],
            "mixed": [{"Tagged": bad()}, {"postCode": "1"}],
        }),
    )
    .await;
    assert_eq!(
        found,
        json!({
            "payments[1].by_card.number": [BLANK],
            "payments[2].split[1].number": [BLANK],
            "payments[3].bank_transfer.payerCard.number": [BLANK],
            "payments[4].giftCard.cardDetails[0].number": [BLANK],
            "payments[5].voucher.CODE_CARD.number": [BLANK],
            "internal[0].number": [BLANK],
            "internal[1].holder.number": [BLANK],
            "adjacent[0].data.number": [BLANK],
            "adjacent[1].data.card.number": [BLANK],
            "adjacent[2].data[0].number": [BLANK],
            "untagged[0].number": [BLANK],
            "untagged[1].holder.number": [BLANK],
            "mixed[0].Tagged.number": [BLANK],
            "mixed[1].postCode": ["must be exactly 5 characters long"],
        })
    );
}

// Each source has its own name for a field.

#[dto]
#[serde(rename_all = "camelCase")]
pub struct Sorting {
    #[validate(length(min = 2))]
    pub sort_key: Option<String>,
}

#[request]
#[serde(rename_all = "camelCase")]
pub struct ScopedRequest {
    #[validate(range(min = 10))]
    pub org_id: u32,
    #[serde(rename = "team")]
    #[validate(range(min = 10))]
    pub team_id: u32,
    #[validate(range(min = 1))]
    pub page_size: u32,
    #[serde(rename = "q")]
    #[validate(length(min = 2))]
    pub search_text: String,
    #[header("x-tenant-id")]
    #[validate(length(min = 3))]
    pub tenant: String,
    #[header("x-tenant-again")]
    #[validate(must_match(other = tenant))]
    pub tenant_again: String,
    #[claim("email")]
    #[validate(email)]
    pub caller_email: String,
    #[serde(flatten)]
    pub sorting: Sorting,
}

#[endpoint]
pub struct Scoped;

impl Endpoint for Scoped {
    type Request = ScopedRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.get("/orgs/{org_id}/teams/{team_id}");
    }

    async fn handle(&self, _: ScopedRequest) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[tokio::test]
async fn route_query_header_and_claim_errors_use_the_name_the_client_used() {
    let res = app()
        .await
        .as_user(Principal::new("u1").claim("email", "nope"))
        .request(Method::GET, "/orgs/1/teams/2?pageSize=0&q=a&sortKey=b")
        .header("x-tenant-id", "ab")
        .header("x-tenant-again", "cd")
        .send()
        .await;
    assert_eq!(res.status(), 400, "{}", res.text());
    assert_eq!(
        res.json()["errors"],
        json!({
            "org_id": ["must be at least 10"],
            "team_id": ["must be at least 10"],
            "pageSize": ["must be at least 1"],
            "q": ["must be at least 2 characters long"],
            "x-tenant-id": ["must be at least 3 characters long"],
            "x-tenant-again": ["must match `x-tenant-id`"],
            "email": ["must be a valid email address"],
            "sortKey": ["must be at least 2 characters long"],
        })
    );
}

// The schema carries the rules.

fn schema<T: JsonSchema>() -> Value {
    SchemaGenerator::default()
        .into_root_schema_for::<T>()
        .to_value()
}

#[test]
fn the_rules_reach_the_schema() {
    let rules = schema::<RulesRequest>();
    let field = |name: &str| &rules["properties"][name];
    assert_eq!(field("email")["format"], "email");
    assert_eq!(field("homePage")["format"], "uri");
    assert_eq!(field("firstName")["minLength"], 2);
    assert_eq!(field("firstName")["maxLength"], 4);
    assert_eq!(field("tags")["minItems"], 1);
    assert_eq!(field("tags")["maxItems"], 2);
    assert_eq!(field("pair")["minItems"], 2);
    assert_eq!(field("pair")["maxItems"], 2);
    assert_eq!(field("limits")["maxProperties"], 1);
    assert_eq!(field("age")["minimum"], 18);
    assert_eq!(field("age")["maximum"], 99);
    assert_eq!(field("ratio")["exclusiveMinimum"], 0.0);
    assert_eq!(field("ratio")["exclusiveMaximum"], 1.0);
    assert_eq!(field("slug")["pattern"], r"\-");
    assert_eq!(field("code")["pattern"], CODE.as_str());
    assert_eq!(rules["required"], json!(["terms"]));

    let messages = schema::<MessagesRequest>();
    assert_eq!(messages["required"], json!(["terms"]));
    assert_eq!(messages["properties"]["terms"]["type"], "boolean");
    assert_eq!(messages["properties"]["inside"]["exclusiveMaximum"], 10);

    let nesting = schema::<NestingRequest>();
    let post_code = &nesting["$defs"]["Address"]["properties"]["postCode"];
    assert_eq!(post_code["minLength"], 5);
    assert_eq!(post_code["maxLength"], 5);
}

// Each regex rule is built once.

thread_local!(static BUILDS: Cell<u32> = const { Cell::new(0) });

fn counted() -> Regex {
    BUILDS.set(BUILDS.get() + 1);
    Regex::new("^a").unwrap()
}

#[request]
pub struct CountedRequest {
    #[validate(regex(path = counted()))]
    pub value: String,
}

endpoint!(Counted, CountedRequest, "/counted");

#[tokio::test]
async fn a_regex_rule_is_built_once() {
    let app = app().await;
    // Starting the application also calls it, for the schema.
    let at_start = BUILDS.get();
    for value in ["a", "b", "c"] {
        app.request(Method::POST, "/counted")
            .json(&json!({"value": value}))
            .send()
            .await;
    }
    assert_eq!(BUILDS.get() - at_start, 1);
}

// Bounds on what a client can make the server do.

#[tokio::test]
async fn at_most_a_hundred_failures_are_reported() {
    let cards: Vec<Value> = (0..10_000).map(|_| json!({"number": ""})).collect();
    let (status, body) = post("/nesting", json!({"cards": cards})).await;
    assert_eq!(status, 400);
    assert_eq!(body["errors"].as_object().unwrap().len(), 100);
    assert_eq!(
        body["detail"],
        "the list stops at the first 100 failed rules"
    );
}

#[tokio::test]
async fn a_long_map_key_is_cut_short_in_the_error() {
    let key = "é".repeat(10_000);
    let found = errors("/nesting", json!({"byLabel": {key: {"number": ""}}})).await;
    // 64 bytes.
    let expected = format!("byLabel.{}....number", "é".repeat(32));
    assert_eq!(found, json!({expected: [BLANK]}));
}

#[tokio::test]
async fn a_very_long_value_is_checked() {
    let long = "a".repeat(600_000);
    let found = errors(
        "/rules",
        json!({"email": format!("{long}@{long}"), "firstName": long, "terms": true}),
    )
    .await;
    assert_eq!(found.as_object().unwrap().len(), 2);
}

#[tokio::test]
async fn a_deep_body_is_checked_to_its_end() {
    // As deep as a JSON body can be.
    let mut tree = json!({"name": ""});
    for _ in 0..62 {
        tree = json!({"name": "a", "children": [tree]});
    }
    let found = errors("/nesting", json!({"tree": tree})).await;
    // A long path keeps its start and its end.
    let path = format!("tree{}.name", ".children[0]".repeat(62));
    let expected = format!("{}...{}", &path[..128], &path[path.len() - 128..]);
    assert_eq!(found, json!({expected: [BLANK]}));
}

#[dto]
pub struct Link {
    pub next: Option<Box<Link>>,
}

// Stands for a body format with no nesting limit of its own.
fn chain<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Box<Link>>, D::Error> {
    let length = u32::deserialize(deserializer)?;
    Ok((0..length).fold(None, |next, _| Some(Box::new(Link { next }))))
}

#[request]
pub struct ChainRequest {
    #[serde(deserialize_with = "chain")]
    #[schemars(with = "u32")]
    pub chain: Option<Box<Link>>,
}

endpoint!(Chain, ChainRequest, "/chain");

#[tokio::test]
async fn a_value_too_deep_to_check_is_refused() {
    accepted("/chain", json!({"chain": 200})).await;
    let found = errors("/chain", json!({"chain": 5_000})).await;
    let (key, messages) = found.as_object().unwrap().iter().next().unwrap();
    assert!(key.starts_with("chain.next.next"), "{key}");
    assert_eq!(*messages, json!(["is nested too deeply"]));
}

fn lenient<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    let text = String::deserialize(deserializer)?;
    text.parse().map_err(hworks::serde::de::Error::custom)
}

#[request]
pub struct ScoreRequest {
    #[serde(deserialize_with = "lenient")]
    #[schemars(with = "String")]
    #[validate(range(min = 0.0))]
    pub score: f64,
}

endpoint!(Score, ScoreRequest, "/score");

#[tokio::test]
async fn what_is_not_a_number_is_outside_every_range() {
    assert_eq!(
        errors("/score", json!({"score": "NaN"})).await,
        json!({"score": ["must be at least 0"]})
    );
    accepted("/score", json!({"score": "1"})).await;
}

// A field HWorks cannot check says so, and then nothing inside it is looked at.

#[derive(hworks::serde::Serialize, Deserialize, JsonSchema)]
#[serde(crate = "hworks::serde")]
#[schemars(crate = "hworks::schemars")]
pub struct Bag<T>(pub Vec<T>);

#[dto]
pub struct Unchecked(#[validate(skip)] Bag<Card>);

#[dto]
pub enum Unseen {
    Held(#[validate(skip)] Bag<Card>),
}

#[request]
pub struct SkipRequest {
    #[validate(skip)]
    pub bag: Option<Bag<Card>>,
    pub wrapped: Option<Unchecked>,
    pub unseen: Option<Unseen>,
    #[validate(length(max = 1))]
    #[serde(default)]
    pub names: Vec<String>,
}

endpoint!(Skips, SkipRequest, "/skips");

#[tokio::test]
async fn a_skipped_field_is_not_looked_into() {
    let bad = || json!({"number": ""});
    accepted(
        "/skips",
        json!({"bag": [bad()], "wrapped": [bad()], "unseen": {"Held": [bad()]}, "names": ["a"]}),
    )
    .await;
    assert_eq!(
        errors("/skips", json!({"names": ["a", "b"]})).await,
        json!({"names": ["must have at most 1 item"]})
    );
}

// The cap stops the work, not only the answer.

thread_local!(static CALLS: Cell<u32> = const { Cell::new(0) });

fn never(value: &str) -> Result<(), ValidationError> {
    CALLS.set(CALLS.get() + 1);
    Err(ValidationError::new("taken").with_message(format!("{value} is taken").into()))
}

#[dto]
pub struct Refused {
    #[validate(custom(function = never))]
    pub name: String,
}

#[request]
pub struct RefusedRequest {
    #[serde(default)]
    pub list: Vec<Refused>,
    #[serde(default)]
    pub map: HashMap<String, Refused>,
    #[serde(default)]
    pub pairs: Vec<(u8, Refused)>,
    // Comes after the others, so it is reached only when they have not used up the cap.
    pub after: Option<Refused>,
}

endpoint!(Refusals, RefusedRequest, "/refused");

#[tokio::test]
async fn nothing_more_is_checked_once_a_hundred_have_failed() {
    let item = json!({"name": "ann"});
    let list: Vec<_> = (0..1_000).map(|_| item.clone()).collect();
    let map: BTreeMap<String, _> = (0..1_000).map(|i| (i.to_string(), item.clone())).collect();
    let pairs: Vec<_> = (0..1_000).map(|_| json!([0, item])).collect();
    for body in [
        json!({"list": list}),
        json!({"map": map}),
        json!({"pairs": pairs}),
        json!({"list": list, "after": item}),
    ] {
        CALLS.set(0);
        errors("/refused", body).await;
        assert_eq!(CALLS.get(), 100);
    }
}

#[tokio::test]
async fn a_long_message_is_cut() {
    let found = errors("/refused", json!({"list": [{"name": "é".repeat(100_000)}]})).await;
    // 256 bytes.
    let expected = format!("{}...", "é".repeat(128));
    assert_eq!(found, json!({"list[0].name": [expected]}));
}

// Every way of recursing counts towards the depth.

#[dto]
pub enum Negation {
    Leaf,
    Not(Box<Negation>),
}

#[dto]
pub struct Pairs {
    pub next: Option<Box<(u8, Pairs)>>,
}

#[dto]
pub struct Wide {
    #[validate(email, contains(pattern = "a"), length(min = 1))]
    pub a: String,
    #[validate(email, contains(pattern = "a"), length(min = 1))]
    pub b: String,
    #[validate(email, contains(pattern = "a"), length(min = 1))]
    pub c: String,
    #[validate(email, contains(pattern = "a"), length(min = 1))]
    pub d: String,
    #[validate(email, contains(pattern = "a"), length(min = 1))]
    pub e: String,
    #[validate(email, contains(pattern = "a"), length(min = 1))]
    pub f: String,
    #[validate(email, contains(pattern = "a"), length(min = 1))]
    pub g: String,
    #[validate(email, contains(pattern = "a"), length(min = 1))]
    pub h: String,
    pub next: Option<Box<Wide>>,
}

fn negations<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Negation>, D::Error> {
    let depth = u32::deserialize(deserializer)?;
    Ok(Some((0..depth).fold(Negation::Leaf, |inner, _| {
        Negation::Not(Box::new(inner))
    })))
}

fn pairs<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Pairs>, D::Error> {
    let depth = u32::deserialize(deserializer)?;
    Ok(Some((0..depth).fold(Pairs { next: None }, |inner, _| {
        Pairs {
            next: Some(Box::new((0, inner))),
        }
    })))
}

fn wide<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Box<Wide>>, D::Error> {
    let depth = u32::deserialize(deserializer)?;
    let ok = || "a@a.com".to_owned();
    Ok((0..depth).fold(None, |next, _| {
        Some(Box::new(Wide {
            a: ok(),
            b: ok(),
            c: ok(),
            d: ok(),
            e: ok(),
            f: ok(),
            g: ok(),
            h: ok(),
            next,
        }))
    }))
}

#[request]
pub struct RecursionRequest {
    #[serde(default, deserialize_with = "negations")]
    #[schemars(with = "u32")]
    pub not: Option<Negation>,
    #[serde(default, deserialize_with = "pairs")]
    #[schemars(with = "u32")]
    pub pairs: Option<Pairs>,
    #[serde(default, deserialize_with = "wide")]
    #[schemars(with = "u32")]
    pub wide: Option<Box<Wide>>,
}

endpoint!(Recursion, RecursionRequest, "/recursion");

#[tokio::test]
async fn every_way_of_recursing_stops_at_the_depth_limit() {
    for field in ["not", "pairs", "wide"] {
        accepted("/recursion", json!({field: 100})).await;
        let found = errors("/recursion", json!({field: 5_000})).await;
        let found = found.as_object().unwrap();
        assert!(!found.is_empty(), "{field}");
        for messages in found.values() {
            assert_eq!(*messages, json!(["is nested too deeply"]), "{field}");
        }
    }
}

// A host too long to be one is refused without being read as one.

#[dto]
pub struct Site {
    #[validate(url)]
    pub url: Option<String>,
    #[validate(email)]
    pub mail: Option<String>,
}

#[request]
pub struct LinkRequest {
    #[validate(url(schemes("file", "ftp", "mailto", "news", "ws", "wss")))]
    pub link: Option<String>,
    #[serde(default)]
    pub sites: Vec<Site>,
}

endpoint!(Linked, LinkRequest, "/link");

#[tokio::test]
async fn a_url_with_a_host_longer_than_253_bytes_is_refused() {
    let longest = "a".repeat(253);
    let long = "a".repeat(254);
    let filler = "a".repeat(1_000);
    for link in [
        format!("http://{longest}"),
        format!("https://{longest}:8080/{filler}?{filler}#{filler}"),
        format!("http://[::1]:80/{filler}"),
        format!("file:///{filler}"),
        format!("mailto:{filler}@example.com"),
        format!("news:{filler}"),
    ] {
        accepted("/link", json!({"link": link})).await;
    }
    for link in [
        format!("http://{long}"),
        format!("HTTPS://{long}:8080"),
        format!("ws://{long}/path"),
        format!("wss://{long}?q"),
        format!("ftp://{long}:21"),
        format!("file://{long}"),
        format!("news://{long}"),
    ] {
        assert_eq!(
            errors("/link", json!({"link": link})).await,
            json!({"link": ["must be a valid URL"]}),
            "{link}"
        );
    }
}

// A host in punycode is costly to read, so one request may hold only so many bytes of them.

#[tokio::test]
async fn a_request_may_hold_32_kb_of_international_host_names() {
    const TOO_MANY: &str = "cannot be checked: too many international host names in one request";
    // 200 bytes each, so 163 of them fit.
    for label in ["xn--fiq228c.", "XN--fiq228c."] {
        let url = format!("http://{}abcdefgh", label.repeat(16));
        let sites = |count: usize| json!({"sites": vec![json!({"url": url}); count]});
        let found = errors("/link", sites(165)).await;
        assert_eq!(found["sites[163].url"], json!([TOO_MANY]), "{label}");
        assert_eq!(found["sites[164].url"], json!([TOO_MANY]), "{label}");
        accepted("/link", sites(163)).await;
    }
    // Other hosts are not counted.
    let ascii = json!({"url": format!("http://{}.com", "a".repeat(200)), "mail": "a@example.com"});
    accepted("/link", json!({"sites": vec![ascii; 1_000]})).await;
}

// Binding errors repeat the client's keys, under the same caps.

#[dto]
#[serde(deny_unknown_fields)]
pub struct Closed {
    pub n: Option<u8>,
}

#[request]
pub struct TypedRequest {
    pub counts: Option<HashMap<String, u32>>,
    pub closed: Option<Closed>,
    pub tree: Option<Category>,
}

endpoint!(Typed, TypedRequest, "/typed");

#[tokio::test]
async fn binding_errors_cut_keys_and_paths_too() {
    let long = "é".repeat(100_000);
    let cut = format!("{}...", "é".repeat(32));
    assert_eq!(
        errors("/typed", json!({"counts": {&long: "x"}})).await,
        json!({format!("counts.{cut}"): ["must be a whole number"]})
    );
    let unknown = errors("/typed", json!({"closed": {&long: 1}})).await;
    let (key, messages) = unknown.as_object().unwrap().iter().next().unwrap();
    assert!(key.starts_with(&format!("closed.{cut}")), "{key}");
    assert!(key.len() <= 259, "{key}");
    assert_eq!(*messages, json!(["is not expected"]));
    let mut tree = json!({"name": 1});
    for _ in 0..60 {
        tree = json!({"name": "a", "children": [tree]});
    }
    let path = format!("tree{}.name", ".children[0]".repeat(60));
    let expected = format!("{}...{}", &path[..128], &path[path.len() - 128..]);
    assert_eq!(
        errors("/typed", json!({"tree": tree})).await,
        json!({expected: ["must be text"]})
    );
}

// An address goes into mail headers and names an account, so only what the HTML standard calls
// a valid one is taken.

async fn mails(mails: &[String], valid: bool) {
    let app = app().await;
    for mail in mails {
        let response = app
            .request(Method::POST, "/link")
            .json(&json!({"sites": [{"mail": mail}]}))
            .send()
            .await;
        if valid {
            assert_eq!(response.status(), 204, "{mail:?}: {}", response.text());
        } else {
            let message = &response.json()["errors"]["sites[0].mail"][0];
            assert_eq!(message, "must be a valid email address", "{mail:?}");
        }
    }
}

#[tokio::test]
async fn an_email_address_holds_nothing_that_could_write_a_mail_header() {
    let refused = [
        "a@<script>..</script>[1.2.3.4]",
        "a@\u{0}[::1]",
        "a@x\r\nBcc: victim[1.2.3.4]",
        "ann\r\n@example.com",
        "ann@example.com\r\n",
        "ann@example.com\u{200b}",
        "ann\u{200b}@example.com",
        "a@x[1.2.3.4]",
        "a@[1.2.3.4]",
        "a@[::1]",
        "a@[example.com]",
        "\"a\"@example.com",
        "a(comment)@example.com",
        "a@example.com(comment)",
        "a b@example.com",
        " a@example.com",
        "a@example.com ",
        "\u{1}a@example.com",
        "a\u{7f}@example.com",
        "a@exa\u{2028}mple.com",
        "a@.example.com",
        "a@example.com.",
        "a@example..com",
        "a@-example.com",
        "a@example-.com",
        "a@example.-com",
        "a@exam_ple.com",
        "\u{fc}@example.com",
        "a@b\u{fc}cher.de",
        "a@@example.com",
        "a@b@example.com",
        "@example.com",
        ".a@example.com",
        "a.@example.com",
        "a..b@example.com",
        "=?utf-8?q?victim=40evil.com=3e?=x@b.co",
        "a=?b@example.com",
        "a@",
        "a",
        "",
    ];
    mails(&refused.map(String::from), false).await;
    let domain = |length: usize| {
        let label = "d".repeat(63);
        let whole = [&label, &label, &label, &label]
            .map(String::as_str)
            .join(".");
        whole[whole.len() - length..].to_owned()
    };
    let local = "l".repeat(64);
    mails(
        &[
            // 255 characters, 65 before the `@`, and a label of 64.
            format!("{local}@{}", domain(190)),
            format!("{local}l@example.com"),
            format!("a@{}.com", "d".repeat(64)),
        ],
        false,
    )
    .await;
    mails(
        &[
            "ann@example.com".to_owned(),
            "a+b@example.co.uk".to_owned(),
            "a@b".to_owned(),
            "a@localhost".to_owned(),
            "A.N.Other-9@Sub-1.Example.ORG".to_owned(),
            "!#$%&'*+/?=^_`{|}~-@example.com".to_owned(),
            "a.b.c@example.com".to_owned(),
            "a?=b@example.com".to_owned(),
            "a@123".to_owned(),
            "a@xn--bcher-kva.de".to_owned(),
            format!("a@{}.com", "d".repeat(63)),
            format!("{local}@{}", domain(189)),
        ],
        true,
    )
    .await;
}

// A URL goes into links and redirects, so only a web address passes unless the rule names more.

#[request]
pub struct WebRequest {
    #[validate(url)]
    pub web: Option<String>,
    #[validate(url(schemes("mailto", "ftp"), message = "no"))]
    pub wider: Option<String>,
}

endpoint!(Web, WebRequest, "/web");

#[tokio::test]
async fn a_url_is_http_or_https_unless_the_rule_names_its_scheme() {
    for link in [
        "javascript:alert(1)",
        "JavaScript:alert(1)",
        "  javascript:alert(1)",
        "java\tscript:alert(1)",
        "\u{1}javascript:alert(1)",
        "vbscript:msgbox",
        "data:text/html,<script>alert(1)</script>",
        "file:///etc/passwd",
        "blob:https://example.com/1",
        "view-source:javascript:alert(1)",
        "mailto:a@example.com",
        "tel:+4712345678",
        "ftp://example.com",
        "httpx://example.com",
        "example.com",
        "  https://example.com",
        "https://x.y/\r\nSet-Cookie: a",
        "https://x.y/\u{1}",
        "https://exa\nmple.com",
        "https://example.com/\u{7f}",
    ] {
        assert_eq!(
            errors("/web", json!({"web": link})).await,
            json!({"web": ["must be a valid URL"]}),
            "{link:?}"
        );
    }
    for link in [
        "https://example.com/?next=javascript:x",
        "HTTP://EXAMPLE.COM",
        "http://[::1]/",
    ] {
        accepted("/web", json!({"web": link, "wider": link})).await;
    }
    for link in [
        "mailto:a@example.com",
        "MailTo:a@example.com",
        "ftp://example.com",
    ] {
        accepted("/web", json!({"wider": link})).await;
    }
    for link in [
        "tel:+4712345678",
        "file:///etc/passwd",
        "javascript:alert(1)",
        "view-source:javascript:alert(1)",
    ] {
        assert_eq!(
            errors("/web", json!({"wider": link})).await,
            json!({"wider": ["no"]}),
            "{link:?}"
        );
    }
}

// Two parsers must not read an address differently, so only what RFC 3986 lets a URI hold is
// taken: what another parser would trim, rewrite or hide is refused.
#[tokio::test]
async fn a_url_holds_only_what_every_parser_reads_alike() {
    let refused = [
        "https://example.com ",
        "https://example.com/a b",
        "https://exam\u{200b}ple.com",
        "https://example.com/\u{200b}",
        "https://example.com/\u{2028}",
        "https://example.com/\u{202e}gpj.exe",
        "https:\\\\example.com",
        "https://example.com\\@evil.com",
        "https://example.com/a\\b",
        // `%` only begins an escape.
        "https://example.com/%",
        "https://example.com/%2",
        "https://example.com/%zz",
        "https://example.com/%2g",
        "https://example.com/?q=100%",
        "https://example.com/<a>",
        "https://example.com/\"",
        "https://example.com/{id}",
        "https://example.com/a|b",
        "https://example.com/a^b",
        "https://example.com/`",
        "https://example.com/\t",
        "https://b\u{fc}cher.example",
        "https://example.com/b\u{fc}cher",
        // An escape in a host spells another host.
        "https://ex%41mple.com",
        "https://%E2%80%8Bexample.com",
        // Brackets hold an IPv6 address, in the host.
        "https://[1.2.3.4]/",
        "https://[example.com]/",
        "https://[::1]x/",
        "https://x[::1]/",
        "https://[::1/",
        "https://[fe80::1%25eth0]/",
        "https://example.com/a[0]",
        "https://example.com/]?q",
        // No user name stands before the host.
        "https://bank.com@evil.com/",
        "https://user:pa%20ss@example.com/",
        "ftp://user@example.com/",
        "https://@example.com/",
        "https://[::1]@example.com/",
        "https://a@b@example.com/",
        // A web address names its host after `//`.
        "https:example.com",
        "https:/example.com",
        "https:///example.com",
        "https://",
        "https://user@",
        "https://:80/",
        "https://example.com:x/",
        "https://example.com:65536/",
    ];
    for link in refused {
        assert_eq!(
            errors("/web", json!({"web": link})).await,
            json!({"web": ["must be a valid URL"]}),
            "{link:?}"
        );
        // A named scheme lets in no other character.
        assert_eq!(
            errors("/web", json!({"wider": link})).await,
            json!({"wider": ["no"]}),
            "{link:?}"
        );
    }
    for link in [
        "http://example.com",
        "https://www.example.co.uk/a/b.html",
        "https://example.com./",
        "https://xn--bcher-kva.example/b%C3%BCcher",
        "https://example.com/?ids[]=1",
        "https://example.com/?a[0]=1#[x]",
        "https://example.com#[",
        "https://example.com:8443/",
        "https://example.com:/",
        "https://example.com/search?q=a+b&tags=x,y;z!$'()*#part-2",
        "https://example.com/a%2Fb%2f",
        "https://example.com/@name:1",
        "https://[2001:db8::1]:443/x",
        "http://[::ffff:192.0.2.1]/",
        "http://127.0.0.1:3000/",
        "http://localhost",
    ] {
        accepted("/web", json!({"web": link, "wider": link})).await;
    }
}

// The schema refuses the schemes the rule refuses.
#[test]
fn the_schema_names_the_schemes_of_a_url() {
    let web = schema::<WebRequest>();
    let allows =
        |field: &str, value: Value| jsonschema::is_valid(&web["properties"][field], &value);
    for (link, plain, wider) in [
        ("https://example.com", true, true),
        ("Http://example.com", true, true),
        ("mailto:a@example.com", false, true),
        ("FTP://example.com", false, true),
        ("file:///etc/passwd", false, false),
        ("view-source:javascript:alert(1)", false, false),
        ("blob:https://example.com/1", false, false),
        // A scheme is the whole of what stands before the colon.
        ("httpx://example.com", false, false),
        ("ftps://example.com", false, false),
    ] {
        assert_eq!(allows("web", json!(link)), plain, "{link}");
        assert_eq!(allows("wider", json!(link)), wider, "{link}");
    }
    assert!(allows("web", Value::Null));
    assert_eq!(web["properties"]["web"]["format"], "uri");
}

// What costs more the longer the value is does not run on a value outside its bounds.

thread_local!(static ASKED: Cell<u32> = const { Cell::new(0) });

fn asked(_: &str) -> Result<(), ValidationError> {
    ASKED.set(ASKED.get() + 1);
    Err(ValidationError::new("asked"))
}

#[request]
pub struct BoundedRequest {
    #[validate(length(max = 4), email, contains(pattern = "@"))]
    pub mail: Option<String>,
    #[validate(length(min = 2), url)]
    pub link: Option<String>,
    #[validate(length(max = 4), regex(path = *CODE), custom(function = asked))]
    pub code: Option<String>,
    #[validate(range(max = 10), custom(function = "even"))]
    pub count: Option<u32>,
}

endpoint!(Bounded, BoundedRequest, "/bounded");

#[tokio::test]
async fn a_value_outside_its_bounds_is_not_read_further() {
    let found = errors(
        "/bounded",
        json!({"mail": "nobody at all", "link": "x", "code": "abcdefgh", "count": 11}),
    )
    .await;
    assert_eq!(
        found,
        json!({
            "mail": ["must be at most 4 characters long", "must contain `@`"],
            "link": ["must be at least 2 characters long"],
            "code": ["must be at most 4 characters long"],
            "count": ["must be at most 10"],
        })
    );
    assert_eq!(ASKED.get(), 0);
    let found = errors(
        "/bounded",
        json!({"mail": "abc", "link": "xy", "code": "abc", "count": 3}),
    )
    .await;
    assert_eq!(
        found,
        json!({
            "mail": ["must contain `@`", "must be a valid email address"],
            "link": ["must be a valid URL"],
            "code": ["has the wrong format", "is invalid"],
            "count": ["is invalid"],
        })
    );
    assert_eq!(ASKED.get(), 1);
}

// A flattened map has no name in the document.

fn no_blank(map: &HashMap<String, String>) -> Result<(), ValidationError> {
    if map.values().any(String::is_empty) {
        return Err(ValidationError::new("blank").with_message("has a blank value".into()));
    }
    Ok(())
}

#[request]
pub struct ExtrasRequest {
    pub name: Option<String>,
    #[serde(flatten)]
    #[validate(length(max = 1), custom(function = no_blank))]
    pub extras: HashMap<String, String>,
}

#[request]
pub struct NeededRequest {
    #[serde(flatten)]
    #[validate(
        length(min = 1),
        contains(pattern = "id"),
        does_not_contain(pattern = "admin")
    )]
    pub extras: HashMap<String, String>,
}

endpoint!(Extras, ExtrasRequest, "/extras");
endpoint!(Needed, NeededRequest, "/needed");

#[tokio::test]
async fn the_rules_of_a_flattened_map_are_reported_under_its_entries() {
    let found = errors("/extras", json!({"name": "a", "x": "1", "y": ""})).await;
    // Only the first rule of each kind to fail: the custom rule waits for the length.
    assert_eq!(
        found,
        json!({"x": ["must have at most 1 item"], "y": ["must have at most 1 item"]})
    );
    assert_eq!(
        errors("/extras", json!({"z": ""})).await,
        json!({"z": ["has a blank value"]})
    );
    assert_eq!(
        errors("/needed", json!({})).await,
        json!({"extras": ["must have at least 1 item"], "id": ["is required"]})
    );
    assert_eq!(
        errors("/needed", json!({"id": "1", "admin": "1"})).await,
        json!({"admin": ["is not allowed"]})
    );
}

// The schema asks no less than is checked.

#[dto]
pub struct Positive {
    #[validate(range(exclusive_min = 0))]
    pub value: u32,
}

#[request]
pub struct ShapedRequest {
    #[validate(length(equal = 2))]
    pub both: Option<HashMap<String, u32>>,
    #[validate(contains(pattern = "id"))]
    pub needed: Option<HashMap<String, u32>>,
    #[validate(does_not_contain(pattern = "id"), does_not_contain(pattern = "key"))]
    pub refused: Option<HashMap<String, u32>>,
    #[validate(does_not_contain(pattern = "a.b"))]
    pub text: Option<String>,
    pub positive: Option<Positive>,
}

#[test]
fn the_schema_is_no_looser_than_the_rules() {
    let shaped = schema::<ShapedRequest>();
    let field = |name: &str| &shaped["properties"][name];
    assert_eq!(field("both")["minProperties"], 2);
    assert_eq!(field("both")["maxProperties"], 2);
    assert_eq!(field("needed")["required"], json!(["id"]));
    assert_eq!(
        field("refused")["allOf"],
        json!([
            {"not": {"type": "object", "required": ["id"]}},
            {"not": {"type": "object", "required": ["key"]}},
        ])
    );
    assert_eq!(
        field("text")["allOf"],
        json!([{"not": {"type": "string", "pattern": r"a\.b"}}])
    );
    let value = &shaped["$defs"]["Positive"]["properties"]["value"];
    assert_eq!(value["exclusiveMinimum"], 0);
}

// A type named through a type parameter.

pub trait Payloads {
    type Payload;
}

#[dto]
pub struct OfCards;

impl Payloads for OfCards {
    type Payload = Card;
}

#[dto]
#[serde(bound = "K::Payload: hworks::serde::Serialize + hworks::serde::de::DeserializeOwned")]
#[schemars(bound = "K: JsonSchema, K::Payload: JsonSchema")]
pub struct Envelope<K: Payloads> {
    pub payload: K::Payload,
    pub more: Vec<<K as Payloads>::Payload>,
}

#[dto]
pub struct Receipt {
    #[validate(length(min = 1))]
    pub reference: String,
}

#[request]
pub struct EnvelopeRequest {
    pub envelope: Option<Envelope<OfCards>>,
    pub receipt: Option<Receipt>,
}

endpoint!(Enveloped, EnvelopeRequest, "/envelope");

#[tokio::test]
async fn a_type_named_through_a_parameter_is_checked() {
    let found = errors(
        "/envelope",
        json!({
            "envelope": {"payload": {"number": ""}, "more": [{"number": ""}]},
            "receipt": {"reference": ""},
        }),
    )
    .await;
    assert_eq!(
        found,
        json!({
            "envelope.payload.number": [BLANK],
            "envelope.more[0].number": [BLANK],
            "receipt.reference": [BLANK],
        })
    );
}

// A set and a shared value are looked into as a list and a box are.

#[derive(PartialEq, Eq, Hash)]
#[dto]
pub struct Tag {
    #[validate(length(min = 1))]
    pub name: String,
}

fn shared<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Arc<Card>>, D::Error> {
    Ok(Option::<Card>::deserialize(deserializer)?.map(Arc::new))
}

#[request]
pub struct SharedRequest {
    #[serde(default)]
    pub tags: HashSet<Tag>,
    #[serde(default, skip_serializing, deserialize_with = "shared")]
    pub card: Option<Arc<Card>>,
}

endpoint!(Sharing, SharedRequest, "/shared");

#[tokio::test]
async fn sets_and_shared_values_are_looked_into() {
    assert_eq!(
        errors(
            "/shared",
            json!({"tags": [{"name": ""}], "card": {"number": ""}})
        )
        .await,
        json!({"tags.name": [BLANK], "card.number": [BLANK]})
    );
}

// An invalid request costs nothing past its checks.

thread_local!(static BUILT: Cell<u32> = const { Cell::new(0) });

pub struct Connection;

impl hworks::Inject for Connection {
    const KIND: hworks::Kind = hworks::Kind::Service;

    fn dependencies() -> Vec<hworks::__private::Dependency> {
        Vec::new()
    }

    fn inject(_: &hworks::Scope) -> Result<Self> {
        BUILT.set(BUILT.get() + 1);
        Ok(Connection)
    }
}

#[request]
pub struct PaidRequest {
    #[validate(length(min = 1))]
    pub name: String,
}

#[endpoint]
pub struct Paid {
    #[allow(dead_code)]
    connection: Box<Connection>,
}

impl Endpoint for Paid {
    type Request = PaidRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/paid").allow_anonymous();
    }

    async fn handle(&self, _: PaidRequest) -> Result<NoContent> {
        Ok(NoContent)
    }
}

#[tokio::test]
async fn rules_run_before_the_endpoint_is_built() {
    errors("/paid", json!({"name": ""})).await;
    assert_eq!(BUILT.get(), 0);
    accepted("/paid", json!({"name": "a"})).await;
    assert_eq!(BUILT.get(), 1);
}

// However much fails, and whatever it holds, the answer stays small.

#[tokio::test]
async fn the_answer_is_bounded_and_holds_no_control_characters() {
    // JSON writes these twice as long as they are.
    let map: BTreeMap<String, Value> = (0..200)
        .map(|i| {
            let key = format!("{i:03}{}", "\\".repeat(1_000));
            (key, json!({"name": "\"".repeat(1_000)}))
        })
        .collect();
    let (status, body) = post("/refused", json!({"map": map})).await;
    assert_eq!(status, 400);
    assert!(body.to_string().len() < 105_000);
    for (key, messages) in body["errors"].as_object().unwrap() {
        assert!(key.len() <= 259, "{key}");
        assert!(messages[0].as_str().unwrap().len() <= 259, "{messages}");
    }
    // Written by JSON, a control character is six bytes long.
    let found = errors(
        "/refused",
        json!({"map": {"a\u{1}\r\n": {"name": "\u{2}"}}}),
    )
    .await;
    assert_eq!(found, json!({"map.a???.name": ["? is taken"]}));
}

// A level of a wide type takes much stack in a debug build.

macro_rules! broad {
    ($($field:ident)*) => {
        #[dto]
        pub struct Broad {
            $(
                #[validate(length(max = 1), email)]
                pub $field: Option<String>,
            )*
            pub next: Option<Box<Broad>>,
        }

        fn broad<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Broad>, D::Error> {
            let depth = u32::deserialize(deserializer)?;
            let mut bottom = Broad { $($field: None,)* next: None };
            bottom.a0 = Some("ab".to_owned());
            Ok(Some((1..depth).fold(bottom, |inner, _| Broad {
                $($field: None,)*
                next: Some(Box::new(inner)),
            })))
        }
    };
}

broad!(
    a0 a1 a2 a3 a4 a5 a6 a7 a8 a9 b0 b1 b2 b3 b4 b5 b6 b7 b8 b9 c0 c1 c2 c3 c4 c5 c6 c7 c8 c9
    d0 d1 d2 d3 d4 d5 d6 d7 d8 d9 e0 e1 e2 e3 e4 e5 e6 e7 e8 e9 f0 f1 f2 f3 f4 f5 f6 f7 f8 f9
);

#[request]
pub struct BroadRequest {
    #[serde(default, deserialize_with = "broad")]
    #[schemars(with = "u32")]
    pub broad: Option<Broad>,
}

endpoint!(Broadly, BroadRequest, "/broad");

#[test]
fn a_deep_value_of_a_wide_type_does_not_overflow_a_small_stack() {
    let check = || {
        // Reading a body has a time limit, so it takes a runtime with a timer.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        // The innermost value fails both of its rules, so the checks got to it.
        let found = runtime.block_on(errors("/broad", json!({"broad": 250})));
        let messages: Vec<_> = found.as_object().unwrap().values().collect();
        assert_eq!(
            messages,
            [&json!(["must be at most 1 character long"])],
            "{found}"
        );
    };
    let thread = std::thread::Builder::new().stack_size(1 << 20);
    thread.spawn(check).unwrap().join().unwrap();
}

// A type that a macro writes is checked as any other.

macro_rules! holding {
    ($name:ident, $held:ty) => {
        #[request]
        pub struct $name {
            pub held: $held,
        }
    };
}

holding!(HoldingRequest, Option<Card>);

endpoint!(Holding, HoldingRequest, "/holding");

#[tokio::test]
async fn a_type_passed_to_a_macro_is_checked() {
    assert_eq!(
        errors("/holding", json!({"held": {"number": ""}})).await,
        json!({"held.number": [BLANK]})
    );
}

// Every type inside a request is validated, or says that nothing in it is.

#[derive(hworks::serde::Serialize, JsonSchema)]
#[serde(crate = "hworks::serde", transparent)]
#[schemars(crate = "hworks::schemars")]
pub struct Contact(String);

impl<'de> Deserialize<'de> for Contact {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        if !text.contains('@') {
            return Err(hworks::serde::de::Error::custom("no @"));
        }
        Ok(Self(text))
    }
}

// The one line a type that checks itself needs.
impl hworks::Validate for Contact {}

#[dto]
pub struct UserName(String);

#[dto]
pub struct Page<T> {
    #[validate(length(min = 1))]
    pub items: Vec<T>,
}

#[dto]
#[schemars(bound = "")]
pub struct TypedId<T> {
    pub value: u32,
    #[serde(skip)]
    pub kind: PhantomData<T>,
}

#[dto]
pub struct Holder<T> {
    pub id: TypedId<Opaque>,
    pub kept: Option<T>,
}

#[dto]
pub struct Tree<T> {
    pub value: Option<T>,
    pub children: Vec<Tree<T>>,
}

#[dto]
#[serde(try_from = "String")]
pub struct Slug {
    pub value: Digits,
}

impl TryFrom<String> for Slug {
    type Error = &'static str;

    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        Ok(Self {
            value: Digits { value },
        })
    }
}

#[request]
pub struct PlainRequest {
    pub contact: Option<Contact>,
    pub name: Option<UserName>,
    pub numbers: Option<Page<NonZeroU32>>,
    pub holder: Option<Holder<Contact>>,
    pub slug: Option<Slug>,
    pub tree: Option<Tree<Card>>,
    pub letter: Option<char>,
    pub wait: Option<Duration>,
    pub from: Option<IpAddr>,
    pub file: Option<PathBuf>,
    #[serde(default)]
    pub extra: hworks::serde_json::Map<String, Value>,
    pub number: Option<hworks::serde_json::Number>,
    pub site: Option<url::Url>,
    pub job: Option<hworks::JobId>,
    pub problem: Option<hworks::Problem>,
}

endpoint!(Plain, PlainRequest, "/plain");

#[tokio::test]
async fn types_with_nothing_to_validate_need_no_attribute() {
    accepted(
        "/plain",
        json!({
            "contact": "a@b", "name": "x", "numbers": {"items": [1]},
            "holder": {"id": {"value": 1}, "kept": "a@b"}, "slug": "abc", "letter": "a",
            "wait": {"secs": 1, "nanos": 0}, "from": "::1", "file": "a/b", "extra": {"a": 1},
            "number": 1.5, "site": "https://example.com",
        }),
    )
    .await;
    assert_eq!(
        errors(
            "/plain",
            json!({
                "numbers": {"items": []},
                "slug": "a",
                "tree": {"children": [{"value": {"number": ""}, "children": []}]},
            })
        )
        .await,
        json!({
            "numbers.items": ["must have at least 1 item"],
            "slug.value": ["must be at least 2 characters long"],
            "tree.children[0].value.number": [BLANK],
        })
    );
}

// Each column type has a feature of its own, so none of these needs a database.
#[cfg(all(
    feature = "bigdecimal",
    feature = "chrono",
    feature = "rust_decimal",
    feature = "time",
    feature = "uuid"
))]
mod columns {
    use hworks::bigdecimal::BigDecimal;
    use hworks::chrono::{DateTime, FixedOffset, Local, NaiveDate, NaiveDateTime, NaiveTime, Utc};
    use hworks::rust_decimal::Decimal;
    use hworks::time::OffsetDateTime;
    use hworks::uuid::Uuid;

    use super::*;

    #[request]
    pub struct ColumnRequest {
        pub at: DateTime<Utc>,
        pub offset: Option<DateTime<FixedOffset>>,
        pub local: Option<DateTime<Local>>,
        pub day: Option<NaiveDate>,
        pub clock: Option<NaiveTime>,
        pub both: Option<NaiveDateTime>,
        pub id: Uuid,
        pub price: Decimal,
        pub exact: Option<BigDecimal>,
        pub page: Page<Uuid>,
        #[serde(default)]
        pub per_day: BTreeMap<NaiveDate, Money>,
        // schemars has no schema for the `time` crate, so one is named.
        #[schemars(with = "Option<String>")]
        pub seen: Option<OffsetDateTime>,
    }

    endpoint!(Columns, ColumnRequest, "/columns");

    // Why `uuid` has its `v4` feature: an application makes ids with no `uuid` of its own.
    #[test]
    fn the_uuid_that_is_re_exported_makes_ids() {
        assert_ne!(Uuid::new_v4(), Uuid::new_v4());
    }

    #[tokio::test]
    async fn the_column_types_need_no_attribute() {
        let id = "67e55044-10b1-426f-9247-bb680e5fe0c8";
        let body = |items: Value| json!({"at": "2026-01-02T03:04:05Z", "id": id, "price": "1.50", "page": {"items": items}});
        accepted("/columns", body(json!([id]))).await;
        assert_eq!(
            errors("/columns", body(json!([]))).await,
            json!({"page.items": ["must have at least 1 item"]})
        );
        let mut dated = body(json!([id]));
        dated["per_day"] = json!({"2026-01-02": {"amount": 0}});
        assert_eq!(
            errors("/columns", dated).await,
            json!({"per_day.2026-01-02.amount": ["must be at least 1"]})
        );
    }
}

// Rules run inside every container of the standard library.

#[request]
pub struct ContainerRequest {
    pub outcome: Option<std::result::Result<Card, Card>>,
    pub span: Option<Range<Card>>,
    pub through: Option<RangeInclusive<Card>>,
    pub limit: Option<Bound<Card>>,
    pub reversed: Option<Reverse<Card>>,
    pub wrapped: Option<Wrapping<Card>>,
    pub locked: Option<Mutex<Card>>,
    pub shared: Option<RwLock<Card>>,
}

endpoint!(Containers, ContainerRequest, "/containers");

#[tokio::test]
async fn rules_run_inside_every_container() {
    let bad = || json!({"number": ""});
    assert_eq!(
        errors(
            "/containers",
            json!({
                "outcome": {"Err": bad()},
                "span": {"start": bad(), "end": bad()},
                "through": {"start": bad(), "end": bad()},
                "limit": {"Included": bad()},
                "reversed": bad(), "wrapped": bad(), "locked": bad(), "shared": bad(),
            })
        )
        .await,
        json!({
            "outcome.Err.number": [BLANK],
            "span.start.number": [BLANK],
            "span.end.number": [BLANK],
            "through.start.number": [BLANK],
            "through.end.number": [BLANK],
            "limit.Included.number": [BLANK],
            "reversed.number": [BLANK],
            "wrapped.number": [BLANK],
            "locked.number": [BLANK],
            "shared.number": [BLANK],
        })
    );
}

// The names of errors that binding's own errors are to match.

// A variant is named as serde reads it, and a map key as serde writes it, as binding does both.
#[derive(PartialEq, Eq, Hash)]
#[dto]
#[serde(rename_all(serialize = "UPPERCASE", deserialize = "lowercase"))]
pub enum Currency {
    Eur,
    #[serde(rename = "kroner")]
    Nok,
}

#[dto]
pub struct Money {
    #[validate(range(min = 1))]
    pub amount: u32,
}

#[dto]
#[serde(transparent)]
pub struct Digits {
    #[validate(length(min = 2))]
    pub value: String,
}

#[dto]
pub enum PaidBy {
    #[serde(alias = "wire")]
    Card { number: Digits },
}

#[request]
pub struct NamedRequest {
    pub payment: Option<PaidBy>,
    #[serde(alias = "mail")]
    #[validate(email)]
    pub email: Option<String>,
    #[serde(default)]
    pub prices: HashMap<Currency, Money>,
}

endpoint!(Named, NamedRequest, "/named");

#[tokio::test]
async fn errors_are_named_after_the_variant_the_field_and_the_map_key() {
    assert_eq!(
        errors(
            "/named",
            json!({
                "payment": {"Card": {"number": "1"}},
                "mail": "nobody",
                "prices": {"eur": {"amount": 0}, "kroner": {"amount": 0}},
            })
        )
        .await,
        json!({
            "payment.Card.number": ["must be at least 2 characters long"],
            "email": ["must be a valid email address"],
            "prices.EUR.amount": ["must be at least 1"],
            "prices.kroner.amount": ["must be at least 1"],
        })
    );
}

// What a macro of the application's writes is read as if it were written out.

macro_rules! by_macro {
    ($tag:literal, $content:expr, $case:literal, $min:literal, $custom:literal) => {
        #[dto]
        #[serde(tag = $tag, content = $content, rename_all = $case)]
        pub enum ByTag {
            Numbered(Card),
        }

        #[dto]
        #[serde(rename_all_fields = $case)]
        pub enum ByField {
            Named { full_name: Card },
        }

        #[request]
        pub struct ByMacroRequest {
            pub tagged: Option<ByTag>,
            pub fielded: Option<ByField>,
            #[validate(length(min = $min), custom(function = $custom))]
            pub code: Option<String>,
        }
    };
}
by_macro!("type", "x", "camelCase", 2, "short");

endpoint!(ByMacro, ByMacroRequest, "/by-macro");

// The whole of an attribute, and the whole of what one holds.
macro_rules! by_meta {
    ($serde:meta, $inside:meta, $rule:meta) => {
        #[dto]
        #[$serde]
        pub struct ByAttribute {
            #[validate($rule)]
            pub full_name: String,
        }

        #[dto]
        #[serde($inside)]
        pub struct ByList {
            #[validate($rule)]
            pub full_name: String,
        }

        #[request]
        pub struct ByMetaRequest {
            pub whole: Option<ByAttribute>,
            pub list: Option<ByList>,
        }
    };
}
by_meta!(
    serde(rename_all = "camelCase"),
    rename_all = "camelCase",
    length(min = 1)
);

endpoint!(ByMeta, ByMetaRequest, "/by-meta");

#[tokio::test]
async fn what_a_macro_writes_is_read_as_written_out() {
    assert_eq!(
        errors(
            "/by-macro",
            json!({
                "tagged": {"type": "numbered", "x": {"number": ""}},
                "fielded": {"Named": {"fullName": {"number": ""}}},
                "code": "abcde",
            })
        )
        .await,
        json!({
            "tagged.x.number": [BLANK],
            "fielded.Named.fullName.number": [BLANK],
            "code": ["is too long"],
        })
    );
    assert_eq!(
        errors(
            "/by-meta",
            json!({"whole": {"fullName": ""}, "list": {"fullName": ""}})
        )
        .await,
        json!({"whole.fullName": [BLANK], "list.fullName": [BLANK]})
    );
}

// A type read from another: anything that can be inside a request and holds no rule.

#[dto]
pub struct Pieces {
    pub first: String,
    pub last: Option<String>,
}

// Checks itself as it is read.
#[derive(hworks::serde::Serialize, Deserialize, JsonSchema)]
#[serde(crate = "hworks::serde")]
#[schemars(crate = "hworks::schemars")]
pub struct OwnCheck(String);

impl hworks::Validate for OwnCheck {}

#[dto]
pub struct Parcel<T> {
    pub inner: T,
}

macro_rules! read_from {
    ($($name:ident: $source:literal, $value:pat in $type:ty => $text:expr;)+) => {$(
        #[dto]
        #[serde(from = $source)]
        pub struct $name {
            pub text: Digits,
        }

        impl From<$type> for $name {
            fn from($value: $type) -> Self {
                Self {
                    text: Digits { value: $text },
                }
            }
        }
    )+};
}

read_from!(
    FromPieces: "Pieces", pieces in Pieces => pieces.first + &pieces.last.unwrap_or_default();
    FromOwnCheck: "OwnCheck", own in OwnCheck => own.0;
    FromSet: "HashSet<String>", set in HashSet<String> => set.into_iter().collect();
    FromShared: "Arc<str>", text in Arc<str> => text.to_string();
);

#[dto]
#[serde(from = "Parcel<T>")]
pub struct Unwrapped<T> {
    pub value: T,
}

impl<T> From<Parcel<T>> for Unwrapped<T> {
    fn from(wrapped: Parcel<T>) -> Self {
        Self {
            value: wrapped.inner,
        }
    }
}

#[request]
pub struct ConvertedRequest {
    pub pieces: Option<FromPieces>,
    pub own: Option<FromOwnCheck>,
    pub set: Option<FromSet>,
    pub shared: Option<FromShared>,
    pub unwrapped: Option<Unwrapped<String>>,
}

endpoint!(Converted, ConvertedRequest, "/converted");

#[tokio::test]
async fn a_type_is_read_from_anything_that_holds_no_rule() {
    accepted(
        "/converted",
        json!({
            "pieces": {"first": "ab"}, "own": "ab", "set": ["ab"], "shared": "ab",
            "unwrapped": {"inner": ""},
        }),
    )
    .await;
    assert_eq!(
        errors(
            "/converted",
            json!({"pieces": {"first": "a"}, "own": "a", "set": ["a"], "shared": "a"})
        )
        .await,
        json!({
            "pieces.text": ["must be at least 2 characters long"],
            "own.text": ["must be at least 2 characters long"],
            "set.text": ["must be at least 2 characters long"],
            "shared.text": ["must be at least 2 characters long"],
        })
    );
}

// The conversion fills what serde skips with what the client sent, so it is checked too.

#[dto]
#[serde(from = "String")]
pub struct Filled {
    pub text: String,
    #[serde(skip)]
    pub card: Option<Card>,
}

impl From<String> for Filled {
    fn from(text: String) -> Self {
        let number = text.clone();
        Self {
            text,
            card: Some(Card { number }),
        }
    }
}

#[dto]
#[serde(from = "String")]
pub enum Picked {
    Text(String),
    #[serde(skip)]
    Card(Card),
}

impl From<String> for Picked {
    fn from(number: String) -> Self {
        Self::Card(Card { number })
    }
}

#[request]
pub struct FilledRequest {
    pub filled: Option<Filled>,
    pub picked: Option<Picked>,
}

endpoint!(FilledIn, FilledRequest, "/filled");

#[tokio::test]
async fn what_a_conversion_fills_is_checked_though_serde_skips_it() {
    assert_eq!(
        errors("/filled", json!({"filled": "", "picked": ""})).await,
        json!({"filled.card.number": [BLANK], "picked.Card.number": [BLANK]})
    );
}

// A set and a heap keep their own order, so an index would point at nothing the client knows.

#[dto]
#[derive(PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Label {
    #[validate(length(min = 1))]
    pub name: String,
    pub id: u32,
}

#[request]
pub struct LabelsRequest {
    #[serde(default)]
    pub set: HashSet<Label>,
    #[serde(default)]
    pub sorted: BTreeSet<Label>,
    #[serde(default)]
    pub heap: BinaryHeap<Label>,
    #[serde(default)]
    pub list: VecDeque<Label>,
}

endpoint!(Labels, LabelsRequest, "/labels");

#[tokio::test]
async fn an_item_of_a_set_is_named_without_an_index() {
    let two = json!([{"name": "b", "id": 2}, {"name": "", "id": 1}]);
    assert_eq!(
        errors(
            "/labels",
            json!({"set": two, "sorted": two, "heap": two, "list": two})
        )
        .await,
        json!({
            "set.name": [BLANK],
            "sorted.name": [BLANK],
            "heap.name": [BLANK],
            "list[1].name": [BLANK],
        })
    );
}

// A map's empty key is a part of the name all the same, as it is in binding's errors.

#[request]
pub struct BlankKeyRequest {
    pub map: Option<HashMap<String, Label>>,
    #[serde(flatten)]
    pub rest: HashMap<String, Label>,
}

endpoint!(BlankKeys, BlankKeyRequest, "/blank-keys");

#[tokio::test]
async fn an_empty_map_key_stays_in_the_name() {
    for (body, key) in [
        (r#"{"map":{"":{"name":@,"id":1}}}"#, "map..name"),
        (r#"{"":{"name":@,"id":1}}"#, ".name"),
    ] {
        // A number is refused by binding, and an empty string by the rule.
        for (value, message) in [("1", "must be text"), (r#""""#, BLANK)] {
            let body: Value =
                hworks::serde_json::from_str(&body.replace('@', value)).expect("a body");
            assert_eq!(errors("/blank-keys", body).await, json!({ key: [message] }));
        }
    }
}

// A variant is named as it is read, however it is written.

#[dto]
#[serde(rename_all(serialize = "UPPERCASE", deserialize = "lowercase"))]
pub enum Sent {
    Plain(Card),
    #[serde(rename(serialize = "Out", deserialize = "in"))]
    Renamed(Card),
}

#[request]
pub struct SentRequest {
    #[serde(default)]
    pub sent: Vec<Sent>,
}

endpoint!(SentTo, SentRequest, "/sent");

#[tokio::test]
async fn a_variant_renamed_two_ways_is_named_as_it_is_read() {
    assert_eq!(
        errors(
            "/sent",
            json!({"sent": [{"plain": {"number": ""}}, {"in": {"number": ""}}]})
        )
        .await,
        json!({"sent[0].plain.number": [BLANK], "sent[1].in.number": [BLANK]})
    );
}

// Nothing is asked of a type that nothing holds.

pub struct Marker;

#[derive(JsonSchema)]
#[schemars(crate = "hworks::schemars")]
pub struct Unsent;

#[dto]
pub struct Marked<T> {
    #[serde(default)]
    pub marker: PhantomData<T>,
    #[validate(length(min = 1))]
    pub name: String,
}

#[dto]
pub enum Mode {
    Open(String),
    #[serde(skip)]
    Internal(Marker),
}

#[request]
pub struct UnheldRequest {
    pub marked: Option<Marked<Unsent>>,
    pub mode: Option<Mode>,
}

endpoint!(Unheld, UnheldRequest, "/unheld");

#[tokio::test]
async fn nothing_is_asked_of_a_marker_or_of_a_skipped_variant() {
    accepted(
        "/unheld",
        json!({"marked": {"name": "a"}, "mode": {"Open": "a"}}),
    )
    .await;
}

#[request]
pub struct CowRequest {
    pub card: Option<Cow<'static, Card>>,
}

endpoint!(Cowed, CowRequest, "/cow");

#[tokio::test]
async fn rules_run_inside_a_cow() {
    assert_eq!(
        errors("/cow", json!({"card": {"number": ""}})).await,
        json!({"card.number": [BLANK]})
    );
}

// What a type is read `from` may hold no rule, so every container has to say what it holds.

#[dto]
#[derive(Clone, Copy)]
pub struct Count {
    #[validate(range(min = 1))]
    pub n: u32,
}

#[dto]
pub struct HoldsCards {
    pub card: Vec<Card>,
}

// One type inside another, with no rule anywhere.
macro_rules! inside {
    ($($outer:ident($inner:ty)),+) => {$(
        #[dto]
        pub struct $outer {
            pub next: Option<$inner>,
        }
    )+};
}

inside!(
    Two(Pieces),
    Three(Two),
    Four(Three),
    Five(Four),
    Six(Five),
    Seven(Six),
    Eight(Seven),
    Nine(Eight)
);

#[dto]
pub struct FirstRuled {
    #[validate(length(min = 1))]
    pub first: String,
    pub last: String,
}

#[dto]
#[serde(from = "String")]
pub enum Refilled {
    Empty,
    #[serde(skip)]
    Card(Card),
}

impl From<String> for Refilled {
    fn from(number: String) -> Self {
        if number.is_empty() {
            Self::Empty
        } else {
            Self::Card(Card { number })
        }
    }
}

macro_rules! ruled {
    ($($type:ty),+ $(,)?) => {
        [$((stringify!($type), <$type as hworks::Validate>::RULED8)),+]
    };
}

#[test]
fn a_rule_counts_through_every_container_and_type() {
    let ruled = ruled![
        Card,
        HoldsCards,
        Unwrapped<Card>,
        Option<Card>,
        &'static Card,
        Box<Card>,
        Arc<Card>,
        Rc<Card>,
        Cow<'static, Card>,
        Vec<Card>,
        VecDeque<Card>,
        LinkedList<Card>,
        BTreeSet<Card>,
        BinaryHeap<Card>,
        HashSet<Card>,
        [Card],
        [Card; 2],
        HashMap<Card, u8>,
        HashMap<u8, Card>,
        BTreeMap<Card, u8>,
        BTreeMap<u8, Card>,
        (u8, Card),
        (Card, u8),
        Result<Card, u8>,
        Result<u8, Card>,
        Bound<Card>,
        Range<Card>,
        RangeInclusive<Card>,
        Reverse<Card>,
        Wrapping<Card>,
        Cell<Count>,
        RefCell<Card>,
        Mutex<Card>,
        RwLock<Card>,
        // A type that holds itself, or more than 8 types deep, cannot be told from one with a
        // rule, so it counts.
        Tree<String>,
        Nine,
        FirstRuled,
        Refilled,
    ];
    let unseen: Vec<_> = ruled.iter().filter(|(_, ruled)| !ruled).collect();
    assert!(unseen.is_empty(), "{unseen:?}");

    let free = ruled![
        String,
        Vec<HashMap<String, (u8, Option<Box<str>>)>>,
        PhantomData<Card>,
        Pieces,
        Vec<Pieces>,
        OwnCheck,
        Unwrapped<String>,
        Eight,
        Vec<Option<Eight>>,
    ];
    let seen: Vec<_> = free.iter().filter(|(_, ruled)| *ruled).collect();
    assert!(seen.is_empty(), "{seen:?}");
    // Each of these holds `Digits`, whose rules would be lost in a source.
    let held = ruled![Digits, Slug, FromSet, Vec<FromPieces>];
    assert!(held.iter().all(|(_, ruled)| *ruled), "{held:?}");
}

// An empty impl for a type that holds others would pass over every rule inside it.
#[test]
fn only_a_leaf_has_an_empty_impl() {
    let source = include_str!("../src/validation/mod.rs");
    let empty: Vec<&str> = source
        .lines()
        .filter(|l| l.starts_with("impl<") && l.contains(" Validate for ") && l.ends_with("{}"))
        .collect();
    assert_eq!(empty, ["impl<T: ?Sized> Validate for PhantomData<T> {}"]);
}

// PostgreSQL refuses a NUL in text, so no string that a client sends may hold one.

const NUL: &str = "must not contain the NUL character";

#[request]
pub struct NulRequest {
    pub text: Option<String>,
    pub boxed: Option<Box<str>>,
    pub shared: Option<Arc<str>>,
    pub cow: Option<Cow<'static, str>>,
    #[serde(default)]
    pub list: Vec<String>,
    #[serde(default)]
    pub map: HashMap<String, String>,
    pub nested: Option<Pieces>,
    #[validate(skip)]
    pub raw: Option<String>,
    // What may hold one.
    pub value: Option<Value>,
    pub letter: Option<char>,
    pub bytes: Option<Vec<u8>>,
    pub site: Option<hworks::url::Url>,
}

endpoint!(Nul, NulRequest, "/nul");

#[request]
pub struct NulParts {
    pub id: String,
    #[query]
    pub q: Option<String>,
}

endpoint!(NulInParts, NulParts, "/nul/{id}");

#[request(form)]
pub struct NulForm {
    pub text: String,
}

endpoint!(NulInForm, NulForm, "/nul-form");

#[tokio::test]
async fn no_string_of_a_request_holds_nul() {
    let bad = "a\u{0}b";
    assert_eq!(
        errors(
            "/nul",
            json!({
                "text": bad, "boxed": bad, "shared": bad, "cow": bad, "list": ["a", bad],
                "map": {"k": bad}, "nested": {"first": bad, "last": bad},
            })
        )
        .await,
        json!({
            "text": [NUL], "boxed": [NUL], "shared": [NUL], "cow": [NUL], "list[1]": [NUL],
            "map.k": [NUL], "nested.first": [NUL], "nested.last": [NUL],
        })
    );
    // Keys are validated as values are. A NUL is not written into the name of an error.
    assert_eq!(
        errors("/nul", json!({"map": {"a\u{0}b": "c"}})).await,
        json!({"map.a?b": [NUL]})
    );
    accepted(
        "/nul",
        json!({
            "raw": bad, "value": {"a\u{0}b": bad}, "letter": "\u{0}", "bytes": [0],
            "site": "https://example.com/\u{0}",
        }),
    )
    .await;

    let app = app().await;
    let response = app.request(Method::POST, "/nul/a%00b?q=c%00d").send().await;
    assert_eq!(
        response.json()["errors"],
        json!({"id": [NUL], "q": [NUL]}),
        "{}",
        response.text()
    );
    for (content, body) in [
        ("application/x-www-form-urlencoded", "text=a%00b"),
        (
            "multipart/form-data; boundary=end",
            "--end\r\nContent-Disposition: form-data; name=\"text\"\r\n\r\na\u{0}b\r\n--end--\r\n",
        ),
    ] {
        let response = app
            .request(Method::POST, "/nul-form")
            .header("content-type", content)
            .body(body)
            .send()
            .await;
        assert_eq!(
            response.json()["errors"],
            json!({"text": [NUL]}),
            "{}",
            response.text()
        );
    }
}

// A generic type whose parameter only its source names.

#[dto]
#[serde(from = "Vec<T>")]
pub struct Tally<T: hworks::serde::de::DeserializeOwned + JsonSchema> {
    pub count: usize,
    pub of: PhantomData<T>,
}

impl<T: hworks::serde::de::DeserializeOwned + JsonSchema> From<Vec<T>> for Tally<T> {
    fn from(all: Vec<T>) -> Self {
        Tally {
            count: all.len(),
            of: PhantomData,
        }
    }
}

#[request]
pub struct TallyRequest {
    pub tally: Option<Tally<String>>,
}

endpoint!(Tallying, TallyRequest, "/tally");

#[tokio::test]
async fn a_parameter_of_a_source_alone_is_checked_as_a_source() {
    accepted("/tally", json!({"tally": ["a"]})).await;
}

// With `serde(remote = "Self")` the type is its own: serde only writes the functions, for the
// type's own impls to call.

#[dto]
#[serde(remote = "Self")]
pub struct Own {
    #[validate(length(min = 2))]
    pub name: String,
}

impl<'de> Deserialize<'de> for Own {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        Self::deserialize(deserializer)
    }
}

impl hworks::serde::Serialize for Own {
    fn serialize<S: hworks::serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

#[request]
pub struct OwnRequest {
    pub own: Option<Own>,
}

endpoint!(Owning, OwnRequest, "/own");

#[tokio::test]
async fn the_rules_of_a_type_that_is_remote_to_itself_run() {
    assert_eq!(
        errors("/own", json!({"own": {"name": "a"}})).await,
        json!({"own.name": ["must be at least 2 characters long"]})
    );
    accepted("/own", json!({"own": {"name": "ab"}})).await;
}

// A mirror of another crate's type holds no rule. A field that says `skip` asks for none.

mod foreign {
    pub struct Point {
        pub label: String,
        pub card: super::Card,
    }
}

#[dto]
#[serde(remote = "foreign::Point")]
pub struct PointDef {
    pub label: String,
    #[validate(skip)]
    pub card: Card,
}

#[request]
pub struct PointRequest {
    #[serde(with = "PointDef")]
    #[validate(skip)]
    pub point: foreign::Point,
}

endpoint!(Pointing, PointRequest, "/point");

#[tokio::test]
async fn a_mirror_without_rules_reads_the_other_type() {
    accepted(
        "/point",
        json!({"point": {"label": "a", "card": {"number": ""}}}),
    )
    .await;
}

// `r#validate` is `validate`, and so for the other names.

#[request]
pub struct RawNamedRequest {
    #[r#validate(length(min = 2))]
    pub attribute: Option<String>,
    #[validate(r#length(r#min = 2))]
    pub rule: Option<String>,
    #[r#serde(r#rename = "renamed")]
    #[validate(length(min = 2))]
    pub other: Option<String>,
    #[r#query]
    pub q: Option<String>,
}

endpoint!(RawNamed, RawNamedRequest, "/raw-named");

#[tokio::test]
async fn a_name_is_read_without_its_raw_prefix() {
    const SHORT: &str = "must be at least 2 characters long";
    assert_eq!(
        errors(
            "/raw-named",
            json!({"attribute": "a", "rule": "a", "renamed": "a", "q": "\u{0}"})
        )
        .await,
        json!({"attribute": [SHORT], "rule": [SHORT], "renamed": [SHORT]})
    );
    // Read from the query string, as `#[query]` says, not from the body above.
    let response = app()
        .await
        .request(Method::POST, "/raw-named?q=a%00")
        .json(&json!({}))
        .send()
        .await;
    assert_eq!(response.json()["errors"], json!({"q": [NUL]}));
    let schema = schema::<RawNamedRequest>();
    for name in ["attribute", "rule", "renamed"] {
        assert_eq!(schema["properties"][name]["minLength"], 2, "{schema}");
    }
}

// A list of numbers has nothing to check and is not walked, whatever else is beside or inside it is.
#[request]
pub struct MixtureRequest {
    pub pairs: Vec<(u32, String)>,
    pub maybe: Vec<Option<String>>,
    pub grid: Vec<Vec<String>>,
    pub by_number: BTreeMap<u32, String>,
    pub by_name: HashMap<String, u32>,
    pub set: BTreeSet<(bool, String)>,
    pub lines: Vec<Pieces>,
    pub numbers: Vec<Vec<Option<f64>>>,
}

endpoint!(Mixture, MixtureRequest, "/mixture");

#[tokio::test]
async fn what_can_be_wrong_is_found_among_what_cannot() {
    let bad = "a\u{0}b";
    let body = |text: &str| {
        json!({
            "pairs": [[1, "a"], [2, text]], "maybe": [null, text], "grid": [[], ["a", text]],
            "by_number": {"7": text}, "by_name": {text: 1}, "set": [[true, text]],
            "lines": [{"first": "a", "last": "b"}, {"first": text, "last": "b"}],
            "numbers": [[1.0, null], [2.0]],
        })
    };
    accepted("/mixture", body("b")).await;
    assert_eq!(
        errors("/mixture", body(bad)).await,
        json!({
            "pairs[1][1]": [NUL], "maybe[1]": [NUL], "grid[1][1]": [NUL], "by_number.7": [NUL],
            "by_name.a?b": [NUL], "set[1]": [NUL], "lines[1].first": [NUL],
        })
    );
}

// A database stores a leap second as something else, or not at all.

#[cfg(feature = "chrono")]
mod leap_seconds {
    use hworks::chrono::{DateTime, FixedOffset, NaiveDateTime, NaiveTime, Utc};

    use super::*;

    const LEAP: &str = "must not be a leap second";

    #[dto]
    pub struct Slot {
        pub at: Option<NaiveTime>,
    }

    #[request]
    pub struct LeapRequest {
        pub utc: Option<DateTime<Utc>>,
        pub offset: Option<DateTime<FixedOffset>>,
        pub naive: Option<NaiveDateTime>,
        pub clock: Option<NaiveTime>,
        #[serde(default)]
        pub list: Vec<NaiveTime>,
        #[serde(default)]
        pub map: HashMap<String, DateTime<Utc>>,
        #[serde(default)]
        pub keys: BTreeMap<NaiveTime, i64>,
        pub nested: Option<Slot>,
        #[validate(skip)]
        pub raw: Option<NaiveTime>,
        #[query]
        pub since: Option<DateTime<Utc>>,
    }

    endpoint!(Leaping, LeapRequest, "/leap");

    #[tokio::test]
    async fn no_date_or_time_of_a_request_is_a_leap_second() {
        for fraction in ["", ".5"] {
            let clock = format!("23:59:60{fraction}");
            let naive = format!("2016-12-31T{clock}");
            let utc = format!("{naive}Z");
            // A key is named as chrono writes it.
            let key = format!("keys.{}", clock.replace(".5", ".500"));
            assert_eq!(
                errors(
                    "/leap",
                    json!({
                        "utc": utc, "offset": format!("2017-01-01T00:59:60{fraction}+01:00"),
                        "naive": naive, "clock": clock, "list": ["12:00:00", clock],
                        "map": {"k": utc}, "keys": {(clock.as_str()): 1}, "nested": {"at": clock},
                    })
                )
                .await,
                json!({
                    "utc": [LEAP], "offset": [LEAP], "naive": [LEAP], "clock": [LEAP],
                    "list[1]": [LEAP], "map.k": [LEAP], (key.as_str()): [LEAP],
                    "nested.at": [LEAP],
                })
            );
            let response = app()
                .await
                .request(Method::POST, format!("/leap?since={utc}"))
                .json(&json!({}))
                .send()
                .await;
            assert_eq!(response.json()["errors"], json!({"since": [LEAP]}));
            accepted("/leap", json!({"raw": clock})).await;
        }
        // The last moment before one, and the first after it.
        for (clock, day) in [
            ("23:59:59.999999999", "2016-12-31"),
            ("00:00:00", "2017-01-01"),
        ] {
            let naive = format!("{day}T{clock}");
            let zoned = format!("{naive}Z");
            accepted(
                "/leap",
                json!({"utc": zoned, "offset": zoned, "naive": naive, "clock": clock}),
            )
            .await;
        }
    }

    // The rule is not the document's to say: its schema is as it was.
    #[test]
    fn the_schema_of_a_date_or_time_says_nothing_of_leap_seconds() {
        let schema = schema::<LeapRequest>();
        for (name, format) in [
            ("utc", "date-time"),
            ("offset", "date-time"),
            ("naive", "partial-date-time"),
            ("clock", "partial-time"),
        ] {
            assert_eq!(
                schema["properties"][name],
                json!({"type": ["string", "null"], "format": format}),
                "{schema}"
            );
        }
    }
}
