---
name: hworks
description: Builds web APIs with HWorks, a Rust framework on axum and SeaORM with one file for each endpoint. Use when a Rust project's Cargo.toml depends on hworks, when the cargo hworks command is involved, or when asked to create an API project or to add endpoints, entities, resources, migrations, sign-in, commands, events or background jobs with HWorks.
---

# HWorks

## Project layout

| Path | Holds |
|---|---|
| `Cargo.toml` | depends on `hworks`: this is what marks a HWorks project |
| `src/main.rs` | `app()` and `main` |
| `src/entities/<name>.rs` | one SeaORM entity, a table |
| `src/features/<feature>/<action>.rs` | one endpoint: request, response, endpoint, tests |
| `src/features/auth/tests.rs` | the tests of the sign-in endpoints; other tests are at the bottom of the file they test |
| `src/migrations/` | migrations, once the project uses them |
| `src/commands/`, `src/jobs/`, `src/events/`, `src/handlers/` | messages and their handlers |
| `src/processors/`, `src/services/`, `src/middleware/` | processors, services, command middleware |
| `src/groups/` | what several endpoints share, see Groups |

`fn app() -> App` in the crate root is the whole application: database, sign-in, OpenAPI, services. `main` serves it, tests and the CLI build on it. Keep it a single chain that starts with `App::new()`, so that generators can add to it.

Endpoints and handlers are discovered. A new file needs only its `mod` lines, such as `pub mod orders;` in `src/features/mod.rs` and `pub mod place;` in `src/features/orders/mod.rs`.

Start each file with `use hworks::prelude::*;`, which brings the framework types, the macros, `Set` and the SeaORM query traits. `Duration` comes from `std::time`.

## Commands

Generate first, then edit. Run `cargo hworks` in the folder that has `Cargo.toml`. If the command is missing, run `cargo install cargo-hworks`.

| Command | Writes |
|---|---|
| `cargo hworks new <name> [--db sqlite\|postgres\|mysql] [--test-db sqlite] [--hworks-path <dir>] [--auth]` | a new project, with a `note` example |
| `cargo hworks add <feature/action> [--method post] [--route /users/{id}] [--name TypeName] [--anonymous] [--in-group Admin]` | `src/features/<feature>/<action>.rs`, a stub endpoint; `make endpoint` is the same |
| `cargo hworks make entity <Name> <fields> [--id bigint\|smallint\|uuid\|string] [--timestamps]` | `src/entities/<name>.rs` |
| `cargo hworks make resource <Name> <fields> [--id uuid] [--only get,list] [--public-read] [--anonymous] [--timestamps]` | the entity, and create, get, list, update and delete endpoints in `src/features/<plural>/` |
| `cargo hworks make migration <name> [--empty]` | a migration in `src/migrations/` |
| `cargo hworks make command <Name> <fields> [--result <type>] [--stream <type>]` | `src/commands/<name>.rs`, the command and its handler |
| `cargo hworks make job <Name> <fields>` | `src/jobs/<name>.rs`, a command to queue and its handler |
| `cargo hworks make event <Name> <fields>` | `src/events/<name>.rs` |
| `cargo hworks make handler <Name> --event <Event>` | `src/handlers/<name>.rs`, a handler of an event that exists |
| `cargo hworks make processor <Name> [--post] [--global]` | `src/processors/<name>.rs`; `--global` adds it to `app()` |
| `cargo hworks make processor <Name> --caller` | the same for a `CallerProcessor`, added to `app()`; see Several organisations |
| `cargo hworks make group <Name> [--prefix /admin] [--roles admin,staff] [--anonymous]` | `src/groups/<name>.rs`, for `add --in-group` |
| `cargo hworks make service <Name>` | `src/services/<name>.rs` |
| `cargo hworks make middleware <Name>` | `src/middleware/<name>.rs`, around every command |
| `cargo hworks make auth` | accounts and sign-in |
| `cargo hworks routes [--json]` | prints each endpoint with its method, path and who may call it |
| `cargo hworks migrate` | applies pending migrations to the database of `app()` |
| `cargo hworks openapi --out openapi.json` | the OpenAPI document |
| `cargo hworks client typescript --out api.ts` | a TypeScript client; `--tag Partners` covers only the endpoints with that tag |

`add` and every `make` command take `--dry-run`, which lists the files and writes nothing. Run `cargo hworks <command> --help` for the other options. Do what the `next:` lines of the output say.

An action is a file name, so it cannot be a keyword such as `return`: use `add loans/give_back --name ReturnLoan --route '/loans/{id}/return'`.

Once a project has an entity of its own, and before its first migration, delete the example: `src/entities/note.rs`, `pub mod note;` in `src/entities/mod.rs`, `src/features/notes/` and `pub mod notes;` in `src/features/mod.rs`. With no entity left the application does not start.

```sh
cargo hworks make resource product name:string:unique price:int stock:int 'summary:string?'
cargo hworks make entity purchase product:ref:product quantity:int customer:string
cargo hworks add purchases/place --method post --route '/products/{id}/purchases'
```

### Fields

Write fields as `name:type`, the name in `snake_case`.

| Type | Rust type |
|---|---|
| `string`, `string:12` (a length), `text`, `email`, `url` | `String` |
| `smallint`, `int`, `bigint` | `i16`, `i32`, `i64` |
| `real`, `float`, `bool` | `f32`, `f64`, `bool` |
| `decimal`, `decimal:20,4` (digits), `uuid` | `Decimal`, `Uuid` |
| `json`, `jsonb`, `bytes` | `Json`, `Json`, `Vec<u8>` |
| `datetime`, `timestamp` (no time zone), `date`, `time` | `DateTimeUtc`, `DateTime`, `Date`, `Time` |
| `array:<type>`, `inet`, `macaddr`, `vector:3`, on PostgreSQL only | `Vec<T>`, `IpNetwork`, `MacAddress`, `PgVector` |
| `ref:<entity>` | the id of an entity that exists, of its type, as field and column `<name>_id` |

