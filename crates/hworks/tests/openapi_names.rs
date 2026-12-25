#![forbid(unsafe_code)]

// How the document names schemas, and which requests and responses share one.

use std::num::NonZeroU32;

use hworks::http::{Method, StatusCode};
use hworks::prelude::*;
use hworks::serde_json::{Map, Value, json};

macro_rules! endpoint {
    ($name:ident, $request:ty => $response:ty, $method:ident $route:literal
     $(, version $version:literal)?) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = $request;
            type Response = $response;

            fn configure(c: &mut Config<Self>) {
                c.$method($route).allow_anonymous();
                $(c.version($version);)?
            }

            async fn handle(&self, _: $request) -> Result<$response> {
                Err(ApiError::new(StatusCode::NOT_FOUND, "nothing here"))
            }
        }
    };
}

fn base() -> App {
    App::new().without_discovery().openapi("t", "1")
}

fn document(app: App) -> Value {
    let assembled = app.assemble();
    assert_eq!(assembled.problems(), Vec::<String>::new());
    let document = assembled.model().openapi_document(None).unwrap();
    let text = document.to_string();
    for reference in text.split("\"$ref\":\"").skip(1) {
        let pointer = reference.split('"').next().unwrap();
        let pointer = pointer.strip_prefix('#').unwrap();
        assert!(document.pointer(pointer).is_some(), "{pointer} is missing");
    }
    document
}

fn names(document: &Value) -> Vec<&str> {
    let schemas = document["components"]["schemas"].as_object();
    let names = schemas.into_iter().flat_map(Map::keys);
    names.map(String::as_str).collect()
}

fn schema<'a>(document: &'a Value, name: &str) -> &'a Value {
    &document["components"]["schemas"][name]
}

fn reference(name: &str) -> Value {
    json!({ "$ref": format!("#/components/schemas/{name}") })
}

fn answer<'a>(document: &'a Value, method: &str, path: &str) -> &'a Value {
    let success = &document["paths"][path][method]["responses"]["200"];
    &success["content"]["application/json"]["schema"]
}

#[dto]
pub struct Order {
    pub total: u32,
}

#[dto]
pub struct Account {
    pub iban: String,
}

#[dto]
pub struct Page<T> {
    pub items: Vec<T>,
}

#[dto]
pub struct Pair<A, B> {
    pub left: A,
    pub right: B,
}

#[dto]
pub struct PageAccount {
    pub mine: bool,
}

endpoint!(Orders, () => Page<Order>, get "/orders");
endpoint!(Accounts, () => Page<Account>, get "/accounts");
endpoint!(Pairs, () => Pair<Order, Account>, get "/pairs");
endpoint!(Grid, () => Page<Vec<u32>>, get "/grid");
endpoint!(Deep, () => Page<Page<Order>>, get "/deep");
endpoint!(Lookalike, () => PageAccount, get "/lookalike");

#[test]
fn a_generic_type_carries_its_arguments_in_its_name() {
    let document = document(
        base()
            .endpoint::<Orders>()
            .endpoint::<Accounts>()
            .endpoint::<Pairs>()
            .endpoint::<Grid>()
            .endpoint::<Deep>(),
    );
    assert_eq!(
        names(&document),
        [
            "Account",
            "Order",
            "PageAccount",
            "PageListUint32",
            "PageOrder",
            "PagePageOrder",
            "PairOrderAccount",
        ]
    );
    assert_eq!(answer(&document, "get", "/orders"), &reference("PageOrder"));
}

#[test]
fn a_name_does_not_depend_on_other_endpoints_or_their_order() {
    let one = document(base().endpoint::<Orders>());
    let both = document(base().endpoint::<Orders>().endpoint::<Accounts>());
    let reversed = document(base().endpoint::<Accounts>().endpoint::<Orders>());
    assert_eq!(names(&one), ["Order", "PageOrder"]);
    assert_eq!(schema(&one, "PageOrder"), schema(&both, "PageOrder"));
    assert_eq!(one["paths"]["/orders"], both["paths"]["/orders"]);
    assert_eq!(both, reversed);
}

mod billing {
    use super::*;

    #[dto]
    pub struct Order {
        pub cents: u64,
    }

    #[request]
    pub struct Lookup {
        pub id: u32,
    }

    endpoint!(Invoices, () => Page<Order>, get "/invoices");
    endpoint!(Find, Lookup => NoContent, get "/invoice");
}

