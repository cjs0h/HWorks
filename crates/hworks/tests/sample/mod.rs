// The sample application of the OpenAPI tests, also read by the client generator's tests.

use std::time::Duration;

use hworks::axum::response::IntoResponse;
use hworks::axum::routing::get;
use hworks::http::{Method, StatusCode};
use hworks::prelude::*;

#[dto]
#[derive(Clone)]
pub enum Role {
    Admin,
    Member,
}

#[dto]
#[derive(Clone)]
pub struct Address {
    pub city: String,
    pub zip: Option<String>,
}

#[response]
pub struct User {
    pub id: u64,
    pub name: String,
    pub role: Role,
    pub address: Option<Address>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nicknames: Vec<String>,
}

pub fn user(id: u64) -> User {
    User {
        id,
        name: "Ann".to_owned(),
        role: Role::Member,
        address: Some(Address {
            city: "Oslo".to_owned(),
            zip: None,
        }),
        nicknames: Vec::new(),
    }
}

macro_rules! endpoint {
    (
        $name:ident, $request:ty => $response:ty,
        |$c:ident| $configure:expr,
        |$req:pat_param| $handle:expr
    ) => {
        #[endpoint]
        pub struct $name;

        impl Endpoint for $name {
            type Request = $request;
            type Response = $response;

            fn configure($c: &mut Config<Self>) {
                $configure;
            }

            async fn handle(&self, $req: $request) -> Result<$response> {
                $handle
            }
        }
    };
}

#[request]
pub struct CreateUserRequest {
    #[validate(length(min = 2, max = 50))]
    pub name: String,
    #[validate(email)]
    pub email: String,
    pub role: Option<Role>,
    pub address: Option<Address>,
}

endpoint!(
    CreateUser,
    CreateUserRequest => Created<User>,
    |c| c
        .post("/users")
        .roles(["admin"])
        .summary("Create a user")
        .description("Adds a user to the directory.")
        .responds(409, "The email is taken"),
    |_| Ok(Created::at("/users/1", user(1)))
);

#[request]
pub struct ListUsersRequest {
    pub page: Option<u32>,
    #[serde(default)]
    pub tag: Vec<String>,
    pub role: Option<Role>,
    pub active: bool,
}

endpoint!(
    ListUsers,
    ListUsersRequest => Vec<User>,
    |c| c.get("/users"),
    |_| Ok(vec![user(1)])
);

#[request]
#[serde(rename_all = "camelCase")]
pub struct GetUserRequest {
    pub id: u64,
    #[header("x-tenant-id")]
    pub tenant_id: String,
    #[claim("sub")]
    pub caller_id: String,
    pub include_deleted: Option<bool>,
}

endpoint!(
    GetUser,
    GetUserRequest => User,
    |c| c.get("/users/{id}").responds(404, "No such user"),
    |req| Ok(user(req.id))
);

#[request]
#[serde(rename_all = "camelCase")]
pub struct UpdateUserRequest {
    pub id: u64,
    #[query]
    pub dry_run: Option<bool>,
    #[header("x-request-id")]
    pub request_id: Option<String>,
    pub display_name: Option<String>,
    pub address: Option<Address>,
}

endpoint!(
    UpdateUser,
    UpdateUserRequest => User,
    |c| c.put("/users/{id}"),
    |req| Ok(user(req.id))
);

#[request]
pub struct DeleteUserRequest {
    pub id: u64,
}

endpoint!(
    DeleteUser,
    DeleteUserRequest => NoContent,
    |c| c.delete("/users/{id}").permissions(["users:write"]),
    |_| Ok(NoContent)
);

#[request]
#[serde(rename_all = "camelCase")]
pub struct ListMembersRequest {
    pub org_id: u64,
}

endpoint!(
    ListMembers,
    ListMembersRequest => Vec<User>,
    |c| c
        .get("/orgs/{org_id}/members")
        .throttle(60, Duration::from_secs(60)),
    |_| Ok(Vec::new())
);

#[request]
pub struct LoginRequest {
    pub email: String,
    pub password: String,
}

#[response]
pub struct Token {
    pub token: String,
}

fn token() -> Result<Token> {
    Ok(Token {
        token: "t".to_owned(),
    })
}

endpoint!(
    Login,
    LoginRequest => Token,
    |c| c.post("/login").allow_anonymous().tag("auth"),
    |_| token()
);

endpoint!(
    Health,
    () => String,
    |c| c.get("/health").allow_anonymous(),
    |()| Ok("ok".to_owned())
);

#[request]
pub struct PlaceOrderRequest {
    pub item: String,
    pub quantity: u32,
}

#[response]
pub struct Order {
    pub id: u64,
}