`inet`, `macaddr` and `vector` need the features `ipnetwork`, `mac_address` and `pgvector` of hworks. The prelude lacks the types of the database: `use hworks::sea_orm::entity::prelude::{Date, DateTime, DateTimeUtc, Decimal, IpNetwork, Json, PgVector, Time, Uuid};`, and `hworks::mac_address::MacAddress`.

`--id uuid` makes a UUID v7 in `before_save` of the entity, when none is set. `row.insert(&db)` runs that; `Entity::insert(row)` and `insert_many` do not, so set the id there. With `--id string` you set the id of each row.

For another key or column, write the entity by hand: `make migration` and `make resource` follow it, through enums (`DeriveActiveEnum`), newtypes (`DeriveValueType`) and JSON structs (`FromJsonQueryResult`, which needs `use hworks::serde_json;` in its file) of the project. Put `#[dto]` on such a type for `make resource`. When a command says that the column of a type is not known, add `#[sea_orm(column_type = "..")]`. When it says to fill in `value_of_..`, do so: the tests need values of that type.

`?` after the type makes it optional, then `:unique` unique: `code:string?:unique`, `author:ref:user?`. Quote a field with `?`. Name a reference without `_id`: `category:ref:category`. `:unique` is refused on `bool`, on fields of commands, events and jobs, on PostgreSQL on `json` (use `jsonb`), and on MySQL on `json`, `jsonb`, `text` and `bytes`. Only `make resource` writes validation rules.

### What stops a command

- No `add` or `make` command overwrites an edited file. Once a file that a command wrote has changed, running that command again is refused. Edit the file instead. `openapi` and `client typescript` write over the `--out` file.
- `make auth` runs once.
- `make resource` with an entity that exists takes no fields, no `--id` and no `--timestamps`. It is refused when `src/features/<plural>/` exists, when a field is a secret (the name has `password`, `passwd`, `secret` or `token`, is or ends in `hash`, or has `#[serde(..)]`), when the primary key is not one column named `id`, and for names that clash with generated code, such as `update`. Write those endpoints by hand.
- A field added to an entity does not reach existing endpoints. Edit them, or delete `src/features/<plural>/` and run `make resource <name>` again, which loses edits in that folder.
- Generated resources let every signed-in user at every row. Narrow them in `configure`. Their tests sign in `Principal::new("u1")`: after adding `roles(..)`, add `.role(..)` there.
- The test of a stub expects the stub's answer: 200 from `add`, 501 from `make command --result`. Change it with the logic.

## Writing an endpoint

When no generator fits, one file holds the whole feature. This one takes stock, writes a row and queues a job in one transaction. It needs the entities above, `make auth` and `make job send_receipt purchase_id:int`.

`src/features/purchases/place.rs`:

```rust
use std::time::Duration;

use hworks::prelude::*;
use hworks::sea_orm::sea_query::{Expr, ExprTrait};

use crate::entities::{product, purchase};
use crate::jobs::send_receipt::SendReceipt;

#[request]
pub struct PlacePurchaseRequest {
    pub id: i32,
    #[validate(range(min = 1, max = 100))]
    pub quantity: i32,
}

#[response]
pub struct PurchaseResponse {
    pub id: i32,
    pub total: i64,
}

#[endpoint]
pub struct PlacePurchase {
    db: Db,
    jobs: Jobs,
    caller: Principal,
}

impl Endpoint for PlacePurchase {
    type Request = PlacePurchaseRequest;
    type Response = Created<PurchaseResponse>;

    fn configure(c: &mut Config<Self>) {
        c.post("/products/{id}/purchases")
            .idempotent()
            .throttle(10, Duration::from_secs(60))
            .summary("Buy a product")
            .responds(404, "No such product")
            .responds(409, "Not enough in stock");
    }

    async fn handle(&self, req: PlacePurchaseRequest) -> Result<Created<PurchaseResponse>> {
        let transaction = self.db.begin().await?;
        // Take the row first, by writing it: two requests cannot both take the last one.
        let taken = product::Entity::update_many()
            .col_expr(
                product::Column::Stock,
                Expr::col(product::Column::Stock).sub(req.quantity),
            )
            .filter(product::Column::Id.eq(req.id))
            .filter(product::Column::Stock.gte(req.quantity))
            .exec(&transaction)
            .await?;
        let product = product::Entity::find_by_id(req.id)
            .one(&transaction)
            .await?
            .ok_or_else(ApiError::not_found)?;
        if taken.rows_affected == 0 {
            return Err(ApiError::conflict("not enough in stock"));
        }
        let row = purchase::ActiveModel {
            product_id: Set(product.id),
            quantity: Set(req.quantity),
            customer: Set(self.caller.id().to_owned()),
            ..Default::default()
        }
        .insert(&transaction)
        .await?;
        let receipt = SendReceipt {
            purchase_id: row.id,
        };
        self.jobs.enqueue_in(&transaction, receipt).await?;
        transaction.commit().await?;

        Ok(Created(PurchaseResponse {
            id: row.id,
            total: i64::from(product.price) * i64::from(req.quantity),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sells_a_product() {
        let app = crate::test_app().await;
        let db: Db = app.services().get().unwrap();
        let tea = product::ActiveModel {
            name: Set("Tea".to_owned()),
            price: Set(5),
            stock: Set(3),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        let request = || PlacePurchaseRequest {
            id: tea.id,
            quantity: 2,
        };

        let res = app.call::<PlacePurchase>(request()).await;
        assert_eq!(res.status(), 401);

        let buyer = app.as_user(Principal::new("7").role("user"));
        let res = buyer.call::<PlacePurchase>(request()).await;
        assert_eq!(res.status(), 201, "{}", res.text());
        assert_eq!(res.body().total, 10);
        assert_eq!(app.queued::<SendReceipt>().await.len(), 1);
        app.run_jobs().await;
        assert_eq!(buyer.call::<PlacePurchase>(request()).await.status(), 409);

        let missing = PlacePurchaseRequest { id: 99, quantity: 1 };
        assert_eq!(buyer.call::<PlacePurchase>(missing).await.status(), 404);
    }
}
```