mod shipping {
    use super::*;

    #[dto]
    #[serde(rename = "Order")]
    pub struct Shipment {
        pub grams: u64,
    }

    #[request]
    pub struct Lookup {
        pub code: String,
    }

    endpoint!(Parcels, () => Page<Shipment>, get "/parcels");
    endpoint!(Track, Lookup => NoContent, get "/parcel");
}

fn one_name(first: &str, second: &str, name: &str) -> String {
    format!(
        "`{first}` and `{second}` would be listed under the one name `{name}` in the OpenAPI \
         document: give one of them another published name with #[serde(rename = \"..\")]"
    )
}

#[test]
fn two_types_with_one_name_are_a_startup_problem() {
    // Either is fine alone, so adding the other never renames what clients already use.
    for alone in [
        base().endpoint::<billing::Invoices>(),
        base().endpoint::<shipping::Parcels>(),
    ] {
        assert_eq!(names(&document(alone)), ["Order", "PageOrder"]);
    }
    let app = base().endpoint::<Orders>().endpoint::<billing::Invoices>();
    assert_eq!(
        app.assemble().problems(),
        [
            one_name(
                "openapi_names::Order",
                "openapi_names::billing::Order",
                "Order"
            ),
            one_name(
                "openapi_names::Page<openapi_names::Order>",
                "openapi_names::Page<openapi_names::billing::Order>",
                "PageOrder"
            ),
        ]
    );
    // A renamed type is named by its Rust path.
    let app = base()
        .endpoint::<shipping::Parcels>()
        .endpoint::<billing::Invoices>();
    assert_eq!(
        app.assemble().problems()[0],
        one_name(
            "openapi_names::billing::Order",
            "openapi_names::shipping::Shipment",
            "Order"
        )
    );
    // A request that is no component still names a type of the client.
    let app = base()
        .endpoint::<billing::Find>()
        .endpoint::<shipping::Track>();
    assert_eq!(
        app.assemble().problems(),
        [one_name(
            "openapi_names::billing::Lookup",
            "openapi_names::shipping::Lookup",
            "Lookup"
        )]
    );
}

#[test]
fn type_arguments_that_spell_another_name_are_a_startup_problem() {
    let app = base().endpoint::<Accounts>().endpoint::<Lookalike>();
    assert_eq!(
        app.assemble().problems(),
        [one_name(
            "openapi_names::Page<openapi_names::Account>",
            "openapi_names::PageAccount",
            "PageAccount"
        )]
    );
}

#[dto]
pub struct Settings {
    // Optional to send, always there in an answer: only `required` differs.
    #[serde(default)]
    pub theme: String,
    pub size: u32,
}

#[dto]
pub enum Role {
    Admin,
    Member,
}

#[dto]
pub struct Profile {
    pub settings: Settings,
    pub role: Role,
}

#[request]
pub struct SaveRequest {
    pub profile: Profile,
    pub role: Role,
}

endpoint!(Show, () => Profile, get "/profile");
endpoint!(Save, SaveRequest => NoContent, put "/profile");

#[test]
fn accepting_a_type_does_not_weaken_answering_it() {
    let read = document(base().endpoint::<Show>());
    assert_eq!(names(&read), ["Profile", "Role", "Settings"]);
    assert_eq!(
        schema(&read, "Settings")["required"],
        json!(["theme", "size"])
    );

    let both = document(base().endpoint::<Show>().endpoint::<Save>());
    for name in ["Profile", "Role", "Settings"] {
        assert_eq!(schema(&both, name), schema(&read, name), "{name}");
    }
    assert_eq!(schema(&both, "SettingsInput")["required"], json!(["size"]));
    assert_eq!(
        schema(&both, "ProfileInput")["properties"],
        json!({ "role": reference("Role"), "settings": reference("SettingsInput") }),
        "a type that holds one differs too, and equal shapes are shared"
    );
    assert_eq!(
        schema(&both, "SaveRequest")["properties"]["profile"],
        reference("ProfileInput")
    );

    let written = document(base().endpoint::<Save>());
    assert_eq!(
        names(&written),
        [
            "Problem",
            "ProfileInput",
            "Role",
            "SaveRequest",
            "SettingsInput"
        ],
        "adding a response renames no input"
    );
}

#[request]
pub struct Echoed {
    pub note: Option<String>,
}

