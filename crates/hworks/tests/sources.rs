#![forbid(unsafe_code)]

// A client can fill only what comes from the query string or the body, whatever it calls it.

use std::collections::{BTreeMap, BTreeSet};

use hworks::FieldSource;
use hworks::http::Method;
use hworks::prelude::*;
use hworks::serde_json::{Map, Value, json};

const BOUNDARY: &str = "X-TEST";

macro_rules! endpoint {
    ($name:ident, $request:ty, $method:ident, $path:expr) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = $request;
            type Response = String;

            fn configure(c: &mut Config<Self>) {
                c.$method($path);
            }

            async fn handle(&self, r: $request) -> Result<String> {
                Ok(format!(
                    "{:?}",
                    (
                        (r.org_id, r.page_size, r.actor_name, r.user_id, r.tenant_id),
                        (r.note_text, r.middle.middle_query, r.middle.middle_route),
                        (
                            r.middle.deep.deep_claim,
                            r.middle.deep.deep_header,
                            r.middle.deep.deep_route,
                            r.middle.deep.deep_body,
                        ),
                    )
                ))
            }
        }
    };
}

macro_rules! request_type {
    ($(#[$request:meta])+, $name:ident, $($style:tt)*) => {
        $(#[$request])+
        $($style)*
        pub struct $name {
            pub org_id: u32,
            #[query]
            #[serde(rename = "q")]
            pub page_size: Option<u32>,
            #[header("x-actor")]
            pub actor_name: Option<String>,
            #[claim("sub")]
            #[serde(alias = "me", alias = "theUser")]
            pub user_id: String,
            #[claim("tid")]
            #[serde(rename(deserialize = "tenantKey"))]
            #[serde(rename(serialize = "tenant_out"))]
            pub tenant_id: Option<String>,
            #[serde(rename = "note")]
            pub note_text: Option<String>,
            #[serde(flatten)]
            pub middle: Middle,
        }
    };
}

// Every kind of source, three levels deep, under some attributes of serde for the whole type.
macro_rules! table {
    ($module:ident, $path:literal, $($style:tt)*) => {
        pub mod $module {
            use super::*;

            #[request]
            $($style)*
            pub struct Deep {
                #[claim("deep")]
                pub deep_claim: Option<String>,
                #[header("x-deep")]
                pub deep_header: Option<String>,
                pub deep_route: u32,
                #[serde(rename = "db")]
                pub deep_body: Option<String>,
            }

            #[request]
            $($style)*
            pub struct Middle {
                #[serde(flatten)]
                pub deep: Deep,
                #[query]
                #[serde(rename = "mq")]
                pub middle_query: Option<u32>,
                pub middle_route: u32,
            }

            request_type!(#[request], Table, $($style)*);
            request_type!(#[request(form)], TableForm, $($style)*);

            // A route is written with the names the fields are published as.
            const PATH: &str = $path;

            endpoint!(Json, Table, post, format!("/{}/json{PATH}", stringify!($module)));
            endpoint!(Form, TableForm, post, format!("/{}/form{PATH}", stringify!($module)));
            endpoint!(Get, Table, get, format!("/{}/get{PATH}", stringify!($module)));

            pub fn add(app: App) -> App {
                app.endpoint::<Json>().endpoint::<Form>().endpoint::<Get>()
            }

            pub async fn check(app: &TestApp) {
                attack(app, stringify!($module)).await;

                let middle = |query| Middle {
                    deep: Deep {
                        deep_claim: None,
                        deep_header: Some("dh".to_owned()),
                        deep_route: 9,
                        deep_body: Some("d".to_owned()),
                    },
                    middle_query: query,
                    middle_route: 8,
                };
                macro_rules! typed {
                    ($endpoint:ty, $request:ident) => {
                        app.as_user(caller())
                            .call::<$endpoint>($request {
                                org_id: 7,
                                page_size: Some(5),
                                actor_name: Some("real-actor".to_owned()),
                                user_id: "ignored".to_owned(),
                                tenant_id: None,
                                note_text: Some("n".to_owned()),
                                middle: middle(Some(4)),
                            })
                            .await
                    };
                }
                for response in [
                    typed!(Json, Table),
                    typed!(Form, TableForm),
                    typed!(Get, Table),
                ] {
                    assert_eq!(response.status(), 200, "{}", response.text());
                    assert_eq!(response.json(), seen(true), "{}", stringify!($module));
                }

                for meta in app.model().endpoints() {
                    if meta.path.starts_with(concat!("/", stringify!($module), "/")) {
                        check_info(meta);
                    }
                }
            }
        }
    };
}

table!(plain, "/{org_id}/{middle_route}/{deep_route}",);
table!(lower, "/{org_id}/{middle_route}/{deep_route}", #[serde(rename_all = "lowercase")]);
table!(upper, "/{ORG_ID}/{MIDDLE_ROUTE}/{DEEP_ROUTE}", #[serde(rename_all = "UPPERCASE")]);
table!(pascal, "/{OrgId}/{MiddleRoute}/{DeepRoute}", #[serde(rename_all = "PascalCase")]);
table!(camel, "/{orgId}/{middleRoute}/{deepRoute}", #[serde(rename_all = "camelCase")]);
table!(snake, "/{org_id}/{middle_route}/{deep_route}", #[serde(rename_all = "snake_case")]);
table!(screaming, "/{ORG_ID}/{MIDDLE_ROUTE}/{DEEP_ROUTE}", #[serde(rename_all = "SCREAMING_SNAKE_CASE")]);
table!(kebab, "/{org-id}/{middle-route}/{deep-route}", #[serde(rename_all = "kebab-case")]);
table!(screaming_kebab, "/{ORG-ID}/{MIDDLE-ROUTE}/{DEEP-ROUTE}", #[serde(rename_all = "SCREAMING-KEBAB-CASE")]);
table!(
    split,
    "/{orgId}/{middleRoute}/{deepRoute}",
    #[serde(rename_all(deserialize = "camelCase"))]
    #[serde(rename_all(serialize = "snake_case"))]
);
table!(
    split_reversed,
    "/{OrgId}/{MiddleRoute}/{DeepRoute}",
    #[serde(rename_all(serialize = "kebab-case"))]
    #[serde(rename_all(deserialize = "PascalCase"))]
);
table!(
    both_sides,
    "/{ORG-ID}/{MIDDLE-ROUTE}/{DEEP-ROUTE}",
    #[serde(rename_all(serialize = "camelCase", deserialize = "SCREAMING-KEBAB-CASE"))]
);

fn caller() -> Principal {
    Principal::new("bob")
}

// What the echo answers when every value came from its own source.
fn seen(claims: bool) -> Value {
    let (tenant, deep) = if claims {
        ("None", "None")
    } else {
        ("Some(\"t1\")", "Some(\"dc\")")
    };
    json!(format!(
        "((7, Some(5), Some(\"real-actor\"), \"bob\", {tenant}), (Some(\"n\"), Some(4), 8), \
         ({deep}, Some(\"dh\"), 9, Some(\"d\")))"
    ))
}

// Every way to spell the name of something that must not come from where the client writes it.
fn spellings() -> BTreeSet<String> {
    let mut all: BTreeSet<String> = [
        "me",
        "theUser",
        "tenantKey",
        "tenant_out",
        "x-actor",
        "x-deep",
        "sub",
        "tid",
        "deep",
        "middle",
    ]
    .map(str::to_owned)
    .into();
    for name in [
        "org_id",
        "page_size",
        "actor_name",
        "user_id",
        "tenant_id",
        "note_text",
        "middle_query",
        "middle_route",
        "deep_claim",
        "deep_header",
        "deep_route",
        "deep_body",
    ] {
        let pascal: String = name
            .split('_')
            .map(|word| word[..1].to_uppercase() + &word[1..])
            .collect();
        let camel = pascal[..1].to_lowercase() + &pascal[1..];
        let upper = name.to_uppercase();
        all.extend([
            name.to_owned(),
            name.replace('_', ""),
            name.replace('_', "-"),
            upper.replace('_', "-"),
            upper,
            camel,
            pascal,
        ]);
    }
    all
}

// Sends every spelling of everything, by every way in, and reads what was bound.
async fn attack(app: &TestApp, style: &str) {
    // What the request reads from the query string and from the body, by these names.
    let real = ["q", "mq", "note", "db"];
    let forged: Vec<String> = spellings()
        .into_iter()
        .filter(|name| !real.contains(&name.as_str()))
        .collect();
    let query_of = |pairs: &[(&str, &str)]| {
        let mut out = form_urlencoded::Serializer::new(String::new());
        out.extend_pairs(pairs);
        out.extend_pairs(forged.iter().map(|name| (name.as_str(), "66")));
        out.finish()
    };
    let user = app.as_user(caller());
    let with_claims = app.as_user(caller().claim("tid", "t1").claim("deep", "dc"));

    for (app, claims) in [(&user, true), (&with_claims, false)] {
        let send = |method, path: String| {
            app.request(method, path)
                .header("x-actor", "real-actor")
                .header("x-deep", "dh")
        };
        let post = |kind: &str, query: String| {
            send(Method::POST, format!("/{style}/{kind}/7/8/9?{query}"))
        };
        // The query string must fill neither the body's fields nor anything else.
        let queried = query_of(&[("q", "5"), ("mq", "4"), ("note", "bad"), ("db", "bad")]);

        let mut answers = Vec::new();
        for value in [json!(66), json!("forged"), json!(null), json!({"sub": "x"})] {
            let mut body: Map<String, Value> = forged
                .iter()
                .map(|name| (name.clone(), value.clone()))
                .collect();
            body.insert("note".to_owned(), json!("n"));
            body.insert("db".to_owned(), json!("d"));
            answers.push(post("json", queried.clone()).json(&body).send().await);
        }

        let mut pairs = vec![("note", "n"), ("db", "d")];
        pairs.extend(forged.iter().map(|name| (name.as_str(), "66")));
        let mut urlencoded = form_urlencoded::Serializer::new(String::new());
        urlencoded.extend_pairs(&pairs);
        answers.push(
            post("form", queried.clone())
                .header("content-type", "application/x-www-form-urlencoded")
                .body(urlencoded.finish())
                .send()
                .await,
        );
        let mut multipart = String::new();
        for (name, value) in &pairs {
            multipart.push_str(&format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n\
                 {value}\r\n"
            ));
        }
        multipart.push_str(&format!("--{BOUNDARY}--\r\n"));
        answers.push(
            post("form", queried)
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={BOUNDARY}"),
                )
                .body(multipart)
                .send()
                .await,
        );

        // A request with no body reads the body's fields from the query string.
        let all = query_of(&[("q", "5"), ("mq", "4"), ("note", "n"), ("db", "d")]);
        answers.push(
            send(Method::GET, format!("/{style}/get/7/8/9?{all}"))
                .send()
                .await,
        );

        for response in answers {
            assert_eq!(response.status(), 200, "{style}: {}", response.text());
            assert_eq!(response.json(), seen(claims), "{style}");
        }
    }
}

// The metadata says the same as the binder does.
fn check_info(meta: &hworks::EndpointMeta) {
    let body = if meta.method == Method::GET {
        FieldSource::Query
    } else {
        FieldSource::Body
    };
    let sources: BTreeMap<&str, FieldSource> = meta
        .request
        .fields
        .iter()
        .map(|f| (f.name.as_str(), f.source))
        .collect();
    let expected = BTreeMap::from([
        ("org_id", FieldSource::Route),
        ("page_size", FieldSource::Query),
        ("actor_name", FieldSource::Header),
        ("user_id", FieldSource::Claim),
        ("tenant_id", FieldSource::Claim),
        ("note_text", body),
        ("deep_claim", FieldSource::Claim),
        ("deep_header", FieldSource::Header),
        ("deep_route", FieldSource::Route),
        ("deep_body", body),
        ("middle_query", FieldSource::Query),
        ("middle_route", FieldSource::Route),
    ]);
    assert_eq!(sources, expected, "{}", meta.path);
}

#[tokio::test]
async fn nothing_but_the_client_s_own_fields_can_be_filled() {
    let mut app = App::new()
        .without_discovery()
        .jwt(Jwt::hs256("test-secret-test-secret-test-secret"));
    for add in [
        plain::add,
        lower::add,
        upper::add,
        pascal::add,
        camel::add,
        snake::add,
        screaming::add,
        kebab::add,
        screaming_kebab::add,
        split::add,
        split_reversed::add,
        both_sides::add,
    ] {
        app = add(app);
    }
    let app = TestApp::new(app).await;
    plain::check(&app).await;
    lower::check(&app).await;
    upper::check(&app).await;
    pascal::check(&app).await;
    camel::check(&app).await;
    snake::check(&app).await;
    screaming::check(&app).await;
    kebab::check(&app).await;
    screaming_kebab::check(&app).await;
    split::check(&app).await;
    split_reversed::check(&app).await;
    both_sides::check(&app).await;
}

#[request]
pub struct Owner {
    #[claim("sub")]
    pub user_id: String,
    #[claim("acting")]
    pub acting: Option<String>,
}

#[request]
pub struct Pay {
    pub amount: u32,
    #[serde(flatten)]
    pub owner: Owner,
}

#[request(form)]
pub struct PayForm {
    pub amount: u32,
    #[serde(flatten)]
    pub owner: Owner,
}

macro_rules! paid {
    ($name:ident, $request:ty, $path:literal) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = $request;
            type Response = String;

            fn configure(c: &mut Config<Self>) {
                c.post($path);
            }

            async fn handle(&self, r: $request) -> Result<String> {
                Ok(format!(
                    "{} {} {:?}",
                    r.amount, r.owner.user_id, r.owner.acting
                ))
            }
        }
    };
}

paid!(PayJson, Pay, "/pay");
paid!(PayFormed, PayForm, "/pay-form");

// The request and the answer of each of the three encodings of a body.
async fn every_encoding(
    app: &TestApp,
    path: &str,
    pairs: &[(&str, &str)],
    json: Value,
) -> Vec<hworks::TestResponse<Value>> {
    let mut urlencoded = form_urlencoded::Serializer::new(String::new());
    urlencoded.extend_pairs(pairs);
    let mut multipart = String::new();
    for (name, value) in pairs {
        multipart.push_str(&format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        ));
    }
    multipart.push_str(&format!("--{BOUNDARY}--\r\n"));
    let formed = format!("{path}-form");
    vec![
        app.request(Method::POST, path).json(&json).send().await,
        app.request(Method::POST, formed.clone())
            .header("content-type", "application/x-www-form-urlencoded")
            .body(urlencoded.finish())
            .send()
            .await,
        app.request(Method::POST, formed)
            .header(
                "content-type",
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(multipart)
            .send()
            .await,
    ]
}

#[tokio::test]
async fn a_claim_of_a_flattened_struct_comes_from_the_sign_in() {
    let app = App::new()
        .without_discovery()
        .jwt(Jwt::hs256("test-secret-test-secret-test-secret"))
        .endpoint::<PayJson>()
        .endpoint::<PayFormed>();
    let app = TestApp::new(app).await.as_user(Principal::new("bob"));
    let pairs = [("amount", "1"), ("user_id", "alice"), ("acting", "alice")];
    let json = json!({"amount": 1, "user_id": "alice", "acting": "alice"});
    for response in every_encoding(&app, "/pay", &pairs, json).await {
        assert_eq!(response.status(), 200, "{}", response.text());
        assert_eq!(response.json(), json!("1 bob None"));
    }
}

#[request]
#[serde(rename_all(deserialize = "camelCase"))]
#[serde(rename_all(serialize = "snake_case"))]
pub struct Split {
    pub org_id: u32,
    #[header("x-actor")]
    pub actor_name: Option<String>,
    #[claim("tid")]
    pub tenant_id: Option<String>,
    pub note_text: String,
}

#[request(form)]
#[serde(rename_all(deserialize = "camelCase"))]
#[serde(rename_all(serialize = "snake_case"))]
pub struct SplitForm {
    pub org_id: u32,
    #[header("x-actor")]
    pub actor_name: Option<String>,
    #[claim("tid")]
    pub tenant_id: Option<String>,
    pub note_text: String,
}

macro_rules! split_endpoint {
    ($name:ident, $request:ty, $path:literal) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = $request;
            type Response = String;

            fn configure(c: &mut Config<Self>) {
                c.post($path).allow_anonymous();
            }

            async fn handle(&self, r: $request) -> Result<String> {
                Ok(format!(
                    "{} {:?} {:?} {}",
                    r.org_id, r.actor_name, r.tenant_id, r.note_text
                ))
            }
        }
    };
}

split_endpoint!(SplitJson, Split, "/orgs/{org_id}/split");
split_endpoint!(SplitFormed, SplitForm, "/orgs/{orgId}/split-form");

#[tokio::test]
async fn split_renames_keep_both_their_halves() {
    let app = App::new()
        .without_discovery()
        .endpoint::<SplitJson>()
        .endpoint::<SplitFormed>();
    let app = TestApp::new(app).await;
    let pairs = [
        ("orgId", "999"),
        ("actorName", "mallory"),
        ("tenantId", "theirs"),
        ("noteText", "n"),
    ];
    let json = json!({"orgId": 999, "actorName": "mallory", "tenantId": "theirs", "noteText": "n"});
    for response in every_encoding(&app, "/orgs/7/split", &pairs, json).await {
        assert_eq!(response.status(), 200, "{}", response.text());
        assert_eq!(response.json(), json!("7 None None n"));
    }
}

#[request]
pub struct OrgRef {
    #[serde(alias = "org")]
    pub org_id: Option<u32>,
}

#[request]
pub struct Touch {
    #[serde(flatten)]
    pub org: OrgRef,
}

#[request(form)]
pub struct TouchForm {
    #[serde(flatten)]
    pub org: OrgRef,
}

macro_rules! touch {
    ($name:ident, $request:ty, $path:literal) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = $request;
            type Response = String;

            fn configure(c: &mut Config<Self>) {
                c.post($path).allow_anonymous();
            }

            async fn handle(&self, r: $request) -> Result<String> {
                Ok(format!("{:?}", r.org.org_id))
            }
        }
    };
}

touch!(TouchJson, Touch, "/orgs/{org_id}/touch");
touch!(TouchFormed, TouchForm, "/orgs/{org_id}/touch-form");

#[tokio::test]
async fn an_alias_in_a_flattened_struct_cannot_erase_a_route_value() {
    let app = App::new()
        .without_discovery()
        .endpoint::<TouchJson>()
        .endpoint::<TouchFormed>();
    let app = TestApp::new(app).await;
    for (pairs, json) in [
        ([("org", "")], json!({"org": null})),
        ([("org", "999")], json!({"org": 999})),
    ] {
        for response in every_encoding(&app, "/orgs/7/touch", &pairs, json).await {
            assert_eq!(response.status(), 200, "{}", response.text());
            assert_eq!(response.json(), json!("Some(7)"));
        }
    }
}

#[dto]
pub struct Paging {
    #[serde(alias = "p")]
    pub page: Option<u32>,
}

#[request]
pub struct Named {
    pub name: String,
    #[query]
    #[serde(flatten)]
    pub paging: Paging,
}

#[endpoint]
pub struct NamedEndpoint;

impl Endpoint for NamedEndpoint {
    type Request = Named;
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.post("/named").allow_anonymous();
    }

    async fn handle(&self, r: Named) -> Result<String> {
        Ok(format!("{} {:?}", r.name, r.paging.page))
    }
}

#[tokio::test]
async fn a_flattened_query_field_takes_nothing_from_the_body() {
    let app = App::new().without_discovery().endpoint::<NamedEndpoint>();
    let app = TestApp::new(app).await;
    let body = json!({"name": "n", "p": 7, "page": 8, "other": "body"});
    let response = app.request(Method::POST, "/named").json(&body).send().await;
    assert_eq!(response.json(), json!("n None"), "{}", response.text());

    let response = app
        .request(Method::POST, "/named?p=2&other=query&name=query")
        .json(&body)
        .send()
        .await;
    assert_eq!(response.json(), json!("n Some(2)"), "{}", response.text());
}