Every query inside a transaction goes through `&transaction`. One on `&self.db` there does not see what the transaction wrote, and in a `sqlite::memory:` test it waits 5 seconds and answers 503. Returning an error before `commit` rolls back.

### Settings in `configure`

| Setting | Effect |
|---|---|
| `get`, `post`, `put`, `patch`, `delete` | method and path, with `{id}` for a parameter; one per endpoint |
| `allow_anonymous()` | no sign-in needed; without it every endpoint needs a signed-in caller |
| `require_sign_in()` | any signed-in caller, which is the default; for an endpoint in a public group, or a group no member may open |
| `sign_in_by::<ApiKeys>()` | callers who sign in this way and no others; again for each further way; `Jwt` and `CookieAuth` are the built-in ones |
| `roles(["admin"])`, `permissions(["orders.write"])` | any one of the list; a second call must pass too |
| `policy(\|caller\| caller.has_role("admin"))` | your own rule on the `Principal` |
| `throttle(10, Duration::from_secs(60))` | rate limit for each client address; give one to every endpoint with `allow_anonymous()`, as the generators do; or `throttle_by_header(name, hits, window)`, or `throttle_by_claim("org", hits, window)` for the callers who share a claim (`"sub"` for each caller), which answers 403 to a caller without it; one of the three |
| `idempotent()` | the client must send `Idempotency-Key`; a repeat that differs, or whose caller has other roles, permissions or claims by then, answers 422; `idempotent_for(duration)` |
| `cache(Duration::from_secs(60))` | sends `Cache-Control` and nothing is kept on the server; GET only; `cache_with(CacheSettings::..)` |
| `output_cache(Duration::from_secs(60))` | the server keeps the answer and skips `handle`; GET only; `output_cache_with(OutputCache::new(..))`, see Caching |
| `version(2)`, `deprecate_at(3)`, `unversioned()` | API versions |
| `summary(..)`, `description(..)`, `tag(..)`, `responds(404, "..")` | OpenAPI |
| `max_body(bytes)` | request size limit, 2 MiB unless set; `App::max_body_memory(bytes)` is for all bodies still arriving, a tenth of it for one client address, past which they answer 503 |
| `accepts(["image/png"])` | the content types of a `RawBody`, required with one; `"image/*"` and `"*/*"` take more; another gets a 415 |
| `pre_processor::<P>()`, `post_processor::<P>()` | run `P` before or after `handle` |
| `group::<Admin>()` | takes over the settings of a group, see below |

### Groups

When several endpoints share a prefix, access rules, a rate limit or processors, put them in a group instead of repeating them:

```rust
pub struct Admin;

impl EndpointGroup for Admin {
    fn configure<E: Endpoint>(c: &mut Config<E>) {
        c.prefix("/admin").roles(["admin"]).tag("Administration");
    }
}
```

`cargo hworks make group Admin --roles admin` writes one, and `add accounts/list --in-group Admin` an endpoint in it. An endpoint joins with `c.group::<Admin>().get("/accounts")`, which serves `/admin/accounts`. Every setting above but the method and path works in a group, and a group can join another with `c.group`. Prefixes, tags, `responds`, processors and access rules add up; of the others the endpoint's own value counts. An endpoint cannot use `allow_anonymous()` in a group with an access rule. `allow_anonymous()` in a group opens every member, except one with an access rule or `require_sign_in()` of its own. Of what a group and its member name in `sign_in_by`, only what both name is left. A processor used in a group is written `impl<E: Endpoint> PreProcessor<E> for ..`. A parameter in the prefix is a field of every member's request. `endpoint.in_group::<Admin>()` tells members apart in `App::check`.

### Where request fields come from

A field named like a route parameter comes from the path. The others come from the JSON body for POST, PUT and PATCH, and from the query string for GET and DELETE. Mark the exceptions:

```rust
#[request]
pub struct SearchRequest {
    pub id: i32,
    #[query]
    pub preview: Option<bool>,
    #[header("x-tenant")]
    pub tenant: String,
    #[claim("sub")]
    pub user_id: String,
    pub term: String,
}
```

A form upload is `#[request(form)]` with fields of type `UploadedFile`. Use `UploadStream` for large files. For no input write `type Request = ();`.

When the client sends a file as the whole body, with no form around it, the request has one field of type `RawBody` in a plain `#[request]`. All other fields come from the route, `#[query]`, `#[header]` or `#[claim]`:

```rust
#[request]
pub struct ReplaceLogoRequest {
    pub shop: i32,
    pub image: RawBody,
}

// c.put("/shops/{shop}/logo").accepts(["image/png", "image/webp"]).max_body(1024 * 1024);

while let Some(chunk) = req.image.chunk().await? {
    file.write_all(&chunk).await?;
}
```

An error from `chunk` means that the body is not whole: discard what was written. `req.image.bytes().await?` gives a small body in one piece. `content_type()` is what the client claims, so check the bytes before relying on it. In a test, call the endpoint with `RawBody::new("image/png", bytes)`.

### Validation

Rules go on request and `#[dto]` fields. A broken rule answers 400 with `errors` by field, before `handle` runs.

```rust
use hworks::ValidationError;

#[request]
pub struct SignUpRequest {
    #[validate(length(min = 3, max = 30), custom(function = no_spaces))]
    pub username: String,
    #[validate(email, length(max = 254))]
    pub email: String,
    #[validate(range(min = 13, max = 120))]
    pub age: i32,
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

The other rules are `nested` (on a `#[dto]` field, or a `Vec` of them), `url`, `required`, `must_match(other = field)`, `contains(pattern = "..")`, `does_not_contain(pattern = "..")`, `regex(path = ..)` and `credit_card`.

### Crates

A new project does not depend on `serde_json`, `tracing`, `chrono` or `uuid`: reach them as `hworks::serde_json`, `hworks::tracing` and so on. `serde_json`, `serde`, `tracing`, `http` and `regex` are always there; `chrono`, `uuid`, `rust_decimal` and `time` need their feature, which the database features turn on.

### Responses and errors

`#[response]` marks an output struct, `#[dto]` a type used in both directions. `type Response` is one of them, a `Vec` of them, `Created<T>` (201; `Created::at(location, body)` adds `Location`), `Accepted<T>` (202), `NoContent` (204), `FileResponse`, `EventStream<T>` or `Raw` (an axum response).

Errors are `ApiError`, sent as problem details: `bad_request(message)`, `invalid(field, message)`, `unauthorized()`, `forbidden()`, `not_found()`, `conflict(message)`, `internal(cause)`, `new(StatusCode, message)`. `?` turns any other error into a 500 whose cause is logged and not sent, or a 503 when there was no database connection. Map an error type to a status once, with `.map_error(..)` in `app()`.

Each error body has a `code` for clients, made from the status (`not_found`, `conflict`) or `validation_failed`. Give one of your own with `ApiError::conflict("the username is taken").with_code("username_taken")`. If clients need another shape than problem details, set it once in `app()`, not in a layer or in each endpoint: `.error_body(|problem: Problem| ErrorBody { .. })`. The type it returns is a `#[response]`; the OpenAPI document and the TypeScript client follow it.

## Injected values

Declare a field on an `#[endpoint]`, a handler, a `#[service]` or a processor, and it is filled in:

- `Db`: the SeaORM connection. Pass `&self.db` to queries, `self.db.begin().await?` for a transaction.
- `Jobs`: `enqueue`; `enqueue_with(command, JobOptions::new().run_after(delay).expire_after(lifetime))`; `enqueue_in(&transaction, command)`, which queues only if the transaction commits; `enqueue_in_with(&transaction, command, options)`, the same with `JobOptions`. Delays and lifetimes count from the call, not from the commit.
- `Bus`: `send(command)`, `stream(command)`, `publish(event)`.
- `Principal` (endpoints and processors): the signed-in caller, with `id()`, `has_role(..)`, `claim_value(..)`. With `allow_anonymous()` declare `Option<Principal>`, or the application does not start.
- `Cache`: values kept under keys, see Caching.
- `Users`, `Passwords`: accounts and password hashing, see Sign-in.
- Services: a `#[service]` struct, whose fields are filled the same way, or any `Clone` value registered with `.service(value)` in `app()`.

## Commands, events and jobs

| Use | When | Generate |
|---|---|---|
| command, `bus.send` | one handler, the caller waits for the result | `make command PriceOrder product_id:int --result bigint` |
| stream, `bus.stream` | one handler that sends many items | `make command ExportLines count:int --stream string` |
| event, `bus.publish` | something happened; any number of handlers, waited for | `make event order_placed purchase_id:int`, `make handler note_order --event order_placed` |
| job, `jobs.enqueue` | work to do later, with retries | `make job send_receipt purchase_id:int` |

A handler is a struct marked `#[command_handler]` or `#[event_handler]`, with injected fields, and one `impl`:

```rust
#[command(result = i64)]
pub struct CountProducts {}

#[command_handler]
pub struct CountProductsHandler {
    db: Db,
}

impl CommandHandler for CountProductsHandler {
    type Command = CountProducts;

    async fn handle(&self, _: CountProducts) -> Result<i64> {
        let count = crate::entities::product::Entity::find()
            .count(&self.db)
            .await?;
        Ok(count as i64)
    }
}
```

An event is a struct marked `#[event]`, and its handler has `type Event = ..;` and `async fn handle(&self, event: &TheEvent) -> Result<()>`.

A job is a command without a result, queued. It can run more than once, so make a second run harmless. A job that fails is retried with a growing delay until it expires, after 4 hours unless set. `.jobs(JobSettings::new().retry_waits_for::<SendReceipt>([Duration::from_secs(60), Duration::from_secs(600)]))` in `app()` sets the waits of one command; the last one repeats, and their sum is added to the 4 hours. One whose process was killed is run again after 5 minutes; `.jobs(JobSettings::new().retry_after_crash(Duration::from_secs(60)))` in `app()` shortens that, to 30 seconds at least. `publish` returns the error of a failed handler; `publish_with(event, Wait::None)` does not wait.