endpoint!(
    PlaceOrder,
    PlaceOrderRequest => Accepted<Order>,
    |c| c.post("/orders").idempotent(),
    |_| Ok(Accepted(Order { id: 1 }))
);

#[request]
pub struct WatchPricesRequest {
    pub symbol: String,
}

#[response]
pub struct PriceTick {
    pub symbol: String,
    pub price: f64,
}

endpoint!(
    WatchPrices,
    WatchPricesRequest => EventStream<PriceTick>,
    |c| c.get("/prices/{symbol}/stream"),
    |_| Ok(EventStream::new("price", |_| async { Ok(()) }))
);

#[request]
pub struct DownloadFileRequest {
    pub path: String,
}

endpoint!(
    DownloadFile,
    DownloadFileRequest => FileResponse,
    |c| c.get("/files/{*path}"),
    |_| Ok(FileResponse::bytes("", "application/octet-stream"))
);

endpoint!(
    Redirect,
    () => Raw,
    |c| c
        .get("/go")
        .allow_anonymous()
        .responds(302, "Goes elsewhere"),
    |()| Ok(Raw::new(StatusCode::OK.into_response()))
);

macro_rules! report {
    ($name:ident, |$c:ident| $configure:expr) => {
        endpoint!(
            $name,
            () => String,
            |$c| {
                $configure;
                $c.allow_anonymous();
            },
            |()| Ok(stringify!($name).to_owned())
        );
    };
}

report!(ReportsV1, |c| c.get("/reports").version(1));
report!(ReportsV2, |c| c.get("/reports").version(2).deprecate_at(3));
report!(StatsV1, |c| c.get("/stats").version(1));
report!(StatsV3, |c| c.get("/stats").version(3));

#[dto]
#[serde(tag = "kind")]
pub enum Action {
    Resize { width: u32 },
    Rename { name: String },
}

#[request]
pub struct RunActionRequest {
    pub id: u64,
    #[serde(flatten)]
    pub action: Action,
}

endpoint!(
    RunAction,
    RunActionRequest => NoContent,
    |c| c.post("/images/{id}/actions"),
    |_req| Ok(NoContent)
);

#[request(form)]
pub struct SignUpRequest {
    pub name: String,
    pub age: Option<u32>,
    pub news: Option<bool>,
}

endpoint!(
    SignUp,
    SignUpRequest => Token,
    |c| c.post("/signup").allow_anonymous(),
    |_| token()
);

#[dto]
pub struct ImageMeta {
    pub width: u32,
}

#[request(form)]
pub struct UploadAvatarRequest {
    pub id: u64,
    pub caption: Option<String>,
    pub image: UploadedFile,
    pub thumbnail: Option<UploadedFile>,
    pub extras: Vec<UploadedFile>,
    pub meta: Option<ImageMeta>,
}

endpoint!(
    UploadAvatar,
    UploadAvatarRequest => NoContent,
    |c| c.post("/users/{id}/avatar"),
    |_| Ok(NoContent)
);

#[request(form)]
pub struct ImportRowsRequest {
    pub upload: UploadStream,
}

endpoint!(
    ImportRows,
    ImportRowsRequest => NoContent,
    |c| c.post("/imports"),
    |_| Ok(NoContent)
);

// Everything but the form endpoints, which only the document needs.
pub fn app() -> App {
    App::new()
        .without_discovery()
        .openapi("Sample API", "1.0.0")
        .openapi_release("release-1", 1)
        .openapi_release("release-2", 2)
        .jwt(Jwt::hs256("a-secret-for-tests-that-is-long-enough"))
        .cookie_auth(
            CookieAuth::new("a-cookie-key-for-tests-that-is-long-enough")
                .valid_for(Duration::from_secs(600)),
        )
        .route(Method::GET, "/internal/ping", |_| get(|| async { "pong" }))
        .endpoint::<CreateUser>()
        .endpoint::<ListUsers>()
        .endpoint::<GetUser>()
        .endpoint::<UpdateUser>()
        .endpoint::<DeleteUser>()
        .endpoint::<ListMembers>()
        .endpoint::<Login>()
        .endpoint::<Health>()
        .endpoint::<PlaceOrder>()
        .endpoint::<WatchPrices>()
        .endpoint::<DownloadFile>()
        .endpoint::<Redirect>()
        .endpoint::<ReportsV1>()
        .endpoint::<ReportsV2>()
        .endpoint::<StatsV1>()
        .endpoint::<StatsV3>()
        .endpoint::<RunAction>()
}

pub fn app_with_forms() -> App {
    app()
        .endpoint::<SignUp>()
        .endpoint::<UploadAvatar>()
        .endpoint::<ImportRows>()
}
