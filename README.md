# HWorks

[![Build status](https://github.com/cjs0h/HWorks/actions/workflows/ci.yml/badge.svg?branch=master)](https://github.com/cjs0h/HWorks/actions/workflows/ci.yml?query=branch%3Amaster)
[![GitHub stars](https://img.shields.io/github/stars/cjs0h/HWorks)](https://github.com/cjs0h/HWorks)

HWorks is a web framework for Rust, built on axum and tokio. Every endpoint is one type with its own request and response (the REPR pattern: request, endpoint, response). It is inspired by [FastEndpoints](https://fast-endpoints.com/) for .NET. It includes validation, authentication, a database layer, job queues, OpenAPI and a test helper.

**Website and documentation: [hworks.dev](https://hworks.dev/)**. New here? [Get started](https://hworks.dev/docs/get-started/), or follow the [tutorial](https://hworks.dev/docs/tutorial/).

Status: version 0.3, on [crates.io](https://crates.io/crates/hworks). Before 1.0, a new minor version can change the API. Requires Rust 1.98 or newer, and a C compiler, because two of its dependencies compile C code.

## A first endpoint

One feature is one file: the request, the response, the endpoint and its tests. This is `src/features/greet.rs`:

```rust
use hworks::prelude::*;

#[request]
pub struct GreetRequest {
    #[validate(length(min = 1, max = 50))]
    pub name: String,
}

#[response]
pub struct Greeting {
    pub message: String,
}

#[endpoint]
pub struct Greet;

impl Endpoint for Greet {
    type Request = GreetRequest;
    type Response = Greeting;

    fn configure(c: &mut Config<Self>) {
        c.post("/greetings")
            .allow_anonymous()
            .summary("Greet someone");
    }

    async fn handle(&self, req: GreetRequest) -> Result<Greeting> {
        let message = format!("Hello, {}!", req.name);
        Ok(Greeting { message })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn greets_by_name() {
        let app = TestApp::new(crate::app()).await;
        let request = |name: &str| GreetRequest { name: name.into() };

        let res = app.call::<Greet>(request("Ann")).await;
        assert_eq!(res.status(), 200);
        assert_eq!(res.body().message, "Hello, Ann!");

        let res = app.call::<Greet>(request("")).await;
        assert_eq!(res.status(), 400);
    }
}
```

`src/features/mod.rs` holds `pub mod greet;`, and `src/main.rs` starts the application:

```rust
#![forbid(unsafe_code)]

use hworks::prelude::*;

mod features;

pub fn app() -> App {
    App::new().openapi("Greeter", "0.1.0")
}

#[tokio::main]
async fn main() -> Result<(), hworks::StartupError> {
    app().serve("127.0.0.1:3000").await
}
```

The dependencies:

```toml
[dependencies]
hworks = "0.3"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

There is no route table to add the endpoint to, no extractors, no OpenAPI entry to write and no call to a validator. The attributes register the endpoint, the request type says where each field comes from and what rules it has, and the document at `/openapi.json` (with a viewer at `/docs`) is built from the same types. A request that breaks a rule never reaches `handle`:

```json
{"type":"about:blank","title":"One or more fields are invalid","status":400,"code":"validation_failed","errors":{"name":["must be at least 1 character long"]}}
```

## Getting started

Install the `cargo hworks` command:

```sh
cargo install cargo-hworks
```

Then create a project, test it and run it:

```sh
cargo hworks new shelf
cd shelf
cargo test
cargo run
```

`new` writes a project that uses SQLite (`--db postgres` or `--db mysql` for another database, on which its tests then run too), with one entity, one open endpoint (`GET /notes`) and its test. `cargo run` serves on `127.0.0.1:3000` and creates `app.db` in the project folder:

```sh
curl http://127.0.0.1:3000/notes
```

Add a resource: an entity with endpoints to create, get, list, update and delete it, each with tests. Its `id` is an `i32` unless you say `--id bigint`, `smallint`, `uuid` or `string`, and the commands follow the ids and types of entities you write yourself.

```sh
cargo hworks make resource Book title:string pages:int
export JWT_SECRET=$(openssl rand -hex 32)
cargo test
cargo run
```

The new endpoints need a signed-in caller, so the generator adds `.jwt(Jwt::hs256(Env("JWT_SECRET")))` to the application. From now on it does not start without `JWT_SECRET`, at least 32 bytes. The tests set their own, in `test_app()`. To have something that signs users in, add accounts (register, sign in, refresh, sign out, who am I, change password):

```sh
cargo hworks make auth
```

The command also lists routes, writes the OpenAPI document and generates a TypeScript client:

```sh
cargo hworks routes
cargo hworks client typescript --out web/api.ts
```

[docs/cli.md](docs/cli.md) is the full guide to the command.

## Features

| Feature | What it does | API |
|---|---|---|
| Request binding | Fills one struct from the route, query string, headers, token claims and a JSON or form body | `#[request]`, `#[query]`, `#[header("..")]`, `#[claim("..")]` |
| Validation | Checks rules on fields before `handle` runs | `#[validate(..)]` |
| Responses and errors | Typed responses; errors as problem details (`application/problem+json`), or in a shape of your own | `#[response]`, `Created`, `Accepted`, `NoContent`, `ApiError`, `App::map_error`, `App::error_body` |
| Sign-in | JWT bearer tokens, encrypted sign-in cookies, rotating refresh tokens, or your own scheme, and which of them an endpoint takes | `App::jwt`, `App::cookie_auth`, `App::refresh_tokens`, `App::authenticator`, `Config::sign_in_by` |
| User store | Accounts in a table of your own, with argon2id password hashing, sign-in, refresh, roles and disabling; takes the bcrypt hashes of an older application | `App::users`, `Users`, `UserEntity`, `Passwords` |
| Tokens of your own | Random tokens for sessions, API keys and links, and the hash to store and find them by | `RandomToken`, `TokenHash` |
| Authorization | Roles, permissions and policy functions on each endpoint | `c.roles`, `c.permissions`, `c.policy`, `Principal` |
| Several organisations | Completes the signed-in caller for each request, such as with the organisation they work in and their role there | `App::caller_processor`, `CallerProcessor` |
| Endpoint groups | One place for what endpoints share: a route prefix, access rules, rate limits, processors, tags | `EndpointGroup`, `c.group`, `c.prefix` |
| Services | Dependency injection by type, into fields | `App::service`, `App::service_with`, `#[service]` |
| Processors | Code before and after `handle`, per endpoint or global | `#[processor]`, `c.pre_processor`, `c.post_processor` |
| Mappers | Turn requests into entities and entities into responses | `#[mapper]`, `ToEntity`, `FromEntity` |
| Response caching | Sets `Cache-Control` and `Vary`; nothing is stored on the server | `c.cache`, `c.cache_with` |
| Stored responses | Keeps the answers of GET endpoints on the server, for each caller unless shared, and evicts them by tag | `c.output_cache`, `c.output_cache_with` |
| Cache service | Keeps values under keys, with lifetimes and tags, in memory or in your own store | `Cache`, `App::cache_storage` |
| CORS | Lets the origins you name call the API from a browser and answers preflights | `App::cors`, `Cors` |
| Rate limiting | Limits calls per client address, header value or claim of the caller, such as their organisation | `c.throttle`, `c.throttle_by_header`, `c.throttle_by_claim` |
| Versioning | Versions in the path, deprecation, one OpenAPI document per release | `c.version`, `c.deprecate_at`, `App::openapi_release` |
| Idempotency | Replays the first answer for a repeated `Idempotency-Key` | `c.idempotent` |
| Server-sent events | A typed event stream as a response | `EventStream<T>` |
| Forms and files | Uploads in memory or streamed; a file as the whole body; files sent back | `#[request(form)]`, `UploadedFile`, `UploadStream`, `RawBody`, `FileResponse` |
| Command bus | One handler per command, optional middleware, streamed results | `#[command]`, `#[command_handler]`, `Bus::send` |
| Event bus | Any number of handlers per event, in process | `#[event]`, `#[event_handler]`, `Bus::publish` |
| Job queues | Commands run later, with retries; kept in the database if there is one | `Jobs::enqueue`, `Jobs::enqueue_in`, `App::jobs` |
| Remote calls | Commands and events between applications (feature `remote`) | `App::remote_server`, `App::remote` |
| Database | SeaORM 2 on SQLite, PostgreSQL, MySQL or MariaDB, with migrations or schema sync | `App::database`, `Db`, `App::migrations`, `App::sync_schema` |
| TLS | Serves HTTPS, and can ask clients for certificates to sign in with (feature `tls-aws-lc-rs`) | `App::tls`, `Tls`, `ClientCertificate` |
| OpenAPI | An OpenAPI 3.1 document and a viewer | `App::openapi` |
| TypeScript client | A typed client generated from the document | `cargo hworks client typescript` |
| Testing | Calls the application in process, with a chosen user, fake handlers and job runs, on a new database of your own server for each test | `TestApp`, `App::test_database` |
| Generators | Projects, endpoints, entities, resources, migrations, handlers and more | `cargo hworks new`, `add`, `make` |

The database layer is turned on by the `sqlite`, `postgres` or `mysql` feature of the `hworks` crate (`mysql` also covers MariaDB). A project from `cargo hworks new` has it already. To add it to one of your own:

```sh
cargo add hworks --features sqlite
```

Three more features add types of PostgreSQL: `ipnetwork` (`inet`), `mac_address` (`macaddr`) and `pgvector` (`vector`).

## Usage examples

### Validation with your own rule

A rule of your own is a function, named in `custom`:

```rust
use hworks::ValidationError;
use hworks::prelude::*;

#[request]
pub struct SignupRequest {
    #[validate(length(min = 3, max = 20), custom(function = no_spaces))]
    pub username: String,
    #[validate(range(min = 13, max = 130))]
    pub age: u32,
}

fn no_spaces(text: &str) -> Result<(), ValidationError> {
    if text.contains(char::is_whitespace) {
        let mut error = ValidationError::new("no_spaces");
        error.message = Some("may not contain spaces".into());
        return Err(error);
    }
    Ok(())
}
```

For a check that needs `handle`, such as a username that is already taken, return an error: `Err(ApiError::conflict("the username is taken"))` or `Err(ApiError::invalid("username", "is reserved"))`.

### Errors in a shape of your own

Every error has a `code` that a client can compare. It comes from the status, such as `not_found` or `conflict`, and is `validation_failed` when fields are named. An error can say its own: `ApiError::conflict("the username is taken").with_code("username_taken")`.

Errors are problem details. For clients that expect another shape, give `error_body` a function that makes it:

```rust
use hworks::prelude::*;

#[response]
pub struct ErrorBody {
    pub error: ErrorInfo,
}

#[dto]
pub struct ErrorInfo {
    pub code: String,
    pub message: String,
}

pub fn app() -> App {
    App::new().error_body(|problem: Problem| ErrorBody {
        error: ErrorInfo {
            code: problem.code,
            message: problem.detail.unwrap_or(problem.title),
        },
    })
}
```

```json
{"error":{"code":"username_taken","message":"the username is taken"}}
```

Every error of the application has this shape, including a 404 for an unknown path and a 401. The body is sent as `application/json`, and the OpenAPI document and the TypeScript client describe it. The function gets what the client may see: the cause of a 500 is not in it. The messages of each field are in `problem.errors`. In a test, `res.problem()` still gives the `Problem`.

### Policies that many endpoints share

A group is a type whose `configure` takes the same settings as that of an endpoint. Each member names it, and gets all of them:

```rust
use std::time::Duration;

use hworks::prelude::*;

pub struct Admin;

impl EndpointGroup for Admin {
    fn configure<E: Endpoint>(c: &mut Config<E>) {
        c.prefix("/admin")
            .roles(["admin"])
            .throttle(60, Duration::from_secs(60))
            .tag("Administration")
            .post_processor::<Audit>();
    }
}

#[processor]
pub struct Audit {
    caller: Principal,
}

impl<E: Endpoint> PostProcessor<E> for Audit {
    async fn run(&self, ctx: &mut PostContext<'_, E>) -> Result<()> {
        let (caller, ok) = (self.caller.id(), ctx.result.is_ok());
        hworks::tracing::info!(caller, ok, route = ctx.route(), "administration");
        Ok(())
    }
}

#[request]
pub struct CloseAccountRequest {
    pub id: i32,
}

#[endpoint]
pub struct CloseAccount;

impl Endpoint for CloseAccount {
    type Request = CloseAccountRequest;
    type Response = NoContent;

    // DELETE /admin/accounts/{id}, for callers with the role and the permission.
    fn configure(c: &mut Config<Self>) {
        c.group::<Admin>()
            .delete("/accounts/{id}")
            .permissions(["accounts.close"]);
    }

    async fn handle(&self, _: CloseAccountRequest) -> Result<NoContent> {
        Ok(NoContent)
    }
}
```

- Prefixes, tags, documented responses, processors and access rules add up. An endpoint can add an access rule to those of its group, and cannot lift one: `allow_anonymous()` in a group with a rule stops the application from starting.
- `allow_anonymous()` in a group opens every member to everyone. A member closes itself again with an access rule, or with `require_sign_in()` when any signed-in caller will do, and the others stay open.
- When a group and its member both call `sign_in_by`, only the ways to sign in that both name are left.
- Of any other setting, such as `throttle`, `max_body` or `version`, the endpoint's own value counts, then that of the innermost group. It does not matter where in `configure` the group is named.
- A group joins another one with `c.group` in its own `configure`. The pre-processors of the outer one run first, and its post-processors last.
- A rate limit counts for each endpoint by itself, not for the group together.

An endpoint is in a group only if it says so. To have the application refuse to start when one was forgotten, add a check:

```rust
pub fn app() -> App {
    App::new()
        .jwt(Jwt::hs256(Env("JWT_SECRET")))
        .check(|model, problems| {
            for endpoint in model.endpoints() {
                if endpoint.route.starts_with("/admin") && !endpoint.in_group::<Admin>() {
                    let name = &endpoint.name;
                    problems.push(format!("`{name}` has to be in the group `Admin`"));
                }
            }
        })
}
```

`cargo hworks make group Admin --roles admin` writes a group with a test, and `cargo hworks add accounts/close --in-group Admin` an endpoint in it.

What holds for every endpoint needs no group: `App::global_pre_processor`, `App::global_post_processor`, `App::layer`, and the sign-in that every endpoint asks for by default.

### Accounts and sign-in

`Users` keeps accounts in a table of your own and hashes their passwords. The entity implements `UserEntity` by naming four columns. The address column has to be unique.

```rust
use hworks::sea_orm;
use hworks::sea_orm::entity::prelude::*;
use hworks::{PasswordHash, UserEntity};

pub type Users = hworks::Users<Entity>;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "user")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    #[sea_orm(unique)]
    pub email: String,
    pub password_hash: Option<PasswordHash>,
    pub role: String,
    pub disabled: bool,
}

impl ActiveModelBehavior for ActiveModel {}

impl UserEntity for Entity {
    const EMAIL: Column = Column::Email;
    const PASSWORD_HASH: Column = Column::PasswordHash;
    const ROLE: Column = Column::Role;
    const DISABLED: Column = Column::Disabled;
}
```

An endpoint signs in with `verify` and `users.issue`. `verify` gives `None` for an unknown address, a wrong password and a disabled account alike. The application needs `.database(..)`, `.jwt(..)`, `.refresh_tokens(..)` and `.users::<user::Entity>()`.

```rust
use std::time::Duration;

use hworks::prelude::*;

use crate::entities::user::Users;

#[request]
pub struct LoginRequest {
    #[serde(deserialize_with = "hworks::trimmed_lowercase")]
    #[validate(email, length(max = 254))]
    pub email: String,
    #[validate(length(min = 1, max = 128))]
    pub password: String,
}

#[endpoint]
pub struct Login {
    users: Users,
    tokens: Tokens,
}

impl Endpoint for Login {
    type Request = LoginRequest;
    type Response = TokenPair;

    fn configure(c: &mut Config<Self>) {
        c.post("/auth/login")
            .allow_anonymous()
            .throttle(10, Duration::from_secs(60));
    }

    async fn handle(&self, req: LoginRequest) -> Result<TokenPair> {
        let Some(user) = self.users.verify(&req.email, req.password).await? else {
            return Err(ApiError::unauthorized());
        };
        self.users.issue(&self.tokens, &user).await
    }
}
```

`cargo hworks make auth` writes all of this, with endpoints to register, refresh, sign out on one device or on all, change the password and read your own account.

An access token goes on working until it expires, also after a sign-out. To end it together with its sign-in, call `sign_out_at_once`, as `make auth` does:

```rust
RefreshTokens::new()
    .access_valid_for(Duration::from_secs(15 * 60))
    .refresh_valid_for(Duration::from_secs(7 * 24 * 60 * 60))
    .sign_out_at_once()
```

`tokens.end_sign_in(&request)` ends the one sign-in that a refresh token is of, which is signing out on this device, and `tokens.revoke(user_id)` ends all of the user's. HWorks then looks the sign-in up for each request with a token, one read by an index. An event stream that is open goes on, and so does a sign-in cookie, which is not kept anywhere.

### API keys beside tokens

An application can sign callers in in several ways, and an endpoint says which it takes. Here partners send a key, and reach only the endpoints made for them. `api_key` is an ordinary SeaORM entity with a unique `token_hash: TokenHash`.

```rust
use hworks::prelude::*;
use hworks::{Authenticator, RequestHead, SignInScheme, TokenHash};

use crate::entities::api_key;

pub struct ApiKeys {
    db: Db,
}

impl Authenticator for ApiKeys {
    const HEADER: &'static str = "x-api-key";
    // A key opens an endpoint only when that names `ApiKeys`.
    const ONLY_WHERE_NAMED: bool = true;

    fn scheme(&self) -> SignInScheme {
        SignInScheme::Custom("api-key".into())
    }

    fn applies(&self, head: &RequestHead) -> bool {
        head.headers.contains_key(Self::HEADER)
    }

    async fn authenticate(&self, head: &RequestHead) -> Result<Option<Principal>> {
        let key = head.headers.get(Self::HEADER);
        let Some(key) = key.and_then(|key| key.to_str().ok()) else {
            return Ok(None);
        };
        let row = api_key::Entity::find()
            .filter(api_key::Column::TokenHash.eq(TokenHash::of(key)))
            .one(&self.db)
            .await?;
        Ok(row.map(|row| Principal::new(format!("partner-{}", row.partner_id))))
    }
}

pub struct Partners;

impl EndpointGroup for Partners {
    fn configure<E: Endpoint>(c: &mut Config<E>) {
        c.prefix("/partners").sign_in_by::<ApiKeys>();
    }
}

pub fn app() -> App {
    App::new()
        .database(Env("DATABASE_URL"))
        .jwt(Jwt::hs256(Env("JWT_SECRET")))
        .authenticator_with(SignInScheme::Custom("api-key".into()), |startup| {
            Ok(ApiKeys { db: startup.get()? })
        })
}
```

- An endpoint that names nothing takes every way to sign in that is not `ONLY_WHERE_NAMED`. A new endpoint is therefore closed to the partners until it says otherwise.
- Call `sign_in_by` again to take another kind too: `c.sign_in_by::<Jwt>().sign_in_by::<ApiKeys>()`. `Jwt` and `CookieAuth` stand for the built-in ones.
- A credential of a kind that the endpoint does not take counts for nothing, also beside one that it takes.
- The OpenAPI document lists for each endpoint what it takes, and the TypeScript client sends nothing else.
- The application does not start when an endpoint names a way to sign in that it does not have, or when none is left.

### Callers who work in several organisations

A user can be an owner in one organisation and a member of another. Which one a request is about is not in the account, so a caller processor adds it. It runs after sign-in and before the access rules, for every request that is signed in. `membership` is an ordinary SeaORM entity.

```rust
use hworks::prelude::*;

use crate::entities::membership;

#[processor]
pub struct ActiveOrg {
    db: Db,
}

impl CallerProcessor for ActiveOrg {
    const HEADER: &'static str = "x-org-id";

    async fn run(&self, who: Principal, ctx: CallerContext<'_>) -> Result<Principal> {
        let Some(org) = ctx.header(Self::HEADER) else {
            return Ok(who);
        };
        let (Ok(user), Ok(org)) = (who.id().parse::<i32>(), org.parse::<i32>()) else {
            return Err(ApiError::forbidden());
        };
        // The client names the organisation, so look up whether the caller is in it.
        let member = membership::Entity::find()
            .filter(membership::Column::UserId.eq(user))
            .filter(membership::Column::OrgId.eq(org))
            .one(&self.db)
            .await?;
        let member = member.ok_or_else(ApiError::forbidden)?;
        Ok(who.claim("org", org).role(member.role))
    }
}
```

```rust
App::new()
    .users::<user::Entity>()
    .caller_processor::<ActiveOrg>()
```

An endpoint then takes the organisation like any other claim, and a caller without one gets a 403:

```rust
use std::time::Duration;

use hworks::prelude::*;

#[request]
pub struct CloseBooksRequest {
    #[claim("org")]
    pub org: i32,
    pub year: i32,
}

#[endpoint]
pub struct CloseBooks;

impl Endpoint for CloseBooks {
    type Request = CloseBooksRequest;
    type Response = NoContent;

    // For owners of the organisation, whose members have 100 calls a minute together.
    fn configure(c: &mut Config<Self>) {
        c.post("/books/close")
            .roles(["owner"])
            .throttle_by_claim("org", 100, Duration::from_secs(60));
    }

    async fn handle(&self, req: CloseBooksRequest) -> Result<NoContent> {
        hworks::tracing::info!(org = req.org, year = req.year, "books closed");
        Ok(NoContent)
    }
}
```

- The claim also keeps answers apart: what `output_cache` or `idempotent` stored for a caller in one organisation is not given to the same caller in another. Without it, both are the same caller.
- `HEADER` puts the header into the OpenAPI document, the headers that CORS allows, the `Vary` of cached responses and the `keys` of the TypeScript client.
- The roles of the account stay on the caller. Give the roles within an organisation names of their own, or an `admin` of one organisation passes for an `admin` of the application.
- HWorks does not add the organisation to your queries. Filter by it in each one, or have the database do it, as PostgreSQL does with row-level security.
- `throttle_by_claim` counts after sign-in and the access rules, so that nobody else can use up the calls of an organisation. A caller without the claim gets a 403. `throttle_by_claim("sub", ..)` is a limit for each caller.
- In a test, `as_user` gives the caller as they are and skips caller processors: `app.as_user(Principal::new("7").claim("org", 1).role("owner"))`.

`cargo hworks make processor ActiveOrg --caller` writes a caller processor with a test, and adds it to `app()`.

### A file as the whole body

An `UploadedFile` or `UploadStream` is a part of a form. For a client that sends the bytes of the file and nothing around them, take a `RawBody`. The other fields come from the route, the query string, headers and claims.

```rust
use hworks::prelude::*;

#[request]
pub struct ReplaceLogoRequest {
    pub shop: i32,
    pub image: RawBody,
}

#[endpoint]
pub struct ReplaceLogo;

impl Endpoint for ReplaceLogo {
    type Request = ReplaceLogoRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.put("/shops/{shop}/logo")
            .accepts(["image/png", "image/webp"])
            .max_body(1024 * 1024);
    }

    async fn handle(&self, mut req: ReplaceLogoRequest) -> Result<NoContent> {
        let mut size = 0;
        while let Some(chunk) = req.image.chunk().await? {
            // Write the chunk to where the file is kept.
            size += chunk.len();
        }
        let kind = req.image.content_type();
        hworks::tracing::info!(shop = req.shop, kind, size, "logo replaced");
        Ok(NoContent)
    }
}
```

```sh
curl -X PUT http://127.0.0.1:3000/shops/1/logo \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: image/png' --data-binary @logo.png
```

- `accepts` is required. Another content type, or none, gets a 415 before the body is read. A range takes more: `"image/*"`, or `"*/*"` for anything.
- A body longer than `max_body` gets a 413, at once when the client says how long it is.
- `chunk` gives the bytes as they arrive. An error from it means that the body is not whole, so discard what you have written. `bytes` gives a small body in one piece, held in memory.
- The content type is what the client says. Look at the bytes before you rely on it.

### HTTPS and client certificates

`serve` answers HTTPS when `app()` has a certificate and its key. Turn on the feature `tls-aws-lc-rs`, for the cryptography library of that name:

```sh
cargo add hworks --features tls-aws-lc-rs
```

Each setting is the path of a PEM file or the PEM itself. With `client_ca`, a client has to show a certificate from one of the authorities in that file, or it is not connected. An `Authenticator` says who the holder is:

```rust
use hworks::prelude::*;
use hworks::{Authenticator, RequestHead, SignInScheme};

pub struct Machines;

impl Authenticator for Machines {
    fn scheme(&self) -> SignInScheme {
        SignInScheme::ClientCertificate
    }

    fn applies(&self, head: &RequestHead) -> bool {
        ClientCertificate::of(head).is_some()
    }

    async fn authenticate(&self, head: &RequestHead) -> Result<Option<Principal>> {
        let certificate = ClientCertificate::of(head);
        let names = certificate.map_or_else(Vec::new, ClientCertificate::dns_names);
        let billing = names.contains(&"billing.internal");
        Ok(billing.then(|| Principal::new("billing").role("service")))
    }
}

pub fn app() -> App {
    let tls = Tls::new(Env("TLS_CERTIFICATE"), Env("TLS_KEY")).client_ca(Env("TLS_CLIENT_CA"));
    App::new().tls(tls).authenticator(Machines)
}
```

An endpoint asks for a certain caller as always, here with `c.roles(["service"])`.

- `Tls::optional_client_certificate()` also connects clients that show no certificate, for an application that has other ways to sign in or public endpoints. A certificate that is shown is checked all the same.
- `ClientCertificate` has the DNS names and URIs of a certificate, its SHA-256 fingerprint, and the certificate in DER for a crate that reads the rest.
- The files are read once, when the application starts, so restart it after you renew a certificate. For renewal without a restart, or for revoked client certificates, give `App::tls_config` a `ServerConfig` of `hworks::rustls`.
- Only TLS 1.3 is spoken, and only with a post-quantum key exchange and AES-256. A client that offers ML-KEM-1024, the key exchange of [CNSA 2.0](https://datatracker.ietf.org/doc/draft-becker-cnsa2-tls-profile/), is given that one. The others get a hybrid with ML-KEM, which current browsers have. A client with neither, or without TLS 1.3, is refused. The log says so, once a minute at most.
- The `curl` that comes with macOS has no post-quantum key exchange, so it is refused. So are programs built with OpenSSL older than 3.5, as some builds of Python are. On a Mac, `brew install curl` brings a `curl` that works. Homebrew does not put it on the `PATH`, so call it as `$(brew --prefix curl)/bin/curl`, or put that folder first in the `PATH`. Name an authority of your own with `--cacert`.
- The certificate is yours to choose. CNSA 2.0 asks for ML-DSA-87, which an authority of your own can issue. macOS does not accept such a certificate (seen on 26.7), so apps that use Apple's networking, and a `Remote` on a Mac, cannot call a server that has one. Otherwise use P-384 or RSA with 3072 bits, not P-256 or Ed25519.
- An `https://` address of a `Remote` is called in the same way, so a proxy in front of the other application needs TLS 1.3 and a post-quantum key exchange too.
- `cnsa_only()` on `Tls` and on `Remote` takes the algorithms of CNSA 2.0 and no others: ML-KEM-1024 without a hybrid, and ML-DSA-87 for every certificate. The application does not start with another certificate or `client_ca`, and a `Remote` with it refuses plain `http://` to another machine. Browsers and most other clients do not offer ML-KEM-1024 yet, so use it between applications of your own. To call one by hand, `curl --curves MLKEM1024` does. It does not check whether a certificate was revoked, which the CNSA 2.0 profile asks for too.
- On macOS, a `Remote` with `cnsa_only()` cannot make a call to another machine, as the system there does not accept ML-DSA-87. Run the application that calls on Linux. Plain `http://` to the same machine still works. Windows has not been tried.
- TLS to PostgreSQL and MySQL offers a post-quantum key exchange first, but takes an older one if the server has no better. Turn those off in the database server.
- For clients that are refused, give `App::tls_config` a `ServerConfig` of your own. The feature `tls-ring` brings `ring` for one. `App::tls` cannot use it, as `ring` has no post-quantum key exchange. The feature `tls` alone brings no cryptography for TLS, for an application that installs a `CryptoProvider` or makes the `ServerConfig` itself.
- `serve` speaks HTTP/1.1 only, also over TLS.
- A browser sends its certificate along with requests that other sites make, as it does cookies. If people sign in with certificates in a browser, check the `Origin` header of what changes something.
- In a test, `app.client_certificate(ClientCertificate::from_pem(pem)?)` makes calls as the holder of a certificate. `TestApp` itself uses no TLS.

### An idempotent endpoint with a rate limit

Only a `customer` may call this. It needs an `Idempotency-Key` header, a repeat with the same key gets the first answer back without running `handle` again, and one address gets 10 calls a minute. A repeat with another body, or from a caller whose roles, permissions or claims have changed since, is refused with a 422.

```rust
use std::time::Duration;

use hworks::prelude::*;

#[request]
pub struct PayRequest {
    #[validate(range(min = 1))]
    pub cents: u32,
}

#[response]
pub struct Receipt {
    pub payer: String,
    pub cents: u32,
}

#[endpoint]
pub struct Pay {
    caller: Principal,
}

impl Endpoint for Pay {
    type Request = PayRequest;
    type Response = Created<Receipt>;

    fn configure(c: &mut Config<Self>) {
        c.post("/payments")
            .roles(["customer"])
            .idempotent()
            .throttle(10, Duration::from_secs(60));
    }

    async fn handle(&self, req: PayRequest) -> Result<Created<Receipt>> {
        Ok(Created(Receipt {
            payer: self.caller.id().to_owned(),
            cents: req.cents,
        }))
    }
}
```

### A job enqueued in a transaction

A job is a command with a handler. A job can run more than once, so write the handler so that a second run does no harm.

```rust
use hworks::prelude::*;

#[command]
pub struct SendReceipt {
    pub order_id: i32,
}

#[command_handler]
pub struct SendReceiptHandler;

impl CommandHandler for SendReceiptHandler {
    type Command = SendReceipt;

    async fn handle(&self, command: SendReceipt) -> Result<()> {
        // Send the mail here. A job can run more than once.
        hworks::tracing::info!(order = command.order_id, "receipt sent");
        Ok(())
    }
}
```

In an endpoint with `db: Db` and `jobs: Jobs` fields, `enqueue_in` stores the job in the same transaction as the row, so both are kept or neither is. `enqueue_in_with` also takes `JobOptions`, for a delay or an expiry. `order` is an ordinary SeaORM entity.

```rust
async fn handle(&self, req: PlaceOrderRequest) -> Result<Created<OrderPlaced>> {
    let transaction = self.db.begin().await?;
    let row = order::ActiveModel {
        item: Set(req.item),
        ..Default::default()
    };
    let order = row.insert(&transaction).await?;
    // The job is stored if, and only if, the order is.
    self.jobs
        .enqueue_in(&transaction, SendReceipt { order_id: order.id })
        .await?;
    transaction.commit().await?;
    Ok(Created(OrderPlaced { order_id: order.id }))
}
```

A job that a clean shutdown cuts off is free at once. After a crash or a `kill -9` it waits 5 minutes for the instance that had it, and then another one runs it again. For a shorter wait, from 30 seconds on:

```rust
App::new().jobs(JobSettings::new().retry_after_crash(Duration::from_secs(60)))
```

An instance that cannot reach the database for about that long stops its running jobs, and they are run again.

A job that fails is tried again after a second, then after twice as long each time, up to five minutes. A command can have waits of its own, such as for a service that asks to be left alone for a while:

```rust
let minutes = |count: u64| Duration::from_secs(count * 60);
App::new().jobs(
    JobSettings::new().retry_waits_for::<SendReceipt>([minutes(1), minutes(10), minutes(60)]),
)
```

The last wait is repeated until the job expires. That is four hours after it was queued, plus the time of the waits given here, unless `JobOptions::expire_after` says when.

### An event and its handler

```rust
use hworks::prelude::*;

#[event]
pub struct OrderShipped {
    pub order_id: i32,
}

#[event_handler]
pub struct NoteShipment;

impl EventHandler for NoteShipment {
    type Event = OrderShipped;

    async fn handle(&self, event: &OrderShipped) -> Result<()> {
        hworks::tracing::info!(order = event.order_id, "order shipped");
        Ok(())
    }
}
```

An endpoint with a `bus: Bus` field publishes it with `self.bus.publish(OrderShipped { order_id }).await?`. `publish` waits for the handlers; `publish_with` can wait for less.

### CORS

A front end served from another origin needs CORS. Name its origin, here from a variable with a default for development. The variable may list several, separated by commas. Preflights are answered before sign-in, and the request headers the application reads are allowed without listing them.

```rust
use hworks::prelude::*;

pub fn app() -> App {
    let origins = Env("CORS_ORIGINS").or("http://localhost:5173");
    App::new().cors(Cors::new().allow_origin(origins))
}
```

### A stored response, evicted after a change

The answer of `GET /products` is kept for a minute, and `handle` does not run while it is. Adding a product evicts the tag, so the next request reads the database again. `product` is an ordinary SeaORM entity.

```rust
use std::time::Duration;

use hworks::prelude::*;

use crate::entities::product;

#[response]
pub struct ProductNames {
    pub names: Vec<String>,
}

#[endpoint]
pub struct ListProducts {
    db: Db,
}

impl Endpoint for ListProducts {
    type Request = ();
    type Response = ProductNames;

    fn configure(c: &mut Config<Self>) {
        let stored = OutputCache::new(Duration::from_secs(60)).tag("products");
        c.get("/products")
            .allow_anonymous()
            .output_cache_with(stored);
    }

    async fn handle(&self, _: ()) -> Result<ProductNames> {
        let rows = product::Entity::find().all(&self.db).await?;
        let names = rows.into_iter().map(|row| row.name).collect();
        Ok(ProductNames { names })
    }
}

#[request]
pub struct AddProductRequest {
    #[validate(length(min = 1, max = 100))]
    pub name: String,
}

#[endpoint]
pub struct AddProduct {
    db: Db,
    cache: Cache,
}

impl Endpoint for AddProduct {
    type Request = AddProductRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.post("/products").roles(["admin"]);
    }

    async fn handle(&self, req: AddProductRequest) -> Result<NoContent> {
        let row = product::ActiveModel {
            name: Set(req.name),
            ..Default::default()
        };
        row.insert(&self.db).await?;
        self.cache.evict_tag("products").await?;
        Ok(NoContent)
    }
}
```

The `Cache` service also keeps values of your own, with `get`, `set`, `get_or_set` and `remove`.

## Secure by default

- An endpoint needs a signed-in caller unless it says `allow_anonymous()`.
- A request body is at most 2 MiB (`c.max_body` changes it per endpoint). Reading it into your types has a memory budget (16.8 MB at that size) and a work limit; past either the answer is 413.
- Some values are small to send and costly to use, so they have limits of their own: a `BigDecimal` is out of range when it takes more than 16,384 digits to write out, and a `Url` is refused when its host is longer than any host can be. These limits, and the memory budget, reach inside a type of your own when it is a `#[dto]`. They do not reach inside one with serde's own `#[derive(Deserialize)]` that is untagged, tagged or has a flattened field: only the copy that serde makes of it first is counted there.
- Request bodies that are still arriving may take 640 MiB of memory together, one client address a tenth of it, and remote calls half; past that the answer is 503. `App::max_body_memory` changes it. Neither is ever less than one body of the largest `c.max_body`, and uploads that are streamed do not count.
- Slow clients are cut off: 30 seconds for the request head, the TLS handshake included, and 408 for a body that stays silent for 30 seconds.
- A client that is refused while it still sends its body gets to read the answer: `serve` drops what still arrives, for at most 10 seconds and 64 MiB, and closes the connection sooner when nothing comes for 2 seconds.
- `serve` holds at most 10,000 connections, and one client address at most a tenth of them.
- What is kept in memory without a database is shared out, so that one caller cannot fill it for the others. The requests of one caller queue at most half of the jobs that fit. For idempotent endpoints a caller may hold a quarter of the room the others leave, and callers who are not signed in, who are told apart by address, have half of all of it between them.
- A rule written in `#[validate]` runs, or the build fails.
- A panic or an unexpected error answers 500, and the client is not told the cause.
- HWorks itself writes no request body, header value or binding-error text to its logs. The cause of a 500 is logged for you and never sent to the client, so a cause that quotes a request value (a database error can) shows it in the log. Logs go to stderr at `info`; `RUST_LOG` sets the level.
- A JWT secret shorter than 32 bytes is refused. The sign-in cookie is encrypted, `HttpOnly`, `Secure` and `SameSite=Lax`.
- `Users` stores passwords as argon2id hashes. `Users::verify` gives one answer for an unknown address, a wrong password and a disabled account, and checks a password in each case.
- A change of password, role or address through `Users`, and disabling or deleting an account, ends the account's refresh tokens.
- A refresh token works once. When a used one comes back, the sign-in it belongs to ends, and the account's others stay. For ten seconds after its renewal the token used last is only refused, because a client may send a refresh twice.
- A sign-in goes on for as long as its client renews the tokens, unless `RefreshTokens::sign_in_valid_for` sets when it ends, as `make auth` does: 90 days.
- With `RefreshTokens::sign_out_at_once`, which `make auth` sets, a sign-out, a new password and `Tokens::revoke` count for the access tokens from the next request on.
- An API key or another credential of your own opens only the endpoints that name it, when its `Authenticator` is `ONLY_WHERE_NAMED`.
- With `App::users`, which `make auth` sets up, the caller's account is read for every request with a token or sign-in cookie. Disabling or deleting an account, or changing its role, counts from the next request on.
- CORS is off until `App::cors` is called. It has to name an origin or call `allow_any_origin()`, and credentials cannot be allowed for any origin.
- A stored response is given only to the caller it was made for, with the same roles, permissions and claims, unless the endpoint says `shared()`. Callers who are not signed in share one. Sign-in, the access check, rate limits, validation and pre-processors run on a hit too.
- The key shared between two applications is compared in constant time.
- The framework's crates declare `#![forbid(unsafe_code)]`.

What is open without a signed-in caller: endpoints with `allow_anonymous()`, `/openapi.json` and `/docs` once you call `App::openapi`, `/openapi/{release}.json` for each `App::openapi_release`, and routes you add with `App::route`. The routes for remote calls (`/_hworks/remote/...`, feature `remote`) have no sign-in either: they ask for the key the two applications share. Behind a reverse proxy every caller has the proxy's address. `App::trust_forwarded_for()` makes rate limits and the memory limit of request bodies read `X-Forwarded-For`, and turns off the per-address connection limit; call it only when every request comes through the proxy.

## Examples

- [`examples/users-api`](examples/users-api) is a whole application: registration and sign-in with access and refresh tokens, roles, a database, avatar upload, a welcome-mail job, events streamed to administrators and two API versions. One of its tests, ignored by default because it needs Node, generates a TypeScript client and runs it against the application.
- [`examples/remote-orders`](examples/remote-orders) is two applications: a shop that sends a command to an orders service, and receives the event the orders service publishes.

From the root of the repository:

```sh
cargo test -p example-users-api
cargo test -p example-remote-orders -p example-shop -p example-orders
```

Tests that need a database server or Node are marked `ignore` and do not run by default.

## AI coding agents

[`skills/hworks/SKILL.md`](skills/hworks/SKILL.md) is a skill that teaches AI coding agents to build with HWorks: the project layout, the generators, how to write an endpoint and the common mistakes. Copy the `skills/hworks` folder into the skills folder your agent reads, for example `.claude/skills/` in your project.

## Before you deploy

- `serve` speaks plain HTTP/1.1 unless `App::tls` gives it a certificate. Put a reverse proxy in front for TLS without it, and for HTTP/2.
- Rate limits and the cache are kept in memory, in each instance; `App::cache_storage` takes a shared store for the cache. Without a database, jobs, refresh tokens and idempotency records are in memory too, and lost on restart. When large answers of idempotent endpoints fill that memory, a retry is told that the request was completed, without its answer.
- Limits for each client address, and the shares of callers who are not signed in, need the address of the client: behind a reverse proxy call `App::trust_forwarded_for()`, or all clients count as one.
- A new password or a sign-out does not end the sign-in cookies already issued. Nor does it end the access tokens without `RefreshTokens::sign_out_at_once`. Keep their lifetimes short.
- Cookie sign-in relies on `SameSite=Lax`; there is no CSRF token. A front end on another site needs bearer tokens.
- HWorks sends no mail: e-mail verification and password reset are yours to build.

## Inspiration

HWorks is inspired by [FastEndpoints](https://fast-endpoints.com/), a web framework for .NET: one type per endpoint, and the common needs of an API built in. HWorks is a separate project and is not affiliated with it.

## Contributing, security and licence

- To report a bug, suggest a feature or work on HWorks itself, read [CONTRIBUTING.md](CONTRIBUTING.md). Everyone who takes part follows the [code of conduct](CODE_OF_CONDUCT.md).
- Report a vulnerability as [SECURITY.md](SECURITY.md) describes.
- HWorks is under the [MIT licence](LICENSE).