## Sign-in

Run `cargo hworks make auth` (or `new --auth`). `app()` needs `.database(..)`, and `.sync_schema(..)` or migrations. It writes:

- `src/entities/user.rs`: the `user` table (`email`, `password_hash`, `role`, `disabled`, `created_at`) and `pub type Users = hworks::Users<Entity>`.
- `src/features/auth/`: `POST /auth/register`, `/auth/login`, `/auth/refresh`, `/auth/logout` (this device), `/auth/logout/all`, `/auth/password` and `GET /auth/me`, with tests.
- `.jwt(..)`, `.refresh_tokens(..)` and `.users::<user::Entity>()` in `app()`.

Access tokens last 15 minutes, refresh tokens 7 days, a sign-in at most 90 days however often it is renewed, and new users have the role `user`. Clients send `Authorization: Bearer <access_token>`. `POST /auth/password` takes `current_password` and `new_password` and ends every session, the caller's too. A sign-out and a new password end the access tokens from the next request on: `src/features/auth/mod.rs` calls `RefreshTokens::sign_out_at_once()`, which costs one read by an index for each request with a token.

`.users::<user::Entity>()` reads the caller's account for every request with a token or sign-in cookie: a changed role, and a disabled or deleted account, count from the next request on. The caller then has the roles, permissions and claims that `UserEntity::principal` gives now; others put into a token or cookie are dropped. Callers who are not in the table, such as another service, need an `Authenticator` of their own. Without this call a token or cookie allows what it did when it was made, until it expires.

The application then needs `JWT_SECRET`, at least 32 bytes: `export JWT_SECRET=$(openssl rand -hex 32)`.

In tests give the secret to the app and call protected endpoints with `as_user`, which signs a token. No login is needed, and no account: `.users::<..>()` does not look these callers up.

### The user store

`Users` keeps the accounts and hashes passwords with argon2id. Declare a field `users: Users`, from `crate::entities::user::Users`. `Users`, `UserEntity`, `Passwords` and `PasswordHash` are not in the prelude.

| Call, each `.await?` except `principal` | Result |
|---|---|
| `users.create(row, password)` | the new account; `row` is an `ActiveModel` with `email`, `role` and your columns; 409 for a taken address |
| `users.find(id)`, `users.find_by_email(&email)` | `Option<Model>` |
| `users.verify(&email, password)` | `Option<Model>`; `None` for an unknown address, a wrong password or a disabled account |
| `users.issue(&tokens, &user)` | the `TokenPair` of a sign-in |
| `users.refresh(&tokens, &request)` | a new `TokenPair` for a `TokenRequest`; 400 for a bad token, 401 for an account gone or disabled |
| `users.principal(&user)?` | the `Principal`, such as for `cookies.sign_in(&caller, body)` |
| `users.change_password(&user, current, new)` | 400 on `current_password` when it is wrong |
| `users.set_password(&user, new)` | without the current password |
| `users.set_role(&user, role)`, `users.set_email(&user, &email)` | the row as changed |
| `users.disable(&user)`, `users.enable(&user)` | the row as changed |
| `users.delete(&user)` | 409 while other rows point to the account |

- The calls from `change_password` down end the user's refresh tokens. With `.users::<..>()` a new role, `disable` and `delete` also count for the access tokens and sign-in cookies already issued. A new password, a new address and a sign-out end the access tokens too under `RefreshTokens::sign_out_at_once()`, and otherwise not; a sign-in cookie stays valid until it expires in any case. Go on with the row a call returns.
- A refresh token works once: the client keeps the one from the latest answer. When a used one comes back, its sign-in ends, and the account's others stay. For ten seconds after its renewal the token used last is only refused, so two refreshes sent at once do not sign anyone out.
- Sign out on one device with `tokens.end_sign_in(&request)`, where `request` is a `TokenRequest`, and everywhere with `tokens.revoke(caller.id())`.
- `RefreshTokens::sign_in_valid_for(duration)` ends a sign-in that long after it was made; without it, renewing goes on for good. The `refresh_expires_in` of a pair says how long is left when the sign-in ends first.
- After `verify` always call `users.issue`, and for a refresh `users.refresh`. Never call `tokens.issue` or `tokens.redeem` for this. `issue` answers 401 when the password, role or address has changed, or the account was disabled, since the user was read, so no session of the old state is left. `refresh` checks that the account may still sign in and takes its role as it is now.
- Addresses are stored trimmed and lower-case. Put `#[serde(deserialize_with = "hworks::trimmed_lowercase")]` on the field of a request.
- For passwords of something that is not a user table, declare `passwords: Passwords`. `hash(password).await?` gives a `PasswordHash` (8 to 128 characters). `verify(password, hash.as_ref()).await?` gives a `bool`; pass `None` when there is no account, so that it takes as long.

### Tokens of your own

For a session token, an API key or the link in an e-mail use `hworks::{RandomToken, TokenHash}`, not `Passwords`: a password hash is slow on purpose, and no row can be found by it.

```rust
let token = RandomToken::new();              // 32 random bytes as 43 characters
let row = session::ActiveModel {
    token_hash: Set(token.hash()),           // the column: `#[sea_orm(unique)] pub token_hash: TokenHash`
    ..Default::default()
};
// Send `token.as_str()` to the client once. It cannot be read back.

