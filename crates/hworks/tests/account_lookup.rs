//! `App::users`: what a token or cookie allows is what its account allows now.
#![forbid(unsafe_code)]
#![cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]

use std::time::Duration;

use hworks::http::{HeaderName, HeaderValue, Method, StatusCode};
use hworks::prelude::*;
use hworks::{Authenticator, RequestHead, SignInScheme, Users};

mod databases;
use databases::on_every_database;

const SECRET: &str = "a-test-secret-that-is-long-enough-for-hs256";
const COOKIE_KEY: &str = "a-test-cookie-key-that-is-long-enough-too";
const PASSWORD: &str = "correct horse battery";
const HOUR: Duration = Duration::from_secs(3600);

mod entities {
    pub mod member {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "member")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            #[sea_orm(unique)]
            pub email: String,
            pub password_hash: Option<hworks::PasswordHash>,
            pub role: String,
            pub disabled: bool,
        }

        impl ActiveModelBehavior for ActiveModel {}

        impl hworks::UserEntity for Entity {
            const EMAIL: Column = Column::Email;
            const PASSWORD_HASH: Column = Column::PasswordHash;
            const ROLE: Column = Column::Role;
            const DISABLED: Column = Column::Disabled;

            fn principal(user: &Model, who: hworks::Principal) -> hworks::Principal {
                let who = who.role(&user.role);
                match user.role.as_str() {
                    "admin" => who.permission("members.edit").claim("staff", true),
                    _ => who,
                }
            }
        }
    }

    pub mod shared {
        use sea_orm::entity::prelude::*;

        #[sea_orm::model]
        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "shared_member")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            pub email: String,
            pub password_hash: Option<hworks::PasswordHash>,
            pub role: String,
            pub disabled: bool,
        }

        impl ActiveModelBehavior for ActiveModel {}

        impl hworks::UserEntity for Entity {
            const EMAIL: Column = Column::Email;
            const PASSWORD_HASH: Column = Column::PasswordHash;
            const ROLE: Column = Column::Role;
            const DISABLED: Column = Column::Disabled;
        }
    }
}
use entities::{member, shared};

#[response]
struct Caller {
    id: Option<String>,
    roles: Vec<String>,
    permissions: Vec<String>,
    staff: bool,
    expires: bool,
    shift: bool,
}

// Open to anyone, and tells who calls.
#[endpoint]
struct WhoAmI {
    caller: Option<Principal>,
}

impl Endpoint for WhoAmI {
    type Request = ();
    type Response = Caller;