endpoint!(Keep, Echoed => NoContent, post "/keep");
endpoint!(Echo, Echoed => Echoed, post "/echo");
endpoint!(Answered, () => Echoed, get "/answered");

#[request]
pub struct Category {
    pub name: String,
    pub children: Vec<Category>,
}

endpoint!(Categorize, Category => Category, post "/categories");

#[tokio::test]
async fn a_request_type_keeps_its_name_and_its_answer_is_named_output() {
    let body = |found: &Value, path: &str| {
        let body = &found["paths"][path]["post"]["requestBody"];
        body["content"]["application/json"]["schema"].clone()
    };
    let taken = document(base().endpoint::<Keep>());
    assert_eq!(names(&taken), ["Echoed", "Problem"]);
    assert_eq!(body(&taken, "/keep"), reference("Echoed"));

    let both = document(base().endpoint::<Keep>().endpoint::<Echo>());
    assert_eq!(names(&both), ["Echoed", "EchoedOutput", "Problem"]);
    assert_eq!(schema(&both, "Echoed"), schema(&taken, "Echoed"));
    assert_eq!(both["paths"]["/keep"], taken["paths"]["/keep"]);
    assert_eq!(both["paths"]["/echo"]["post"]["x-hworks-request"], "Echoed");
    assert_eq!(body(&both, "/echo"), reference("Echoed"));
    assert_eq!(answer(&both, "post", "/echo"), &reference("EchoedOutput"));
    assert_eq!(schema(&both, "EchoedOutput")["required"], json!(["note"]));
    assert_eq!(schema(&both, "Echoed").get("required"), None);

    // An answer alone has the same name, so taking the type later moves nothing.
    let answered = document(base().endpoint::<Answered>());
    assert_eq!(names(&answered), ["EchoedOutput"]);
    let later = document(base().endpoint::<Answered>().endpoint::<Keep>());
    assert_eq!(answered["paths"]["/answered"], later["paths"]["/answered"]);

    // A recursive type whose shapes are equal stays one component.
    let found = document(base().endpoint::<Categorize>());
    assert_eq!(names(&found), ["Category", "Problem"]);
    let categories = &found["paths"]["/categories"]["post"];
    assert_eq!(categories["x-hworks-request"], "Category");
    assert_eq!(
        answer(&found, "post", "/categories"),
        &reference("Category")
    );

    let app = TestApp::new(base().endpoint::<Echo>()).await;
    let res = app
        .request(Method::POST, "/echo")
        .json(&json!({}))
        .send()
        .await;
    assert_eq!(res.status(), 404, "the input shape is accepted");
}

#[request]
#[serde(rename = "Memo")]
pub struct MemoReq {
    pub text: String,
    pub replies: Vec<MemoReq>,
}

endpoint!(Write, MemoReq => NoContent, post "/memos");

#[test]
fn a_renamed_recursive_request_is_listed_once() {
    let found = document(base().endpoint::<Write>());
    assert_eq!(names(&found), ["Memo", "Problem"]);
    let memo = &found["paths"]["/memos"]["post"];
    assert_eq!(memo["x-hworks-request"], "Memo");
    assert_eq!(
        memo["requestBody"]["content"]["application/json"]["schema"],
        reference("Memo")
    );
    assert_eq!(
        schema(&found, "Memo")["properties"]["replies"]["items"],
        reference("Memo")
    );
}

mod twins {
    use super::*;

    #[dto]
    pub struct Item {
        pub name: String,
    }

    #[dto]
    #[serde(rename = "Item")]
    pub struct ItemV2 {
        pub title: String,
    }

    // Not built, so it shares nothing.
    #[dto]
    #[cfg(any())]
    pub struct Item {}

    // No endpoint lists it, and it is still a twin.
    #[allow(dead_code)]
    #[dto]
    pub struct Tag {
        pub id: u32,
    }

    #[dto]
    #[schemars(rename = "Tag")]
    pub struct TagV2 {
        pub id: String,
    }

    // No endpoint lists it, and it is still a twin.
    #[allow(dead_code)]
    #[request]
    pub struct Find {
        pub a: u32,
    }

    #[request]
    #[serde(rename(deserialize = "Find"))]
    pub struct FindV2 {
        pub b: u32,
    }

    endpoint!(First, () => Item, get "/s1");
    endpoint!(Second, () => ItemV2, get "/s2");
    endpoint!(Tagged, () => TagV2, get "/tag");
    endpoint!(Search, FindV2 => NoContent, post "/find");
}