// On a later request:
session::Entity::find().filter(session::Column::TokenHash.eq(TokenHash::of(sent)))
```

- `TokenHash::of` takes any text, so a prefix is fine: `format!("key_live_{}", token.as_str())`, stored as `TokenHash::of(&key)`.
- Never use it for what a person chose, such as a password or a PIN: those can be guessed from it.
- To sign callers in with one, implement `Authenticator` and call `App::authenticator`. For API keys set `const ONLY_WHERE_NAMED: bool = true;` in it, so that a key opens only the endpoints or groups with `c.sign_in_by::<ApiKeys>()`. Never tell the kinds of callers apart in `handle`.

### Roles, permissions and claims

A user has one role, in the `role` column. No generated endpoint changes it. Change it with `set_role`, not with an update of the row. For the first administrator, register the account yourself (addresses are not verified), then promote it, for example at start with `.on_start(hworks::Phase::AfterServices, make_admin)`:

```rust
use hworks::{BoxError, Startup};

use crate::entities::user::Users;

pub async fn make_admin(startup: Startup) -> Result<(), BoxError> {
    let Ok(email) = startup.env("ADMIN_EMAIL") else {
        return Ok(());
    };
    let users = Users::from_services(&startup.services())?;
    let user = users.find_by_email(&email).await?;
    // `set_role` ends the sessions: call it only when the role changes.
    if let Some(user) = user.filter(|user| user.role != "admin") {
        users.set_role(&user, "admin").await?;
    }
    Ok(())
}
```

For more columns, add them to `Model`, and set the required ones in the row that `register.rs` passes to `create`. For more roles, permissions or claims, write `principal`. It replaces the default, so give the role again, and keep the id:

```rust
impl UserEntity for Entity {
    const EMAIL: Column = Column::Email;
    const PASSWORD_HASH: Column = Column::PasswordHash;
    const ROLE: Column = Column::Role;
    const DISABLED: Column = Column::Disabled;

    fn principal(user: &Model, who: hworks::Principal) -> hworks::Principal {
        let who = who.role(user.role.clone()).claim("email", &user.email);
        match user.role.as_str() {
            "admin" => who.permission("orders.write"),
            _ => who,
        }
    }
}
```

`issue` does not watch your own columns. After changing one that `principal` reads, call `tokens.revoke(&user.id.to_string()).await?`.

### Several organisations

When a user works in several organisations, or has another role in each, do not look it up in every `handle`. Complete the caller once, in a `CallerProcessor`. It runs for each signed-in request, after `.users::<..>()` has read the account and before `roles(..)`, `permissions(..)` and `policy(..)` are checked. `cargo hworks make processor ActiveOrg --caller` writes a stub and adds `.caller_processor::<..>()` to `app()`:

```rust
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

- The client writes the header. Always look up that the caller belongs to what it names before adding it.
- Put the organisation in a claim, also when only `handle` needs it: stored answers of `output_cache` and `idempotent` are kept apart by the claims, roles and permissions of the caller, and not by this header alone.
- Endpoints take it with `#[claim("org")] pub org: i32`, never from the body or the query string. Each query filters by it; HWorks does not add it.
- Name the header in `HEADER`, for OpenAPI, CORS, `Vary` and the `keys` of the TypeScript client.
- The account's own roles stay on the caller, so do not use one role name for both.
- `ctx.credential()` is the caller as the token or cookie says, with the claims that `.users::<..>()` drops. They are as old as the token.
- `as_user` skips caller processors. Give the test caller the claims: `Principal::new("7").claim("org", 1).role("owner")`. To test the processor itself, send a token: `app.service::<Jwt>().issue(&Principal::new("7"), lifetime)`.

### Client certificates

`App::serve` answers HTTPS with `.tls(Tls::new(Env("TLS_CERTIFICATE"), Env("TLS_KEY")))` and the feature `tls-aws-lc-rs` of hworks. It speaks only TLS 1.3 with a post-quantum key exchange, and refuses clients without one; `https://` addresses of a `Remote` need the same of the other side. `.cnsa_only()` on `Tls` and `Remote` allows only the algorithms of CNSA 2.0 (ML-KEM-1024 and certificates of ML-DSA-87), which browsers do not offer yet: use it between applications of your own, and only when asked for. A `Remote` on macOS cannot use it, as macOS does not accept ML-DSA-87. For older clients, give `App::tls_config` a `ServerConfig` of your own. A value is the path of a PEM file or the PEM. It is read at start, so a renewed certificate takes a restart, or a `ServerConfig` of your own in `App::tls_config`.

`.client_ca(Env("TLS_CLIENT_CA"))` on `Tls` connects only clients with a certificate from that authority; with `.optional_client_certificate()` also those that show none. To sign them in, write an `Authenticator` whose `scheme` is `SignInScheme::ClientCertificate`, whose `applies` is `ClientCertificate::of(head).is_some()`, and whose `authenticate` turns the names in `dns_names()` or `uris()`, or the `fingerprint()`, into a `Principal`. Give `None` for one you do not know: the authority vouches for who holds it, not for what they may do. In a test, use `app.client_certificate(ClientCertificate::from_pem(pem).unwrap())`.

### An existing user table

Implement `UserEntity` for its entity by naming the four columns. The table needs:

- an id of one column that is never given out again (an auto-increment key or a `Uuid`), such as `i32`, `i64`, `Uuid` or `String`, that is not the address;
- an address column with a unique key, and `#[sea_orm(unique)]` on its field;
- a role column, and a boolean `disabled` that is `false` on every row that may sign in;
- addresses stored trimmed and lower-case: others are not found;
- Argon2 (`$argon2id$..`) or bcrypt (`$2b$..`, also `$2a$`, `$2x$` and `$2y$`) password hashes. A bcrypt hash and a weaker Argon2 one are replaced by a new Argon2id hash when their user signs in. Other kinds, such as scrypt or PBKDF2, never verify: give those accounts a new password with `set_password`.