    fn configure(c: &mut Config<Self>) {
        c.get("/who").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<Caller> {
        let caller = self.caller.as_ref();
        let has = |name| caller.is_some_and(|caller| caller.claim_value(name).is_some());
        Ok(Caller {
            id: caller.map(|caller| caller.id().to_owned()),
            roles: caller.map_or_else(Vec::new, |caller| caller.roles().to_vec()),
            permissions: caller.map_or_else(Vec::new, |caller| caller.permissions().to_vec()),
            staff: has("staff"),
            expires: has("exp"),
            shift: has("shift"),
        })
    }
}

macro_rules! guarded {
    ($name:ident, $path:literal, |$c:ident| $rule:expr) => {
        #[endpoint]
        struct $name;

        impl Endpoint for $name {
            type Request = ();
            type Response = NoContent;

            fn configure($c: &mut Config<Self>) {
                $c.get($path);
                let _ = $rule;
            }

            async fn handle(&self, _: ()) -> Result<NoContent> {
                Ok(NoContent)
            }
        }
    };
}
guarded!(ForMembers, "/members", |c| c);
guarded!(ForAdmins, "/admins", |c| c.roles(["admin"]));
guarded!(ForEditors, "/editors", |c| c.permissions(["members.edit"]));

fn app(database: &str) -> App {
    App::new()
        .without_discovery()
        .database(database)
        .sync_schema("account_lookup::entities::member")
        .jwt(Jwt::hs256(SECRET))
        .cookie_auth(CookieAuth::new(COOKIE_KEY).valid_for(HOUR))
        .users::<member::Entity>()
        .endpoint::<WhoAmI>()
        .endpoint::<ForMembers>()
        .endpoint::<ForAdmins>()
        .endpoint::<ForEditors>()
}

struct Running {
    app: TestApp,
    users: Users<member::Entity>,
}

// A header with a credential, as a client keeps it.
type Credential = (&'static str, String);

impl Running {
    async fn start(app: App) -> Self {
        let app = TestApp::new(app).await;
        let users = Users::from_services(app.services()).unwrap();
        Self { app, users }
    }

    async fn register(&self, email: &str, role: &str) -> member::Model {
        let row = member::ActiveModel {
            email: Set(email.to_owned()),
            role: Set(role.to_owned()),
            ..Default::default()
        };
        self.users.create(row, PASSWORD.to_owned()).await.unwrap()
    }

    fn token(&self, who: &Principal) -> Credential {
        let token = self.app.service::<Jwt>().issue(who, HOUR).unwrap();
        ("authorization", format!("Bearer {token}"))
    }

    async fn cookie(&self, who: &Principal) -> Credential {
        let signed_in = self.app.service::<CookieAuth>().sign_in(who, ());
        let head = hworks::http::Request::new(()).into_parts().0;
        let reply = hworks::Respond::respond(signed_in, &head).await.unwrap();
        let cookie = reply.headers()["set-cookie"].to_str().unwrap();
        ("cookie", cookie.split(';').next().unwrap().to_owned())
    }

    async fn status(&self, path: &str, (name, value): &Credential) -> StatusCode {
        let request = self.app.request(Method::GET, path).header(name, value);
        request.send().await.status()
    }

    async fn who(&self, (name, value): &Credential) -> hworks::serde_json::Value {
        let request = self.app.request(Method::GET, "/who").header(name, value);
        let response = request.send().await;
        assert_eq!(response.status(), 200, "{}", response.text());
        response.json()
    }
}

async fn a_change_of_the_account_counts_from_the_next_request(url: String) {
    let running = Running::start(app(&url)).await;
    let users = &running.users;
    let ben = running.register("ben@example.com", "admin").await;
    let bens = running.token(&users.principal(&ben).unwrap());

    for (email, by_cookie) in [("ann@example.com", false), ("amy@example.com", true)] {
        let ann = running.register(email, "admin").await;
        let who = users.principal(&ann).unwrap();
        let kept = match by_cookie {
            true => running.cookie(&who).await,
            false => running.token(&who),
        };
        for path in ["/members", "/admins", "/editors"] {
            assert_eq!(running.status(path, &kept).await, 204, "{path}");
        }

        let ann = users.set_role(&ann, "user").await.unwrap();
        assert_eq!(running.status("/members", &kept).await, 204);
        assert_eq!(running.status("/admins", &kept).await, 403, "demoted");
        assert_eq!(running.status("/editors", &kept).await, 403, "demoted");
        let said = running.who(&kept).await;
        assert_eq!(said["roles"], hworks::serde_json::json!(["user"]));
        assert_eq!(said["staff"], false, "a claim of the role that is gone");

        let ann = users.set_role(&ann, "admin").await.unwrap();
        assert_eq!(running.status("/admins", &kept).await, 204, "promoted");

        let ann = users.disable(&ann).await.unwrap();
        assert_eq!(running.status("/members", &kept).await, 401, "disabled");
        assert_eq!(running.status("/admins", &kept).await, 401, "disabled");
        assert!(running.who(&kept).await["id"].is_null(), "disabled");

        let ann = users.enable(&ann).await.unwrap();
        assert_eq!(running.status("/admins", &kept).await, 204, "enabled");
        users.delete(&ann).await.unwrap();
        assert_eq!(running.status("/members", &kept).await, 401, "deleted");
    }

    assert_eq!(running.status("/admins", &bens).await, 204, "someone else");
}
on_every_database!(a_change_of_the_account_counts_from_the_next_request);

async fn only_the_account_says_what_a_caller_may_do(url: String) {
    let running = Running::start(app(&url)).await;
    let ann = running.register("ann@example.com", "user").await;

    // More than the account has, as after a change of what `UserEntity::principal` gives.
    let more = Principal::new(ann.id)
        .role("user")
        .role("admin")
        .permission("members.edit")
        .claim("staff", true)
        .claim("shift", "night");
    for kept in [running.token(&more), running.cookie(&more).await] {
        assert_eq!(running.status("/members", &kept).await, 204);
        assert_eq!(running.status("/admins", &kept).await, 403);
        assert_eq!(running.status("/editors", &kept).await, 403);
        let said = running.who(&kept).await;
        let expected = hworks::serde_json::json!({
            "id": ann.id.to_string(), "roles": ["user"], "permissions": [],
            "staff": false, "expires": true, "shift": false,
        });
        assert_eq!(said, expected);
    }

    // No such account, and an id that no row can have.
    for stranger in ["999999", "billing", ""] {
        let who = Principal::new(stranger).role("admin");
        for kept in [running.token(&who), running.cookie(&who).await] {
            let status = running.status("/members", &kept).await;
            assert_eq!(status, 401, "{stranger:?}");
        }
    }
}
on_every_database!(only_the_account_says_what_a_caller_may_do);

async fn nobody_gets_in_when_the_accounts_cannot_be_read(url: String) {
    let running = Running::start(app(&url)).await;
    let ann = running.register("ann@example.com", "admin").await;
    let kept = running.token(&running.users.principal(&ann).unwrap());
    let db = running.app.service::<Db>();
    db.execute_unprepared("DROP TABLE member").await.unwrap();

    for path in ["/members", "/admins", "/who"] {
        assert_eq!(running.status(path, &kept).await, 500, "{path}");
    }
    // Without a credential there is nothing to read.
    let res = running.app.call::<WhoAmI>(()).await;
    assert_eq!(res.status(), 200);
}
on_every_database!(nobody_gets_in_when_the_accounts_cannot_be_read);

// Callers known by a key, who are not in the table.
struct Keys {
    users: bool,
}

impl Authenticator for Keys {
    const HEADER: &'static str = "x-key";

    fn scheme(&self) -> SignInScheme {
        SignInScheme::Custom("key".to_owned())
    }

    fn applies(&self, head: &RequestHead) -> bool {
        head.headers.contains_key("x-key")
    }

    async fn authenticate(&self, head: &RequestHead) -> Result<Option<Principal>> {
        let id = head.headers["x-key"].to_str().unwrap_or_default();
        Ok(Some(Principal::new(id).role("admin")))
    }

    fn signs_in_users(&self) -> bool {
        self.users
    }

    fn test_header(&self, _: &Principal) -> Option<(HeaderName, HeaderValue)> {
        None
    }
}

async fn a_sign_in_of_ones_own_is_looked_up_only_when_it_says_so(url: String) {
    for users in [false, true] {
        let running = Running::start(app(&url).authenticator(Keys { users })).await;
        let email = format!("ann-{users}@example.com");
        let ann = running.register(&email, "user").await;

        let service = ("x-key", "billing".to_owned());
        let expected = if users { 401 } else { 204 };
        assert_eq!(running.status("/admins", &service).await, expected);
        let account = ("x-key", ann.id.to_string());
        let expected = if users { 403 } else { 204 };
        assert_eq!(running.status("/admins", &account).await, expected);
    }
}
on_every_database!(a_sign_in_of_ones_own_is_looked_up_only_when_it_says_so);

async fn a_test_calls_as_any_user_without_an_account(url: String) {
    let running = Running::start(app(&url)).await;
    let nobody = Principal::new("nobody").role("admin");

    let as_nobody = running.app.as_user(nobody.clone());
    assert_eq!(as_nobody.call::<ForAdmins>(()).await.status(), 204);

    // A credential that the test sends itself is a client's.
    let (name, value) = running.token(&nobody);
    let request = as_nobody
        .request(Method::GET, "/admins")
        .header(name, value);
    assert_eq!(request.send().await.status(), 401);
}
on_every_database!(a_test_calls_as_any_user_without_an_account);

#[tokio::test]
async fn a_lookup_that_cannot_work_is_refused_at_start() {
    let bare = || App::new().without_discovery();
    let problems = |app: App| app.assemble().problems().to_vec();

    assert_eq!(
        problems(bare().jwt(Jwt::hs256(SECRET)).users::<member::Entity>()),
        ["App::users reads a table: add App::database(..)"]
    );
    let stored = || bare().database("sqlite::memory:");
    assert_eq!(
        problems(stored().jwt(Jwt::hs256(SECRET)).users::<shared::Entity>()),
        [
            "App::users: `email` of the table `shared_member` is not unique: put \
             #[sea_orm(unique)] on the field, so that no two accounts have one address"
        ]
    );
    // The last call counts.
    let twice = stored()
        .jwt(Jwt::hs256(SECRET))
        .users::<shared::Entity>()
        .users::<member::Entity>();
    assert_eq!(problems(twice), Vec::<String>::new());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_lookup_with_nobody_to_look_up_is_refused_at_start() {
    let app = || {
        App::new()
            .without_discovery()
            .database("sqlite::memory:")
            .users::<member::Entity>()
    };
    let options = || hworks::StartOptions {
        background: false,
        testing: true,
    };
    for app in [app(), app().authenticator(Keys { users: false })] {
        let Err(error) = app.assemble().start(options()).await else {
            panic!("it started");
        };
        let said = error.to_string();
        assert!(said.contains("App::users has nobody to look up"), "{said}");
    }
    let own = app().authenticator(Keys { users: true });
    assert!(own.assemble().start(options()).await.is_ok());
}