#[test]
fn two_types_never_share_a_component() {
    let shared = |first: &str, second: &str, name: &str| {
        format!(
            "`openapi_names::twins::{first}` and `openapi_names::twins::{second}` are both \
             published as `{name}`, so OpenAPI would describe one with the shape of the other: \
             give one another name with #[serde(rename = \"..\")]"
        )
    };
    // Whichever is listed, and however it was renamed.
    let app = base().endpoint::<twins::Second>();
    assert_eq!(
        app.assemble().problems(),
        [shared("Item", "ItemV2", "Item")]
    );
    let app = base()
        .endpoint::<twins::First>()
        .endpoint::<twins::Second>()
        .endpoint::<twins::Tagged>()
        .endpoint::<twins::Search>();
    assert_eq!(
        app.assemble().problems(),
        [
            shared("Find", "FindV2", "Find"),
            shared("Item", "ItemV2", "Item"),
            shared("Tag", "TagV2", "Tag"),
        ]
    );
    // Types that no document lists are left alone.
    let other = base().endpoint::<Orders>();
    assert_eq!(other.assemble().problems(), Vec::<String>::new());
}

mod suffixes {
    use super::*;

    // Read differently from how it is written.
    #[dto]
    pub struct Item {
        #[serde(default)]
        pub note: String,
    }

    #[dto]
    pub struct ItemInput {
        pub x: u32,
    }

    #[request]
    pub struct Note {
        #[serde(default)]
        pub text: String,
    }

    #[dto]
    pub struct NoteOutput {
        pub y: u32,
    }

    #[request]
    pub struct Add {
        pub item: Item,
    }

    endpoint!(Put, Add => NoContent, post "/items");
    endpoint!(Own, () => ItemInput, get "/own");
    endpoint!(Write, Note => Note, post "/notes");
    endpoint!(Read, () => NoteOutput, get "/read");
}

#[test]
fn a_name_that_a_suffix_would_take_is_a_startup_problem() {
    let clash = |first: &str, second: &str, name: &str| {
        format!(
            "`openapi_names::suffixes::{first}` and `openapi_names::suffixes::{second}` would be \
             listed under the one name `{name}` in the OpenAPI document (a type that is read \
             differently from how it is written is also listed with `Input` or `Output` after its \
             name): give one of them another published name with #[serde(rename = \"..\")]"
        )
    };
    // Each is fine without the other.
    let listed = document(base().endpoint::<suffixes::Put>());
    assert_eq!(names(&listed), ["Add", "ItemInput", "Problem"]);
    let own = document(base().endpoint::<suffixes::Own>());
    assert_eq!(names(&own), ["ItemInput"]);

    let app = base()
        .endpoint::<suffixes::Put>()
        .endpoint::<suffixes::Own>();
    assert_eq!(
        app.assemble().problems(),
        [clash("Item", "ItemInput", "ItemInput")]
    );
    let app = base()
        .endpoint::<suffixes::Write>()
        .endpoint::<suffixes::Read>();
    assert_eq!(
        app.assemble().problems(),
        [clash("Note", "NoteOutput", "NoteOutput")]
    );
}

#[dto]
pub enum Tenant {
    One,
    Two,
}

#[request]
pub struct Mine {
    pub page: Option<u32>,
    #[claim("tenant")]
    pub tenant: Option<Tenant>,
}

endpoint!(Own, Mine => NoContent, get "/mine");

#[test]
fn what_only_a_claim_uses_is_not_listed() {
    let found = document(base().endpoint::<Own>());
    assert_eq!(names(&found), ["Problem"], "{found}");
}

#[dto]
pub struct Problem {
    pub oops: bool,
}

#[request]
pub struct Trouble {
    pub id: u32,
}

endpoint!(Report, Trouble => Problem, get "/trouble");

#[test]
fn a_type_named_like_the_error_shape_is_a_startup_problem() {
    let app = base().endpoint::<Report>();
    assert_eq!(
        app.assemble().problems(),
        [one_name(
            "hworks::errors::problem::Problem",
            "openapi_names::Problem",
            "Problem"
        )]
    );
}

// Types that no attribute of hworks records. schemars knows a derived one by its module and
// published name, and a hand-written one by its `schema_name` alone.
mod unrecorded {
    use schemars::JsonSchema;
    use serde::{Deserialize, Serialize};