Type the hash column `Option<PasswordHash>`. To write a hash made elsewhere, as in an import, use `PasswordHash::from_existing(hash)`.

## CORS

A front end on another origin needs `.cors(..)` in `app()`:

```rust
fn app() -> App {
    let cors = Cors::new()
        .allow_origin(Env("CORS_ORIGINS").or("http://localhost:5173"))
        .allow_headers(["x-tenant"]);
    App::new().cors(cors)
}
```

- An origin is written as the browser sends it, `scheme://host[:port]` with no path or trailing slash. A value may list several, separated by commas. `allow_any_origin()` instead is for an API open to every page.
- Allowed without listing: `content-type`, `authorization` with JWT, `#[header]` fields, the `HEADER` of a caller processor, `Idempotency-Key` and the throttle header. Add others, such as one a processor reads, with `allow_headers`. `location` and `retry-after` are among the exposed response headers; add your own with `expose_headers`.
- `allow_credentials()` lets the browser send the sign-in cookie. The cookie is `SameSite=Lax`, so this works for a front end on the same site only. On another site use bearer tokens.
- CORS decides which pages may read an answer. It is not access control: a request from another origin can still run.

## Caching

| Need | Use |
|---|---|
| browsers and proxies keep the answer | `c.cache(ttl)`; `handle` runs for every request that arrives |
| the server keeps the whole answer | `c.output_cache(ttl)`; a hit does not run `handle` |
| keep a value that code computes or fetches | a `cache: Cache` field |

```rust
fn configure(c: &mut Config<Self>) {
    let stored = OutputCache::new(Duration::from_secs(60))
        .tag("products")
        .vary_by_header("accept-language");
    c.get("/products").output_cache_with(stored);
}
```

- A stored answer is for one URL and one caller; callers who are not signed in share one. Only a 200 is kept, without `Set-Cookie`, `no-store` or `private`, and at most 1 MiB.
- On a hit, sign-in, the access check, the rate limit, validation, pre-processors and global post-processors run. `handle` and the endpoint's post-processors do not.
- `vary_by_header(name)`: for a header that changes the answer and is not a field of the request, such as one a processor reads, or `cookie`.
- `shared()`: one answer for every caller who passes the access check. The application does not start if the request has a `#[claim]` field, or if the endpoint, one of its processors, a global pre-processor or a service they use takes `Principal`. When a processor that can change the answer calls `principal()`, nothing is stored. For an endpoint with post-processors of its own, both rules cover global post-processors with `Order::Before` too.
- Not for idempotent endpoints, event streams, files or sign-in responses, and not under 1 second: the application does not start.

The `Cache` service keeps anything that serializes, such as a `#[dto]`: `get`, `set(key, &value, ttl)`, `get_or_set`, `remove(key)`. Keys are the same for all callers, so a value of one caller needs their id in the key. In a handler with `db: Db` and `cache: Cache` fields:

```rust
let products = self
    .cache
    .tagged(["products"])
    .get_or_set("product-count", Duration::from_secs(300), || async {
        Ok(crate::entities::product::Entity::find().count(&self.db).await?)
    })
    .await?;
```

One caller runs the load while the others wait for its value. A load must not ask `get_or_set` for its own key.

After a write that changes what a tag covers, call `self.cache.evict_tag("products").await?`: it drops the stored answers and the values with that tag. In a transaction, evict after `commit`.

The cache is in memory, 64 MiB, in each instance. `.cache_storage(CacheStorage::memory().max_size(..).max_entry_size(..))` changes the limits. With several instances implement `hworks::CacheStore` and use `CacheStorage::custom(store)`, or an eviction reaches one instance only. With a custom store a tagged entry that is meant to live longer than a day may be made again earlier.

## Database changes

`DATABASE_URL` sets the database; a new SQLite project falls back to `sqlite:app.db?mode=rwc`. A `.env` file is not read.

Once the project uses migrations, `make entity`, `make resource` and `make auth` write theirs too.

To add a field, edit the `Model` in `src/entities/<name>.rs`, then:

- Schema sync (`.sync_schema(..)` in `app()`, the default): the next start adds missing tables, columns and keys. It changes and drops nothing. Call it once for each module or crate that holds entities. SQLite gets no foreign key on a table that exists.
- Migrations: `cargo hworks make migration add_stock_to_product`, read the file, `cargo hworks migrate`. A start does not sync while a migration is pending. The first run of `make migration` writes one `create_<table>` migration for each entity instead of the named one, so run it before changing an entity. Migrations only add tables and columns; for a rename, drop or type change use `--empty` and write it. `.migrate_on_start()` applies them at start. `TestApp` applies them too.

A required column added to a table that has rows stops the start (`Cannot add a NOT NULL column with default value NULL`), and `make migration` refuses it. Make the field `Option<T>` or give it `#[sea_orm(default_value = 0)]`. An added reference has to be an `Option` without a default.

## Testing

Start with `crate::test_app().await`, as the test above does. It is in the crate root and gives `app()` its test settings: a database of its own and a test secret. Set another there, once, when `app()` reads one more variable. A project without it: write `#[cfg(test)] pub async fn test_app() -> TestApp { TestApp::new(app().database("sqlite::memory:").jwt(Jwt::hs256("a-test-secret-that-is-long-enough-for-hs256"))).await }`, without `.jwt(..)` if `app()` has none; the generators then use it. `TestApp` runs without a network.