    use super::*;

    #[derive(Serialize, JsonSchema)]
    pub struct Row {
        pub a: u32,
    }

    #[derive(Serialize, JsonSchema)]
    #[serde(rename = "Row")]
    pub struct RowV2 {
        pub b: String,
    }

    #[derive(Serialize, JsonSchema)]
    pub struct Both {
        pub first: Row,
        pub second: RowV2,
    }

    // Read differently from how it is written.
    #[derive(Serialize, Deserialize, JsonSchema)]
    pub struct Choice {
        #[serde(default)]
        pub note: String,
    }

    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(rename = "Choice")]
    pub struct ChoiceV2 {
        #[serde(default)]
        pub other: String,
    }

    macro_rules! hand_written {
        ($module:ident, $kind:literal) => {
            pub mod $module {
                #[derive(serde::Serialize)]
                pub struct Thing;

                impl schemars::JsonSchema for Thing {
                    fn schema_name() -> std::borrow::Cow<'static, str> {
                        "Thing".into()
                    }

                    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
                        schemars::json_schema!({ "type": $kind })
                    }
                }
            }
        };
    }

    hand_written!(record, "object");
    hand_written!(text, "string");

    #[request]
    pub struct Find {
        pub id: u32,
    }

    #[derive(Serialize, JsonSchema)]
    #[serde(rename = "Find")]
    pub struct Found {
        pub name: String,
    }

    endpoint!(Rows, () => Row, get "/a-rows");
    endpoint!(NewRows, () => RowV2, get "/b-rows");
    endpoint!(MoreRows, () => Vec<Row>, get "/more-rows");
    endpoint!(Doubled, () => Both, get "/both");
    endpoint!(One, () => Choice, get "/one");
    endpoint!(Many, () => Vec<Choice>, get "/many");
    endpoint!(Newer, () => ChoiceV2, get "/newer");
    endpoint!(Ha, () => record::Thing, get "/ha");
    endpoint!(Hb, () => text::Thing, get "/hb");
    endpoint!(Lookup, Find => Found, get "/lookup");
}

fn defined_twice(first: &str, second: &str, name: &str) -> String {
    format!(
        "{first} and {second} define `{name}` differently, so the OpenAPI document cannot list \
         it once: give one of the two types another published name with \
         #[serde(rename = \"..\")], or another `schema_name` and `schema_id` if its schema is \
         written by hand"
    )
}

#[test]
fn two_definitions_of_one_name_are_a_startup_problem() {
    let app = base()
        .endpoint::<unrecorded::Rows>()
        .endpoint::<unrecorded::NewRows>();
    assert_eq!(
        app.assemble().problems(),
        [defined_twice(
            "the response of `Rows`",
            "the response of `NewRows`",
            "Row"
        )]
    );
    // Alone, `/hb` is a string, and `/ha` must not turn it into an object.
    let alone = document(base().endpoint::<unrecorded::Hb>());
    assert_eq!(schema(&alone, "Thing")["type"], "string");
    let app = base()
        .endpoint::<unrecorded::Ha>()
        .endpoint::<unrecorded::Hb>();
    assert_eq!(
        app.assemble().problems(),
        [defined_twice(
            "the response of `Ha`",
            "the response of `Hb`",
            "Thing"
        )]
    );
    // The request and the response of one endpoint are read apart too.
    let app = base().endpoint::<unrecorded::Lookup>();
    assert_eq!(
        app.assemble().problems(),
        [defined_twice(
            "the request of `Lookup`",
            "the response of `Lookup`",
            "Find"
        )]
    );
    // Read differently from how they are written, though only answered.
    let app = base()
        .endpoint::<unrecorded::One>()
        .endpoint::<unrecorded::Newer>();
    assert_eq!(
        app.assemble().problems(),
        [defined_twice(
            "the response of `Newer`",
            "the response of `One`",
            "Choice"
        )]
    );
    // One type met twice is no clash, and neither are its two forms.
    let app = base()
        .endpoint::<unrecorded::Rows>()
        .endpoint::<unrecorded::MoreRows>()
        .endpoint::<unrecorded::One>()
        .endpoint::<unrecorded::Many>();
    assert_eq!(names(&document(app)), ["Choice", "Row"]);
}

// A known limit: within one request or response, schemars hands the first definition to the
// second type.
#[test]
fn two_unrecorded_types_in_one_response_are_not_told_apart() {
    let found = document(base().endpoint::<unrecorded::Doubled>());
    assert_eq!(names(&found), ["Both", "Row"]);
    assert_eq!(
        schema(&found, "Both")["properties"]["second"],
        reference("Row")
    );
    assert!(schema(&found, "Row")["properties"]["a"].is_object());
}

mod in_functions {
    use super::*;

    pub fn listed(app: App) -> App {
        #[dto]
        pub struct Local {
            pub a: u32,
        }

        endpoint!(Locals, () => Local, get "/locals");
        app.endpoint::<Locals>()
    }

    #[allow(dead_code)]
    fn elsewhere() {
        #[dto]
        pub struct Local {
            pub b: u32,
        }
    }
}

#[test]
fn twins_inside_functions_are_said_to_share_a_module() {
    assert_eq!(
        in_functions::listed(base()).assemble().problems(),
        [
            "two types published as `Local` are both defined in the module \
             `openapi_names::in_functions` (for example inside different functions), so OpenAPI \
             cannot tell them apart: give one of them another published name with \
             #[serde(rename = \"..\")]"
        ]
    );
}

mod released {
    use super::*;

    endpoint!(Before, () => billing::Order, get "/bill", version 1);
    endpoint!(Now, () => Account, get "/bill", version 2);
}

#[test]
fn a_clash_that_only_a_release_document_has_is_a_startup_problem() {
    let app = || {
        base()
            .endpoint::<Orders>()
            .endpoint::<released::Before>()
            .endpoint::<released::Now>()
    };
    assert_eq!(app().assemble().problems(), Vec::<String>::new());
    assert_eq!(
        app().openapi_release("one", 1).assemble().problems(),
        [one_name(
            "openapi_names::Order",
            "openapi_names::billing::Order",
            "Order"
        )]
    );
}

endpoint!(Mixed, () => Page<Pair<Order, hworks::Problem>>, get "/mixed");
endpoint!(Counted, () => Pair<u32, Order>, get "/counted");
endpoint!(Bounded, () => Pair<Order, NonZeroU32>, get "/sized");

// schemars writes one type argument straight after another: `app::Pair<uint32app::Order>`.
#[test]
fn type_arguments_that_run_together_are_told_apart() {
    // A crate that only a type held further down names.
    assert_eq!(
        names(&document(base().endpoint::<Mixed>())),
        [
            "Order",
            "PagePairOrderProblem",
            "PairOrderProblem",
            "Problem"
        ]
    );
    // After a primitive.
    assert_eq!(
        names(&document(base().endpoint::<Counted>())),
        ["Order", "PairUint32Order"]
    );
    // A type of another crate that is described in place.
    assert_eq!(
        names(&document(base().endpoint::<Bounded>())),
        ["Order", "PairOrderNonZeroU32"]
    );
}

mod prefixes {
    use super::*;

    #[allow(dead_code)]
    #[request]
    pub struct Note {
        pub text: String,
    }

    // Read differently from how it is written, and no request.
    #[dto]
    pub struct NoteBook {
        #[serde(default)]
        pub title: String,
    }

    // Twins that no document lists.
    #[allow(dead_code)]
    #[dto]
    pub struct Item {
        pub a: u32,
    }

    #[allow(dead_code)]
    #[dto]
    #[serde(rename = "Item")]
    pub struct ItemV2 {
        pub b: u32,
    }

    #[dto]
    pub struct ItemList {
        pub ids: Vec<u32>,
    }

    endpoint!(Books, () => NoteBook, get "/books");
    endpoint!(Items, () => ItemList, get "/items");
}

#[test]
fn a_name_that_begins_like_another_is_another_type() {
    // Taken for the request `Note`, what `NoteBook` writes would be `NoteBookOutput`.
    let found = document(base().endpoint::<prefixes::Books>());
    assert_eq!(names(&found), ["NoteBook"]);
    // Taken for `Item`, `ItemList` would bring the twins into the document.
    let found = document(base().endpoint::<prefixes::Items>());
    assert_eq!(names(&found), ["ItemList"]);
}

#[request(form)]
pub struct Attach {
    pub note: Option<UploadedFile>,
}

endpoint!(Reattach, Attach => Attach, post "/attach");

#[test]
fn a_form_that_is_also_answered_is_no_clash() {
    document(base().endpoint::<Reattach>());
}