- A project on SQLite tests on `sqlite::memory:`. One on PostgreSQL or MySQL has `.test_database(Env("TEST_DATABASE_URL"))` there: set that variable to a server on which the tests may create databases, such as `postgres://postgres:password@127.0.0.1/postgres`. Each `TestApp` makes an empty database and drops it. Never point it at a server in use, and do not swap in SQLite because a server is missing: say so instead.
- `cargo test --no-default-features` leaves out the tests that use the database. Put `#[cfg_attr(not(feature = "database-tests"), ignore = "database-tests is off")]` on each test you write that uses it, when the project has that feature.

| Need | Call |
|---|---|
| call an endpoint | `app.call::<MyEndpoint>(request).await` |
| as a user | `app.as_user(Principal::new("7").role("admin").permission("orders.write"))` |
| any method, header or body | `app.request(Method::GET, "/path").header(name, value).json(&value).send().await` |
| status, typed body | `res.status()`, `res.body()` |
| raw answer | `res.text()`, `res.json()`, `res.header("location")`, `res.problem().errors` |
| jobs | `app.queued::<C>().await`, `app.run_jobs().await` (one pass), `app.jobs().result::<C>(id).await` |
| messages | `app.sent::<C>()`, `app.published::<E>()`, `app.fake_handler::<C>(\|command\| Ok(..))` |
| services, database | `app.service::<T>()`, `let db: Db = app.services().get().unwrap();` |
| the cache | `let cache: Cache = app.service();`; each `TestApp` has its own, and an answer from the store has an `age` header |
| the user store | `let users = Users::from_services(app.services()).unwrap();` |

`Method` is `hworks::http::Method`. `call` adds a new `Idempotency-Key` to each call of an idempotent endpoint. To test that a repeat is safe, send `app.request(..).header("Idempotency-Key", "k")` twice with one body: the second answer is the first one, with the header `idempotent-replayed: true`.

## Common mistakes

- Do not derive `Deserialize` on a `#[request]` or `#[dto]` type. The macro writes it: "remove `Deserialize` from the derive".
- Do not take a type into a request with serde's own `#[derive(Deserialize)]` when it is untagged, tagged or has a flattened field: make it a `#[dto]`. In such a type the memory budget and the limits of `BigDecimal` and `Url` do not hold.
- Do not put `derive(Serialize)` above `#[response]`. The macro derives it: `error[E0119]: conflicting implementations`.
- Do not put `#[validate]` on a response: "a response is not validated, so this rule would never run".
- Do not expect an endpoint to be public. Without `allow_anonymous()` it answers 401, or, when `app()` has no sign-in method, the application does not start: "no sign-in method is configured".
- Do not use a JWT secret under 32 bytes. The application does not start.
- Do not use `time` crate types in requests and responses; they do not compile (`OffsetDateTime: JsonSchema` is not satisfied). Use `chrono` types, such as `DateTimeUtc` and `Date`.
- Do not give a PostgreSQL or MySQL URL for another machine without its TLS mode, or the application does not start: `?sslmode=verify-full` for PostgreSQL, `?ssl-mode=VERIFY_IDENTITY` for MySQL and MariaDB (`require` or `REQUIRED` to encrypt without checking the certificate, `disable` or `DISABLED` on a private network only).
- Do not write password hashing or add `argon2` or `bcrypt`. Use `Users`, or `Passwords`.
- Do not hash a session token or an API key with `Passwords`, or a password with `TokenHash`. See [Tokens of your own](#tokens-of-your-own).
- Do not call `tokens.issue` after `users.verify`, or `tokens.redeem` for a refresh. Use `users.issue` and `users.refresh`.
- Do not write the password, role, address or `disabled` column with SeaORM: the sessions go on. Use `Users`.
- Do not leave out `.users::<user::Entity>()` when `app()` has a user table: a disabled or demoted user keeps their access until the token or cookie expires.
- Do not pass a role from a request to `set_role` unchecked, and ask for the password in an endpoint that calls `set_email`.
- Do not leave `#[sea_orm(unique)]` off the address of a user entity. The application does not start.
- Do not register routes on an axum `Router` or write extractors. Write an endpoint; it is found, validated and documented.
- Do not write `/users/:id`. The application does not start: "write a parameter as {name}". The request needs a field of that name.
- Do not give one endpoint two routes. The application does not start: "has more than one route".
- Do not query `&self.db` inside a transaction. Pass `&transaction` to every query.
- Do not count rows and then insert to enforce a limit: two requests count at once. Update the parent row with a condition first, as above.
- Do not enqueue after a commit when the job must not be lost. Use `enqueue_in`.
- Do not set CORS with `App::layer`. Use `App::cors`, which replaces the `Access-Control-Allow-Origin` of an inner layer.
- Do not expect `c.cache` to keep anything on the server. Use `c.output_cache`.
- Do not forget `evict_tag` after a write: the old answer is served until its lifetime ends.
- Do not use `shared()` for an answer that differs between callers.
- Do not read the active organisation in a pre-processor or in `handle` alone: a stored answer of one organisation then goes to the same user in another. Put it in a claim with a `CallerProcessor`.
- Do not take a file that is the whole body through `App::route`: that skips sign-in, access rules, the error format and OpenAPI. Use a `RawBody` field.
- Do not call `get_or_set` inside the load of the same key. It answers 500.

## Before you finish

```sh
cargo fmt
cargo clippy --all-targets
cargo test
cargo hworks routes
```

In the output of `routes`, check that each new endpoint is there, with the intended path and access. The full command reference is `docs/cli.md` in the HWorks repository.
