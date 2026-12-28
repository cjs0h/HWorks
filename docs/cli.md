# The `cargo hworks` command

`cargo hworks` creates HWorks projects and writes their code: entities, endpoints with tests, sign-in, commands, events, jobs and migrations. It also lists an application's endpoints, applies its migrations, writes its OpenAPI document and generates a TypeScript client.

## Contents

- [Installing and invoking](#installing-and-invoking)
- [Walkthrough](#walkthrough)
- [Reference](#reference)
  - [What all generators have in common](#what-all-generators-have-in-common)
  - [Endpoints that are open to everyone](#endpoints-that-are-open-to-everyone)
  - [Fields](#fields)
  - [Types of your own](#types-of-your-own)
  - [new](#new)
  - [add, make endpoint](#add-make-endpoint)
  - [make entity](#make-entity)
  - [make resource](#make-resource)
  - [make migration](#make-migration)
  - [make command](#make-command)
  - [make job](#make-job)
  - [make event](#make-event)
  - [make handler](#make-handler)
  - [make processor](#make-processor)
  - [make group](#make-group)
  - [make service](#make-service)
  - [make middleware](#make-middleware)
  - [make auth](#make-auth)
  - [routes](#routes)
  - [migrate](#migrate)
  - [openapi](#openapi)
  - [client typescript](#client-typescript)
- [The generated project](#the-generated-project)
- [Migrations and the database](#migrations-and-the-database)
- [OpenAPI and the TypeScript client](#openapi-and-the-typescript-client)
- [What the generators do not do](#what-the-generators-do-not-do)

## Installing and invoking

You need Rust 1.98 or newer. Install the command from crates.io:

```sh
cargo install cargo-hworks
```

Run it as `cargo hworks <command>`. `cargo hworks <command> --help` lists the arguments of each command, and `cargo hworks --version` prints the version.

A new project depends on the `hworks` crate from crates.io. To work with a clone of HWorks instead, run `cargo install --path crates/cargo-hworks` in the clone. A new project then depends on the `hworks` crate of that clone by path, so keep the clone where it is, or name another folder with `--hworks-path`.

## Walkthrough

This builds a small blog API on SQLite: categories and posts, sign-in, a command, an event, a job and migrations. No database server is needed.

### 1. Create the project

```sh
cargo hworks new blog
cd blog
cargo test
```

```text
created blog
using hworks 0.1.0 from the registry
```

The project has an entity (`note`), an endpoint that lists notes, and a test for it. `cargo test` runs that one test.

### 2. Add two related resources

A resource is an entity and the endpoints to create, get, list, update and delete its rows. `--dry-run` shows what a `make` command would do and writes nothing:

```sh
cargo hworks make resource category name:string:unique 'description:text?' --dry-run
```

```text
would create src/entities/category.rs
would create src/features/categories/create.rs
would create src/features/categories/delete.rs
would create src/features/categories/get.rs
would create src/features/categories/list.rs
would create src/features/categories/mod.rs
would create src/features/categories/update.rs
would change src/entities/mod.rs
would change src/features/mod.rs
would change src/main.rs
next: set JWT_SECRET, 32 bytes or more, before the application runs; `cargo hworks make auth` adds a way to sign in
the endpoints that need a signed-in user let every such user at every row: narrow them in `configure`, for example with `c.roles(["admin"])`
```

Run it without `--dry-run`, then make posts that belong to a category:

```sh
cargo hworks make resource category name:string:unique 'description:text?'
cargo hworks make resource post title:string slug:string:unique 'body:text?' published:bool 'published_on:date?' category:ref:category --public-read --timestamps
```

| File | Holds |
|---|---|
| `src/entities/post.rs` | The SeaORM entity, its relation to `category`, and the code that sets `created_at` and `updated_at`. |
| `src/features/posts/mod.rs` | The response type, the mapping from database errors to 404, 409, 422 and 400, and the rows the tests share. |
| `src/features/posts/create.rs` | `POST /posts`, its request and validation rules, and tests. |
| `src/features/posts/get.rs` | `GET /posts/{id}` and tests. |
| `src/features/posts/list.rs` | `GET /posts?page=&per_page=` and tests. |
| `src/features/posts/update.rs` | `PUT /posts/{id}` and tests. |
| `src/features/posts/delete.rs` | `DELETE /posts/{id}` and tests. |

`--public-read` opens get and list to everyone, and lets one client address call each of them 300 times a minute. The other endpoints need a signed-in user, so the first resource also added `.jwt(Jwt::hs256(Env("JWT_SECRET")))` to `app()` in `src/main.rs`. There is nothing to register: the framework finds endpoints by itself.

### 3. Add sign-in

```sh
cargo hworks make auth
```

This writes `src/entities/user.rs` and the endpoints `register`, `login`, `refresh`, `logout`, `logout_all`, `me` and `password` with their tests in `src/features/auth/`. It adds `.refresh_tokens(..)` and `.users::<..>()` to `app()`.

### 4. Run it

```sh
export JWT_SECRET=$(openssl rand -hex 32)
cargo run
```

In another terminal:

```sh
curl -s http://127.0.0.1:3000/auth/register -H 'content-type: application/json' \
  -d '{"email":"ann@example.com","password":"correct horse"}'
curl -s http://127.0.0.1:3000/auth/login -H 'content-type: application/json' \
  -d '{"email":"ann@example.com","password":"correct horse"}'
```

Put the `access_token` of the second answer into `TOKEN`, then write data:

```sh
curl -s http://127.0.0.1:3000/categories -H "authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' -d '{"name":"rust"}'
curl -s http://127.0.0.1:3000/posts -H "authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' \
  -d '{"title":"First","slug":"first","published":true,"category_id":1}'
curl -s 'http://127.0.0.1:3000/posts?per_page=10'
```

The interactive API documentation is at `http://127.0.0.1:3000/docs`.

### 5. Add a command, an event, a job and the rest

```sh
cargo hworks make command CountPosts category:ref:category --result bigint
cargo hworks make event PostPublished post:ref:post
cargo hworks make handler AnnouncePost --event PostPublished
cargo hworks make job SendDigest category_id:int
cargo hworks make processor AuditLog --post --global
cargo hworks make service Newsletter
cargo hworks make middleware LogCommands
cargo hworks add categories/post_count --route '/categories/{id}/post_count' --name CountCategoryPosts --anonymous
```

| Command | Writes |
|---|---|
| `make command` | `src/commands/count_posts.rs`: the command, its handler and a test. |
| `make event` | `src/events/post_published.rs`: the event. |
| `make handler` | `src/handlers/announce_post.rs`: a handler that logs, and a test. |
| `make job` | `src/jobs/send_digest.rs`: a command that runs from the job queue, its handler and a test. |
| `make processor` | `src/processors/audit_log.rs`: runs after every endpoint; added to `app()`. |
| `make service` | `src/services/newsletter.rs`: a service that holds the database. |
| `make middleware` | `src/middleware/log_commands.rs`: wraps every command; added to `app()`. |
| `add` | `src/features/categories/post_count.rs`: an empty endpoint and a test. |

The handlers are stubs. The logic is yours to write. A command with a result answers 501 until you do. Here the handler of `src/commands/count_posts.rs` counts the posts of a category:

```rust
use crate::entities::post;
use hworks::prelude::*;

#[command(result = i64)]
pub struct CountPosts {
    pub category_id: i32,
}

#[command_handler]
pub struct CountPostsHandler {
    db: Db,
}

impl CommandHandler for CountPostsHandler {
    type Command = CountPosts;

    async fn handle(&self, command: CountPosts) -> Result<i64> {
        let count = post::Entity::find()
            .filter(post::Column::CategoryId.eq(command.category_id))
            .count(&self.db)
            .await?;
        Ok(count as i64)
    }
}
```

The endpoint in `src/features/categories/post_count.rs` sends the command:

```rust
use std::time::Duration;

use crate::commands::count_posts::CountPosts;
use hworks::prelude::*;

#[request]
pub struct CountCategoryPostsRequest {
    pub id: i32,
}

#[response]
pub struct CountCategoryPostsResponse {
    pub posts: i64,
}

#[endpoint]
pub struct CountCategoryPosts {
    bus: Bus,
}

impl Endpoint for CountCategoryPosts {
    type Request = CountCategoryPostsRequest;
    type Response = CountCategoryPostsResponse;

    fn configure(c: &mut Config<Self>) {
        c.get("/categories/{id}/post_count")
            .allow_anonymous()
            .throttle(300, Duration::from_secs(60));
    }

    async fn handle(&self, req: CountCategoryPostsRequest) -> Result<CountCategoryPostsResponse> {
        let command = CountPosts {
            category_id: req.id,
        };
        let posts = self.bus.send(command).await?;
        Ok(CountCategoryPostsResponse { posts })
    }
}
```

To publish the event when a post is created, give `CreatePost` in `src/features/posts/create.rs` a `bus: Bus` field, import `PostPublished`, and add before the final `Ok(..)`:

```rust,ignore
let event = PostPublished { post_id: model.id };
self.bus.publish(event).await?;
```

Then adjust the two generated tests that no longer match: in `count_posts.rs` expect a count of 0 instead of status 501, and in `post_count.rs` set `id: 1` instead of the string.

```rust,ignore
let count = app.bus().send(command).await.unwrap();

assert_eq!(count, 0);
```

`cargo test` now runs 59 tests, and all pass. Apart from the edits in this step, nothing was written by hand.

### 6. Start using migrations and add a field

Until now `.sync_schema(..)` has created the tables at start. The first `make migration` writes a migration for the table of every entity. That is all there is to write, so it writes none under the name you give, and says so:

```sh
cargo hworks make migration initial
```

```text
created src/migrations/m20261225_003214_create_category.rs
created src/migrations/m20261225_003214_create_note.rs
created src/migrations/m20261225_003214_create_post.rs
created src/migrations/m20261225_003214_create_user.rs
created src/migrations/mod.rs
changed src/main.rs
next: `cargo hworks migrate` applies it, or add `.migrate_on_start()` to `app()`
no migration `initial` was needed beyond the `create_<table>` ones: `--empty` writes a migration to fill in
```

Add a field to `Model` in `src/entities/post.rs`:

```rust,ignore
pub summary: Option<String>,
```

```sh
cargo hworks make migration add_summary_to_post
cargo hworks migrate
```

```text
created src/migrations/m20261225_003214_add_summary_to_post.rs
changed src/migrations/mod.rs
next: `cargo hworks migrate` applies it, or add `.migrate_on_start()` to `app()`
added to the table `post`: summary
```

The migration adds the column to the database that `cargo run` filled. It does not put the field into the request or response types. Add it there by hand, or see [make resource](#make-resource) for writing the endpoints again.

### 7. List the endpoints and generate a client

```sh
cargo hworks routes
cargo hworks openapi --out openapi.json
cargo hworks client typescript --out web/api.ts
```

```text
METHOD  PATH                         ENDPOINT            ACCESS     VERSION  ON
POST    /auth/login                  Login               anonymous  -        throttle
GET     /auth/me                     Me                  signed in  -        -
GET     /categories/{id}/post_count  CountCategoryPosts  anonymous  -        throttle
GET     /posts                       ListPosts           anonymous  -        throttle
POST    /posts                       CreatePost          signed in  -        -
```

(The list is cut; the application has 18 endpoints.) See [OpenAPI and the TypeScript client](#openapi-and-the-typescript-client) for calling the client.

## Reference

### What all generators have in common

`add` and `make` work on the project in the current folder: the folder with `Cargo.toml` and `src/main.rs` or `src/lib.rs`.

- A command writes all its files or none. It never overwrites a file of yours.
- Running `add` or a `make` command again, with the files as it wrote them, changes nothing. The exception is `make auth`: a second run is refused. `new` run again on a project nothing has touched says `nothing to write`. Once you have edited a file, the command that wrote it is refused.
- Existing files only gain code: `mod` lines, calls in `app()`, a dependency in `Cargo.toml`, an entry in the `Migrator`.
- Code is formatted with `rustfmt` when it is installed.
- A generated test starts the application with [`test_app()`](#tests-and-test_app) of the crate root.
- Calls are added to `fn app() -> App` in the crate root when its body is one chain starting with `App::new()`. Otherwise the command prints a `next:` line telling you what to add.
- Lines starting with `next:` are things you still have to do.
- Every `make` command and `add` accept `--dry-run`, which prints `would create` and `would change` lines and writes nothing. `new` has no `--dry-run`.

Names given to `make` are in `PascalCase` or `snake_case`, at most 64 characters: `BlogPost` and `blog_post` mean the same. The type is `BlogPost`, the file is `blog_post.rs`. Keywords, names the generated code uses (such as `Result`, `String` or `Db`; messages and parts also refuse names such as `Send` and `Json`) and names that would hide a crate (`std`, `core`, `alloc`, `hworks`, `tokio`, `sea_orm`, `tests`) are refused:

```text
error: "Result" cannot be used as a name: give an identifier in PascalCase or snake_case, at most 64 characters, that is not a keyword or a name the generated code uses
```

A command that fails prints `error: ..` and exits with a non-zero status.

### Endpoints that are open to everyone

Anyone may call what `--anonymous` and `--public-read` open, and the `GET /notes` of a new project. So each of these is written with a limit for each client address: 300 calls a minute of a `GET`, and 30 of any other method. Change the `.throttle(..)` line of the endpoint to change it. A group from `make group --anonymous` has one line for all its endpoints, 30 calls a minute, which counts for each endpoint by itself; an endpoint that needs another limit calls `.throttle(..)` too. Behind a reverse proxy all callers share one address, and so one limit, until `app()` calls `.trust_forwarded_for()`.

### Fields

`make entity`, `make resource`, `make command`, `make job` and `make event` take fields as `name:type`.

| Type | Rust type | Column in a migration | Rules in a resource's requests |
|---|---|---|---|
| `string` | `String` | `string`, with no length: `varchar(255)` on MySQL and MariaDB, `varchar` without a limit on PostgreSQL and SQLite | 1 to 255 characters |
| `string:12` | `String` | `string_len(12)` | 1 to 12 characters |
| `text` | `String` | `text` | 1 to 16,000 characters |
| `email` | `String` | `string_len(254)` | an address, at most 254 |
| `url` | `String` | `string_len(2048)`, or 768 when unique | a URL, at most 2048 or 768 |
| `smallint` | `i16` | `small_integer` | |
| `int` | `i32` | `integer` | |
| `bigint` | `i64` | `big_integer` | |
| `real` | `f32` | `float` | a number the column can hold |
| `float` | `f64` | `double` | |
| `decimal` | `Decimal` | `decimal_len(16, 4)` | at most 11 digits before the point and 4 after |
| `decimal:20,4` | `Decimal` | `decimal_len(20, 4)`, at most 28 digits in all, 16 on SQLite | the digits given |
| `bool` | `bool` | `boolean` | |
| `uuid` | `Uuid` | `uuid` | |
| `datetime` | `DateTimeUtc` | `timestamp_with_time_zone`; `datetime(6)` on MySQL | 1970 to early 2106, to the microsecond |
| `timestamp` | `DateTime`, which has no time zone | `date_time`; `datetime(6)` on MySQL | years 1 to 9999, to the microsecond |
| `date` | `Date` | `date` | years 1 to 9999 |
| `time` | `Time` | `time`; `time(6)` on MySQL | to the microsecond |
| `json` | `Json` | `json` | at most 65,535 bytes written out, no NUL, at most 31 levels, numbers within 64 bits |
| `jsonb` | `Json` | `json_binary`: `jsonb` on PostgreSQL, where it can be unique | as `json` |
| `bytes` | `Vec<u8>` | `blob` | at most 65,535 bytes |
| `inet` | `IpNetwork` | `inet`, on PostgreSQL only | |
| `macaddr` | `MacAddress` | `macaddr`, on PostgreSQL only | |
| `vector:3` | `PgVector` | `vector(3)`, on PostgreSQL only | |
| `array:<type>` | `Vec<T>` | an array, on PostgreSQL only | at most 1000 items, each with the rules of its type |
| `ref:<entity>` | the type of that entity's `id` | the column `<name>_id` with a foreign key | a row that must exist, else 422 |

Three types need a feature of `hworks` in `Cargo.toml` as well: `inet` needs `ipnetwork`, `macaddr` needs `mac_address` and `vector` needs `pgvector`. `vector` also needs the extension of that name in PostgreSQL: run `CREATE EXTENSION vector` in the database, and in `template1` of the server the tests run on.

A command refuses a type that a database of the project does not have, and names it. The databases are those of the features of `hworks`. SQLite beside another one counts only when the tests run on it. For any other type, write the entity by hand: see [Types of your own](#types-of-your-own).

Quote a field that ends in `?` on a command line, as in `'body:text?'`: zsh takes an unquoted `?` for a file pattern and stops with `no matches found`.

Modifiers:

| Written | Means |
|---|---|
| `body:text?` | Optional: `Option<T>` and a nullable column. The rules apply when a value is sent. |
| `slug:string:unique` | A unique column. A taken value answers 409. |
| `code:string?:unique` | Both. |
| `author:ref:user`, `author:ref:user?` | A required or an optional reference. The entity `user` must exist. The field is `author_id`. |

The rules in the last column of the first table are written into the requests of `make resource`. Fields of commands, events and jobs get the Rust type only, with no validation. There, every type but `string`, `text`, `email`, `url`, `smallint`, `int`, `bigint`, `real`, `float`, `bool`, `bytes`, `macaddr` and arrays of these needs a database feature (`sqlite`, `postgres` or `mysql`) on `hworks`, also as `--result` or `--stream`:

```text
error: field `at` needs hworks with a database: give it the feature sqlite, postgres or mysql in Cargo.toml
```

A field name is `snake_case`, at most 61 characters and not a keyword. Refused:

- `:unique` on `bool` and on any field of a command, event or job. On PostgreSQL also on `json`, for which `jsonb` works, and on MySQL on `json`, `jsonb`, `text`, `bytes` and a `string` of more than 768 characters.
- A reference named with `_id`: write `category:ref:category`, not `category_id:ref:category`.
- In an entity: a field named `id` or `err`, and `created_at` or `updated_at` together with `--timestamps`.
- A reference to an entity that does not exist yet. So an entity cannot point to itself from the command line.

```text
error: field `a`: `str` is not a type: use string, text, email, url, smallint, int, bigint, real, float, decimal, bool, uuid, datetime, timestamp, date, time, json, jsonb, bytes, inet, macaddr, vector, array:<type> or ref:<entity>
error: field `a`: a `bool` column cannot be unique: it would allow two rows
error: field `tags`: SQLite has no column of the type `Array`
error: field `at`: its type needs the feature `ipnetwork` of hworks: add it in Cargo.toml
error: field `category_id`: name the relation, not its column: the column gets `_id` by itself
error: field `a`: there is no entity `nothing`; make src/entities/nothing.rs first
```

### Types of your own

An entity can have any `id` and any column that SeaORM and your database take. The entity decides, and the commands follow it. Write `src/entities/<name>.rs` by hand, or change the one `make entity` wrote, and add its `mod` line:

```rust,ignore
use crate::language::Language;

pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    pub language: Language,
    #[sea_orm(column_type = "custom(\"citext\")")]
    pub nickname: String,
}
```

- `make migration` reads the column of your own type from its definition, wherever in the project it is: an enum with `DeriveActiveEnum`, a struct with `DeriveValueType` or one with `FromJsonQueryResult`. `PasswordHash` and `TokenHash` of hworks are known too.
- `FromJsonQueryResult` writes code that names `serde_json`. Put `use hworks::serde_json;` in that file, or it does not compile.
- Where it cannot tell the column, it names the line. Give the field a `column_type`:

  ```text
  next: src/entities/price.rs:10: the column of `amount: Money` is not known: say it with `#[sea_orm(column_type = "..")]`, such as "Text" or "custom(\"citext\")"
  ```

- A primary key can have any name, type and number of columns.
- `make resource` needs one key named `id`: a whole number, a `String` or a `Uuid`. Put `#[dto]` on a type of your own, so that a request and a response can hold it.
- The tests of a resource need values. For a type of which none can be told, such as a struct kept as JSON, the command writes a function `value_of_<entity>_<column>(n)` in `src/features/<plural>/mod.rs` that you fill in. A `next:` line names it.

SeaORM does not read every number from every database. PostgreSQL has no `i8`, `u8`, `u16` or `u64`, and SQLite has no `u64`:

```text
error: src/entities/price.rs:10: field `amount`: sea_orm has no `u8` on PostgreSQL: make it an `i16`, `i32` or `i64`
```

### new

Creates a project in a new folder.

```text
cargo hworks new [OPTIONS] <NAME>
```

| Argument | Default | Meaning |
|---|---|---|
| `NAME` | | Folder and package name. |
| `--db <DB>` | `sqlite` | `sqlite`, `postgres` or `mysql` (use `mysql` for MariaDB too). |
| `--test-db <DB>` | that of `--db` | What the tests run on: the database of `--db`, or `sqlite`. |
| `--hworks-path <dir>` | the release on crates.io, or the crate in the clone the command was installed from | Depend on the `hworks` crate in this folder. |
| `--auth` | off | Also do what [make auth](#make-auth) does. |

Writes `Cargo.toml`, `.gitignore`, `src/main.rs`, `src/entities/{mod,note}.rs`, `src/features/mod.rs` and `src/features/notes/{mod,list}.rs`. It does not run `git init`.

```sh
cargo hworks new shop --auth
cargo hworks new inventory --db postgres
cargo hworks new inventory --db postgres --test-db sqlite
```

With `postgres` or `mysql` the project has no default database URL, and its tests run on a server of that kind, named by `TEST_DATABASE_URL`. With `--test-db sqlite` they run on SQLite in memory when that variable is not set. See [Tests and test_app](#tests-and-test_app).

The name starts with a letter and holds ASCII letters, digits, `-` and `_`, at most 64 characters. Keywords and `alloc`, `argon2`, `build`, `core`, `deps`, `examples`, `hworks`, `incremental`, `proc-macro`, `proc_macro`, `std`, `test`, `tokio` are reserved. The target must not exist or be empty.

```text
error: "1app" is not a project name: start with a letter and use ASCII letters, digits, `-` and `_`, at most 64 characters
error: `tokio` is a reserved name: choose another
error: "/work/shop" exists and is not an empty folder
error: "/nonexistent" is not the folder of a crate
```

If you create a project inside a Cargo workspace, the command tells you to add it to the workspace's `members`.

### add, make endpoint

Adds one endpoint with a test. `cargo hworks add` and `cargo hworks make endpoint` are the same.

```text
cargo hworks add [OPTIONS] <feature/action>
```

| Argument | Default | Meaning |
|---|---|---|
| `feature/action` | | The module under `src/features/`, such as `users/create`. 2 to 8 `snake_case` parts. |
| `--method <METHOD>` | `get` | `get`, `post`, `put`, `patch` or `delete`. |
| `--route <ROUTE>` | `/<feature>` | Parameters are written `{name}`, or `{*name}` for the rest. Each becomes a `String` field of the request. |
| `--name <TypeName>` | from the path | `users/create` gives `CreateUser`, `users/list` gives `ListUsers`. |
| `--anonymous` | off | Open to everyone, with a [limit on the calls](#endpoints-that-are-open-to-everyone) of one client address. Without it a signed-in user is needed, and `.jwt(..)` is added to `app()` if there is no way to sign in. |
| `--in-group <Group>` | | [Group](#make-group) under `src/groups/` that the endpoint joins. The route then follows the prefix of the group. |
| `--dry-run` | off | Write nothing. |

Writes `src/features/<feature>/<action>.rs` and the `mod` lines. The handler returns an empty response.

```sh
cargo hworks add users/invite --method post --route /users/{id}/invite
```

```text
error: "users": give <feature>/<action>, such as users/create, with at most 8 parts
error: the route "/u/:id" is not valid: write a parameter as {name}, or {*name} for the rest
error: the route "/docs" is one hworks serves itself: give the endpoint another with --route
error: the group `Admin` has an access rule, which --anonymous cannot lift: leave out one of the two
error: "/work/blog/src/features/posts/create.rs" exists: nothing is overwritten
```

### make entity

Adds an entity, which is a table. No endpoints.

```text
cargo hworks make entity [OPTIONS] <NAME> [FIELDS]...
```

| Argument | Default | Meaning |
|---|---|---|
| `NAME` | | Such as `Post` or `blog_post`. The table has the `snake_case` name. |
| `FIELDS` | none | See [Fields](#fields). |
| `--id <ID>` | `int` | Type of `id`, see below. |
| `--timestamps` | off | Add `created_at` and `updated_at`, set in UTC on each write. |
| `--dry-run` | off | Write nothing. |

Writes `src/entities/<name>.rs` and its `mod` line. In a project with migrations it also writes the `create_<name>` migration. In a project with neither migrations nor `.sync_schema(..)` it says that nothing creates the table.

```sh
cargo hworks make entity audit_entry action:string at:datetime --id bigint --timestamps
cargo hworks make entity customer name:string --id uuid
```

| `--id` | Rust type | Who makes it |
|---|---|---|
| `int`, `bigint` | `i32`, `i64` | The database counts. |
| `smallint` | `i16` | The database counts. Not on SQLite. |
| `uuid` | `Uuid` | `before_save` of the entity, as a UUID v7, when none is set. |
| `string` | `String` | You, for each new row. With `make resource`, the client sends it. |

A UUID v7 starts with the time, so new rows go to the end of the index. It also tells anyone who sees it when the row was made. For a random one, write `Uuid::new_v4()` in `before_save`.

SeaORM runs `before_save` for `row.insert(&db)`. It does not for `Entity::insert(row)` and `insert_many`: set the id yourself there.

It needs a database feature (`sqlite`, `postgres` or `mysql`) on `hworks`:

```text
error: make entity needs hworks with a database: give it the feature sqlite, postgres or mysql in Cargo.toml
```

### make resource

Adds an entity, or takes one that exists, and writes endpoints for it with tests.

```text
cargo hworks make resource [OPTIONS] <NAME> [FIELDS]...
```

| Argument | Default | Meaning |
|---|---|---|
| `NAME` | | Name of one row, such as `post`. The folder and route are the plural: `category` gives `/categories`, `blog_post` gives `/blog-posts`. |
| `FIELDS` | none | See [Fields](#fields). Leave them out to use `src/entities/<name>.rs` as it is. |
| `--anonymous` | off | All endpoints are [open to everyone](#endpoints-that-are-open-to-everyone). |
| `--public-read` | off | Get and list are [open to everyone](#endpoints-that-are-open-to-everyone). |
| `--only <list>` | all | Some of `create,get,list,update,delete`. |
| `--id <ID>` | `int` | As in [make entity](#make-entity). Not for an existing entity. |
| `--timestamps` | off | As in `make entity`. Not for an existing entity. |
| `--dry-run` | off | Write nothing. |

Writes the entity (when you give fields), `src/features/<plural>/mod.rs` and one file for each endpoint, and the migration when the project has migrations.

| Endpoint | Answers |
|---|---|
| `POST /posts` | 201 with the row, and a `Location` header when get is made. |
| `GET /posts/{id}` | The row, or 404. |
| `GET /posts?page=1&per_page=20` | `items`, `page`, `per_page` and `total`, ordered by `id`. `per_page` is 20 by default and at most 100. |
| `PUT /posts/{id}` | Replaces every field. |
| `DELETE /posts/{id}` | 204, 404, or 409 while other rows refer to it. |

```sh
cargo hworks make resource audit_entry --only get,list --anonymous
```

Endpoints that are not open let every signed-in user at every row. Narrow them in `configure`.

To write a resource's endpoints again after you changed its entity, delete `src/features/<plural>/` and run `make resource <name>` without fields. Pass the same access options. Your edits in that folder are lost.

It needs a database, and `fn app() -> App` with `.database(..)`. Refused:

```text
error: give the fields as name:type: there is no src/entities/nothing.rs yet
error: src/entities/post.rs exists and says what a row holds: give no fields, no --timestamps and no --id
error: "/work/blog/src/features/notes/mod.rs" exists: nothing is overwritten
error: "update" cannot name a resource: its files use that name for something else
error: "doc" cannot name a resource: its endpoints would be at /docs, where the documentation of the API is
error: field `api_token` is not for every caller, and a resource would send it to them: write these endpoints by hand
error: make resource needs `fn app() -> App` with a `.database(..)` in src/main.rs
```

A field is treated as secret when its name contains `password`, `passwd`, `secret` or `token`, is `hash` or ends in `_hash`, or when it has a `#[serde(..)]` attribute. So `make resource user` is refused after `make auth`.

An entity you wrote by hand is read as it is, [types of your own](#types-of-your-own) included, and the command refuses what it cannot carry over. For example:

```text
error: src/entities/price.rs has a table, but its primary key is called `code`, not `id`, for which no endpoints are generated: write them by hand
error: cannot write tests for the reference `node_id`: it is required and leads back to itself
```

Other refused forms:

- A primary key of several columns.
- Relations written as `enum Relation` or `impl RelationTrait` instead of `BelongsTo` fields.
- A `Model` or field under a `cfg`.
- A `default_value` that is not a literal, and `sea_orm` settings the generator does not know.
- On MySQL, a date with a time or a `Time` without a `column_type` that keeps fractions, such as `"custom(\"datetime(6)\")"`, a `Decimal` without its digits, and a key or default on a `Text` or `Json` column.
- On SQLite, a `Decimal` without its digits, or with more than 16.
- A required `created_at` or `updated_at` with a `before_save` of your own.
- Required references that lead back to where they started, as two entities that each require the other.

### make migration

Writes migrations for what the entities have and the migrations lack.

```text
cargo hworks make migration [OPTIONS] <NAME>
```

| Argument | Default | Meaning |
|---|---|---|
| `NAME` | | `snake_case`, such as `add_summary_to_post`. |
| `--empty` | off | Write an empty migration to fill in. |
| `--dry-run` | off | Write nothing. |

Files are `src/migrations/m<date>_<time>_<name>.rs`, listed in `src/migrations/mod.rs`.

- The first time, it writes a `create_<table>` migration for each entity and adds `.migrations::<migrations::Migrator>()` to `app()`. It writes none called `NAME` beyond those, and says so. With `--empty`, or in a project without an entity, it writes an empty `NAME`.
- After that it creates tables for new entities and writes one migration with the columns that are new.
- When nothing is new it says so and writes nothing.

It only adds. A new column must be an `Option` or have a `default_value`, a new reference must be an `Option` without a default, and a new unique column cannot have a default. A column you removed or changed, or an index or foreign key that is missing, is refused. The refusal covers the whole run until you write that change yourself:

```text
error: src/entities/post.rs:17: no migration adds the column `summary`: rows that are there would have no value: give it a `default_value`, or make it an `Option`
error: src/entities/post.rs:9: `Model` no longer has the column `rating` that src/migrations/m20261225_003301_add_rating_to_post.rs made: write that migration by hand (`cargo hworks make migration change_post --empty`)
```

Write the change with `drop_column`, `rename_column`, `modify_column` or SQL in an empty migration. The generator then leaves that column to you.

### make command

Adds a command of the in-process bus, with its handler and a test.

```text
cargo hworks make command [OPTIONS] <NAME> [name:type]...
```

| Argument | Default | Meaning |
|---|---|---|
| `NAME` | | Such as `SumOrder`. |
| `name:type` | none | See [Fields](#fields). |
| `--result <type>` | none | Type of the result, such as `string` or `int?`. |
| `--stream <type>` | none | Type of the items of a streaming command. Not with `--result`. |
| `--dry-run` | off | Write nothing. |

Writes `src/commands/<name>.rs`. With a required result the handler answers 501 until you write it, and the test expects 501. With an optional result it returns `None`. With `--stream` it sends nothing.

```sh
cargo hworks make command Tail lines:int --stream string
```

```rust,ignore
#[command(stream = String)]
pub struct Tail {
    pub lines: i32,
}
```

No endpoint is made. Send the command from your own code through a `bus: Bus` field.

Refused: a command and a job of one name, a type with `:` for `--result` or `--stream`, and both options together.

```text
error: src/jobs/send_digest.rs has a command named `SendDigest` already: choose another name
error: --result "a:int": give a type such as string, int or int?
error: the argument '--result <type>' cannot be used with '--stream <type>'
```

### make job

Adds a command that runs from the job queue, with its handler and a test. The queue is in the database.

```text
cargo hworks make job [OPTIONS] <NAME> [name:type]...
```

| Argument | Default | Meaning |
|---|---|---|
| `NAME` | | Such as `SendWelcome`. |
| `name:type` | none | See [Fields](#fields). |
| `--dry-run` | off | Write nothing. |

Writes `src/jobs/<name>.rs`. A job can run more than once, so what the handler does must bear repeating. The test enqueues it, runs one pass with `app.run_jobs()` and looks for the result.

```sh
cargo hworks make job SendWelcome user_id:int
```

```text
error: src/commands/count_posts.rs has a command named `CountPosts` already: choose another name
```

### make event

Adds an event.

```text
cargo hworks make event [OPTIONS] <NAME> [name:type]...
```

| Argument | Default | Meaning |
|---|---|---|
| `NAME` | | Such as `OrderPlaced`. |
| `name:type` | none | See [Fields](#fields). |
| `--dry-run` | off | Write nothing. |

Writes `src/events/<name>.rs`. Publishing it is your code.

```sh
cargo hworks make event OrderPlaced order_id:int
```

### make handler

Adds a handler of an event.

```text
cargo hworks make handler [OPTIONS] --event <Event> <NAME>
```

| Argument | Default | Meaning |
|---|---|---|
| `NAME` | | Such as `SendReceipt`. |
| `--event <Event>` | required | An `#[event]` struct under `src/events/`. It must be `pub`. |
| `--dry-run` | off | Write nothing. |

Writes `src/handlers/<name>.rs`, with a test that publishes the event. When the generator cannot make a value of the event, it writes no test and says so.

```sh
cargo hworks make handler SendReceipt --event OrderPlaced
```

```text
error: there is no event `Nope` under src/events/: add it with `cargo hworks make event Nope`
error: the handler cannot be named `PostPublished`, as the event is: give it a name of its own
```

### make processor

Adds a processor that runs before or after `handle`, or one that completes the signed-in caller.

```text
cargo hworks make processor [OPTIONS] <NAME>
```

| Argument | Default | Meaning |
|---|---|---|
| `NAME` | | Such as `TenantCheck`. |
| `--post` | off | Run after `handle`, not before. |
| `--global` | off | Run for every endpoint; it is added to `app()`. |
| `--caller` | off | Run for every signed-in caller, before the access rules; it is added to `app()`. Not together with `--post` or `--global`. |
| `--dry-run` | off | Write nothing. |

Writes `src/processors/<name>.rs`: a processor that logs, and a test with a probe endpoint. Without `--global`, attach it yourself; the command prints the line:

```sh
cargo hworks make processor TenantCheck
```

```text
created src/processors/tenant_check.rs
changed src/processors/mod.rs
next: in an endpoint's `configure`, add `c.pre_processor::<crate::processors::tenant_check::TenantCheck>();`
```

With `--caller` it writes a `CallerProcessor`, which returns the caller of a request with more roles, permissions or claims than the account has, such as the organisation they are working in. It leaves the caller as they are until you write `run`. `.jwt(..)` is added to `app()` if there is no way to sign in.

```sh
cargo hworks make processor ActiveOrg --caller
```

Set `HEADER` to the header that `run` reads: OpenAPI, CORS, cached responses and the TypeScript client go by it. The [README](../README.md#callers-who-work-in-several-organisations) has a whole one. Its test signs in with a token, because `as_user` gives a caller as they are and skips caller processors; it has an application of its own, so a service that the processor needs is added there.

### make group

Adds a group: what several endpoints share, such as a prefix and who may call them.

```text
cargo hworks make group [OPTIONS] <NAME>
```

| Argument | Default | Meaning |
|---|---|---|
| `NAME` | | Such as `Admin`. |
| `--prefix <PREFIX>` | `/<name>` | What goes in front of the route of each endpoint. A parameter in it, as in `/shops/{shop}`, is a field of every request. `/` for no prefix. |
| `--roles <list>` | | Roles that may call the endpoints, any one of them, such as `admin,staff`. |
| `--anonymous` | off | Open every endpoint to everyone, with a [limit on the calls](#endpoints-that-are-open-to-everyone). Not together with `--roles`. |
| `--dry-run` | off | Write nothing. |

Writes `src/groups/<name>.rs`: the group, and a test with a probe endpoint. Whatever else an endpoint can set in `configure`, such as `.permissions(..)` or a processor, you add there yourself. With `--roles`, `.jwt(..)` is added to `app()` if there is no way to sign in.

```sh
cargo hworks make group Admin --roles admin
cargo hworks add accounts/close --method delete --route '/accounts/{id}' --in-group Admin
```

The second command writes an endpoint that calls `c.group::<Admin>()` and serves `DELETE /admin/accounts/{id}`. For `--in-group` the command reads the `configure` of the group, and of the groups it joins, so that the request has the fields of the prefix and the test signs in as someone the group lets in. It names what it cannot tell from the source:

```text
next: check the request and the test of `CloseAccount`: what `policy` in src/groups/admin.rs asks of them could not be told
```

An endpoint is in a group only when it says so. The [README](../README.md#policies-that-many-endpoints-share) shows a check that keeps the application from starting when one was forgotten.

### make service

Adds a service that endpoints and handlers can have as a field.

```text
cargo hworks make service [OPTIONS] <NAME>
```

| Argument | Default | Meaning |
|---|---|---|
| `NAME` | | Such as `Billing`. |
| `--dry-run` | off | Write nothing. |

Writes `src/services/<name>.rs` with a test. In an application with a database the service has a `db: Db` field.

```sh
cargo hworks make service Billing
```

### make middleware

Adds a middleware that wraps every command of the bus.

```text
cargo hworks make middleware [OPTIONS] <NAME>
```

| Argument | Default | Meaning |
|---|---|---|
| `NAME` | | Such as `LogCommands`. |
| `--dry-run` | off | Write nothing. |

Writes `src/middleware/<name>.rs` with a test, and adds `.command_middleware::<..>()` to `app()`.

```sh
cargo hworks make middleware LogCommands
```

### make auth

Adds accounts with passwords and sign-in by token. The accounts are kept and the passwords hashed by HWorks (`Users`). The project gets the table and the endpoints.

```text
cargo hworks make auth [--dry-run]
```

| Writes or changes | Holds |
|---|---|
| `src/entities/user.rs` | `email`, `password_hash`, `role`, `disabled`, `created_at`; `Users`, the account store of this table. |
| `src/features/auth/` | The endpoints below, the token lifetimes (access 15 minutes, refresh 7 days, a sign-in 90 days) and tests. |
| `src/main.rs` | `.jwt(..)`, `.refresh_tokens(..)` and `.users::<..>()`. |
| `src/migrations/` | A `create_user` migration, when the project has migrations. |

| Endpoint | Body | Limit for each address |
|---|---|---|
| `POST /auth/register` | `email`, `password` (8 to 128 characters) | 5 a minute |
| `POST /auth/login` | `email`, `password` | 10 a minute |
| `POST /auth/refresh` | `refresh_token`, `user_id` | 60 a minute |
| `POST /auth/logout` | `refresh_token`, `user_id`; signs out on this device | 60 a minute |
| `POST /auth/logout/all` | none; signed in; signs out on every device | none |
| `GET /auth/me` | none; signed in | none |
| `POST /auth/password` | `current_password`, `new_password` (8 to 128 characters); signed in | 5 a minute |

A new account has the role `user`; `UserEntity::principal` can add permissions and claims. No generated endpoint changes a role or disables an account: `Users::set_role` and `Users::disable` do.

`.users::<..>()` reads the caller's account for every request with a token or sign-in cookie. A changed role, and a disabled or deleted account, count from the next request on. What depends on the request too, such as the role in the organisation that a header names, is for a [caller processor](#make-processor). Callers who are not in the table, such as another service, need an `Authenticator` of their own.

`POST /auth/password` answers 204 and ends every session of the account, the caller's too: sign in again with the new password.

A sign-out and a new password end the access tokens as well, from the next request on. For that `sign_out_at_once` in `src/features/auth/mod.rs` looks the sign-in up for each request with a token. Without that line access tokens stay valid until they expire. An event stream that is open goes on.

A refresh token works once. When a used one comes back to `/auth/refresh`, somebody else may hold the tokens of that sign-in, so it ends: its user signs in again, and the account's other sign-ins stay. For ten seconds after its renewal the token used last is only refused, because a client may send a refresh twice.

A sign-in ends 90 days after it was made, however often its tokens are renewed. `sign_in_valid_for` in `src/features/auth/mod.rs` changes that.

Behind a reverse proxy, all callers share one address, and so one limit. The command prints what to do about it.

- Guesses of a password are limited for each client address, not for each account.
- Registration answers 409 for an address that is taken, so it tells whether an address has an account.
- Addresses are not verified by e-mail, and there is no password reset: HWorks sends no mail.
- An endpoint of yours that calls `Users::set_email` should ask for the password.
- A role that comes from a request must be checked before it goes to `Users::set_role`.

It needs `app()` with a database, and either `.sync_schema(..)` or migrations.

```text
error: accounts are kept in a database, and `app()` sets none: call `.database(..)` there first
error: nothing would create the user table: call `.sync_schema(..)` in `app()`, or run `cargo hworks make migration` first
error: `app()` already calls `.refresh_tokens(..)`, and make auth sets up refresh tokens itself: remove that call and run this again
error: `app()` already calls `.users::<..>()`, and make auth writes a user table of its own: remove that call and run this again
```

### routes

Lists the application's endpoints.

```text
cargo hworks routes [OPTIONS]
```

| Option | Default | Meaning |
|---|---|---|
| `--json` | off | Print JSON. |
| `-p, --package <name>` | | Package with the application, in a workspace. |
| `--bin <name>` | | Binary of the application. |
| `--features <list>` | | Cargo features to build it with. |

What an endpoint takes from its groups is included. The columns are method, path, endpoint type, who may call it, version, and what is switched on (`cache`, `output cache`, `throttle`, `idempotent`, `max body`, `form`, `upload`, `raw body` with the content types it takes, `events`). `throttle` is any of the rate limits. `cache` is `c.cache`, which sends headers; `output cache` is `c.output_cache`, which stores the response on the server.

`--json` prints these keys for each endpoint: `method`, `path`, `endpoint`, `groups` (outermost first), `access` (`anonymous`, `roles`, `permissions`, `policy`, and `sign_in_by`: the only ways to sign in there, or `null` when it names none), `version`, `deprecated_at`, `cache`, `output_cache`, `throttle`, `idempotent`, `max_body`, `form`, `upload`, `accepts` (the content types of a raw body, or `null`) and `event_stream`. `cache`, `output_cache`, `throttle` and `idempotent` are only true or false. Summaries, tags and processors are not listed.

`routes`, `migrate`, `openapi` and `client typescript` build your application with `cargo run` and have it do the job instead of serving. So `main` must call `serve()` or `into_router()` on the `App`.

```sh
cargo hworks routes --json
```

### migrate

Brings the application's database up to date: pending migrations, then `.sync_schema(..)` if set, then the framework's own tables.

```text
cargo hworks migrate [-p <name>] [--bin <name>] [--features <list>]
```

The database is the one `app()` names, so set `DATABASE_URL` as you would to run it.

```sh
cargo hworks migrate
```

```text
HWorks: applying migration `m20261225_003301_add_rating_to_post`
2026-12-25T00:33:05.497320Z  INFO sea_orm_migration::migrator::exec: Applying 1 pending migrations
2026-12-25T00:33:05.497334Z  INFO sea_orm_migration::migrator::exec: Applying migration 'm20261225_003301_add_rating_to_post'
2026-12-25T00:33:05.500375Z  INFO sea_orm_migration::migrator::exec: Migration 'm20261225_003301_add_rating_to_post' has been applied
HWorks: applied migration `m20261225_003301_add_rating_to_post`
HWorks: App::migrations: every migration is applied
HWorks: App::sync_schema: the tables of `blog::entities::*` are up to date
HWorks: HWorks' own tables are up to date: `hworks_jobs`, `hworks_job_store`, `hworks_refresh_tokens`
```

When the application cannot start, it says why:

```text
Error: HWorks cannot start:
 - App::database: the environment variable `DATABASE_URL` is not set: set it
error: `cargo run` for `migrate` failed (exit status: 1)
```

### openapi

Writes the application's OpenAPI 3.1 document.

```text
cargo hworks openapi --out <openapi.json> [OPTIONS]
```

| Option | Default | Meaning |
|---|---|---|
| `--out <file>` | required | File to write. Missing folders are made. |
| `--release <name>` | | The document of a release declared with `App::openapi_release`. |
| `-p`, `--bin`, `--features` | | As for [routes](#routes). |

```sh
cargo hworks openapi --out openapi.json
```

It needs `.openapi(title, version)` in `app()`:

```text
 - the application has no OpenAPI document: add App::openapi(title, version)
 - there is no release `v9`: declare it with App::openapi_release("v9", ..)
```

### client typescript

Generates a TypeScript client in one file.

```text
cargo hworks client typescript --out <file.ts> [OPTIONS]
```

| Option | Default | Meaning |
|---|---|---|
| `--out <file>` | required | File to write. |
| `--from <openapi.json>` | | Read this OpenAPI 3.1 document and do not build the application. |
| `--release <name>` | | Cover this release only. Not with `--from`. |
| `--tag <name>` | | Cover only the operations with this tag. Give it again for each further one. |
| `-p`, `--bin`, `--features` | | As for [routes](#routes). Not with `--from`. |

```sh
cargo hworks client typescript --out web/api.ts
cargo hworks client typescript --from openapi.json --out web/api.ts
cargo hworks client typescript --tag Partners --out partners/api.ts
```

With `--tag` the client leaves out the methods, types and API keys of everything else, for a client that you hand to others. `c.tag("Partners")` in a group tags all of its endpoints.

Parts of a document it cannot type become `unknown` and are reported as `warning:` lines.

```text
error: cannot read "missing.json": No such file or directory (os error 2)
error: the argument '--from <openapi.json>' cannot be used with '--release <name>'
error: no operation has the tag "partners": the tags are "Auth", "Partners"
```

A document that is not OpenAPI 3.1, or has an operation without an `operationId`, is refused.

## The generated project

After `new`:

```text
Cargo.toml
.gitignore
src/main.rs              app() and main
src/entities/            one file for each table
src/features/<feature>/  one file for each endpoint, with its tests
```

The generators add these when first used:

```text
src/migrations/          migrations and the Migrator
src/commands/  src/jobs/  src/events/  src/handlers/
src/processors/  src/services/  src/middleware/  src/groups/
```

Tests are in `#[cfg(test)] mod tests` at the bottom of the file they test. The tests of the `make auth` endpoints are the exception: they are in `src/features/auth/tests.rs`. Tests use `TestApp`, which runs the application without a network. `test_app()` in `src/main.rs` gives it a [database of its own](#tests-and-test_app) and a test secret. On SQLite `cargo test` needs no environment variables, on another database it needs `TEST_DATABASE_URL`.

`src/main.rs` of a new project:

```rust,ignore
#![forbid(unsafe_code)]

use hworks::prelude::*;

mod entities;
mod features;

pub fn app() -> App {
    App::new()
        .database(Env("DATABASE_URL").or("sqlite:app.db?mode=rwc"))
        .sync_schema("blog::entities::*")
        .openapi("blog", "0.1.0")
}

#[cfg(test)]
pub async fn test_app() -> TestApp {
    TestApp::new(
        app()
            .database("sqlite::memory:")
            .jwt(Jwt::hs256("a-test-secret-that-is-long-enough-for-hs256")),
    )
    .await
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    app().serve(Env("LISTEN_ADDR").or("127.0.0.1:3000")).await?;
    Ok(())
}
```

Keep `app()` as it is: a function that returns the application, apart from `main`. The tests and the generators build on it.

### Tests and test_app

Every generated test starts with `crate::test_app().await`. What your tests need in place of the real settings goes there, once: another database, a sign-in key, a fake service. When `app()` reads one more variable, such as `COOKIE_KEY`, set a test value for it in `test_app()`.

#### The database of the tests

A project on SQLite tests on `sqlite::memory:`. A project on PostgreSQL, MySQL or MariaDB tests on a server of the same kind, so that the tests see the types, keys and errors that the application will see:

```rust,ignore
app().test_database(Env("TEST_DATABASE_URL"))
```

`TEST_DATABASE_URL` names a server on which its user may create databases. Each `TestApp` makes a new, empty database there and drops it at the end, also when the test fails. The database in the URL is only connected to. `DATABASE_URL` is never used in its place. For example, with a server that keeps nothing safe and is fast because of it:

```sh
docker run --rm -d -p 127.0.0.1:5433:5432 -e POSTGRES_PASSWORD=password postgres:18 -c fsync=off -c synchronous_commit=off -c full_page_writes=off -c max_connections=500
export TEST_DATABASE_URL=postgres://postgres:password@127.0.0.1:5433/postgres
cargo test
```

To test without a server when the variable is not set, write `.test_database(Env("TEST_DATABASE_URL").or("sqlite::memory:"))`, as `new --test-db sqlite` does. `hworks` needs the feature `sqlite` under `[dev-dependencies]` for that, which `new` adds. The commands then refuse types that SQLite does not have.

#### Switching those tests off

The tests that use the database belong to the feature `database-tests` of the project, which is on unless you say otherwise:

```sh
cargo test --no-default-features
```

They are then listed as ignored, and the others run. To have them off by default, take `database-tests` out of `default` in `Cargo.toml` and run them with `cargo test --features database-tests`. Put the same line on a test of your own that uses the database:

```rust,ignore
#[tokio::test]
#[cfg_attr(not(feature = "database-tests"), ignore = "database-tests is off")]
async fn counts_the_notes() {
```

In a project without that feature the generators leave the line out.

#### Projects without test_app

The generators call `test_app()` when it is an `async fn test_app() -> TestApp` without parameters in the crate root. If `app()` calls `.without_discovery()`, the tests of processors, groups and middleware start a small application of their own instead. In a project without `test_app()`, each test sets up the application itself:

- It starts `crate::app()` with `.database("sqlite::memory:")` if `app()` has a database, and with a test secret or cookie key if `app()` signs in with one or the test needs a user.
- If hworks has no feature `sqlite` in `Cargo.toml`, the test starts with `.test_database(Env("TEST_DATABASE_URL"))` in place of `.database("sqlite::memory:")`, and a `next:` line tells you to set the variable.
- If `app()` gets its `.jwt(..)` later, the command names the tests written before that need the secret too.

### Dependency and variables

The framework comes from crates.io:

```toml
[dependencies]
hworks = { version = "0.1.0", features = ["sqlite"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

With `--hworks-path`, or when the command was installed from a clone of HWorks, the dependency is an absolute `path` instead. Change it to a version before others build the project.

| Variable | Default | Read for |
|---|---|---|
| `DATABASE_URL` | `sqlite:app.db?mode=rwc` with SQLite; none with PostgreSQL and MySQL | The database. |
| `TEST_DATABASE_URL` | none; `sqlite::memory:` with `--test-db sqlite` | The server the tests make their databases on, with PostgreSQL and MySQL. |
| `JWT_SECRET` | none | Signing tokens. At least 32 bytes. Needed once `app()` has `.jwt(..)`, which `make auth` or the first protected endpoint adds. |
| `LISTEN_ADDR` | `127.0.0.1:3000` | The address to serve on. |
| `RUST_LOG` | `info` | Log level. Logs go to stderr. |

A PostgreSQL or MySQL URL that points to another machine must say how the connection is protected, or the application does not start. PostgreSQL takes `sslmode`: `verify-full` (checks the server's certificate and name), `require` (encrypts without checking the certificate) or `disable`. MySQL and MariaDB take `ssl-mode`: `VERIFY_IDENTITY`, `REQUIRED` or `DISABLED`, with the same meanings. Use `disable` or `DISABLED` on a private network only.

```sh
export DATABASE_URL='postgres://app:password@db.example.com/app?sslmode=verify-full'
export DATABASE_URL='mysql://app:password@db.example.com/app?ssl-mode=VERIFY_IDENTITY'
```

A `.env` file is not read. Without a required variable the application does not start:

```text
Error: HWorks cannot start:
 - App::jwt: the environment variable `JWT_SECRET` is not set: set it to a value of at least 32 bytes
```

With SQLite, the `.gitignore` of a new project covers `app.db` and the lock file `app.db.hworks-lock` beside it.

## Migrations and the database

A new project uses schema sync. `.sync_schema(..)` creates the missing tables, columns and keys of the entities when the application starts. It drops and changes nothing. Call it once for each module or crate that holds entities, in any order. That is enough while you shape the data, with two limits.

A required field added to the entity of a table that has rows stops the start. On SQLite:

```text
 - the start step from `hworks::database::setup::prepare` failed: App::sync_schema: Execution Error: error returned from database: (code: 1) Cannot add a NOT NULL column with default value NULL
```

Make the field optional (`Option<i32>`), or give it a default with `#[sea_orm(default_value = 0)]`; the column is then added. With migrations it is the same: `make migration` refuses a required column without a default.

On SQLite the sync never adds a foreign key to a table that exists. It only logs a warning that names the key:

```text
HWorks: App::sync_schema: `note` has no foreign key (`owner_id`) to `owner` (`id`), which SQLite cannot add to a table that exists: a migration that rebuilds the table is needed
```

On PostgreSQL, MySQL and MariaDB it adds the key.

For controlled changes, run `make migration`. From then on:

1. Change an entity.
2. `cargo hworks make migration <name>`.
3. Read the migration, then `cargo hworks migrate`.

While a migration is pending, a start does not sync, and says so:

```text
HWorks: 1 migration is pending, so App::sync_schema did not run: run `cargo hworks migrate`
```

To apply migrations at start, add `.migrate_on_start()` to `app()`. On a server without cargo, run the built binary with `HWORKS_COMMAND=migrate`; it brings the database up to date and exits:

```sh
HWORKS_COMMAND=migrate ./target/release/blog
```

`TestApp` applies the migrations to its own database, so tests run against them.

The framework supports SQLite, PostgreSQL, MySQL and MariaDB. The walkthrough uses SQLite.

Limits:

- The migrations of the first `make migration` create a table only if it is not there, because schema sync may have made it. Their `down` does nothing.
- There is no command to revert a migration.
- Renames, drops and type changes are yours to write. Read every generated migration before you apply it.
- MySQL and MariaDB cannot roll back a change to the schema. A migration that fails part way can stay half applied.
- On SQLite, a migration that drops or rebuilds a table runs with foreign keys off. It must move or delete the dependent rows itself.

## OpenAPI and the TypeScript client

With `.openapi(..)` in `app()`, the running application serves the document at `/openapi.json` and a page to try it at `/docs`. `cargo hworks openapi` writes the same kind of document to a file without serving.

The client file has:

- An interface for each request and response. Optional request fields are optional properties; dates and times are strings.
- A file is a `File` or `Blob`. One that is the whole body (`RawBody`) is sent with its own `type`. If it has none, it goes as the content type that the endpoint accepts, or as `application/octet-stream` when that is more than one.
- `createClient(options)`, with one method for each endpoint, named after its type: `CreatePost` is `createPost`.
- `ApiError`, thrown for an answer outside 2xx, with `status`, `headers` (the `Headers` of the answer) and `problem` (the problem details body, with a `code` and `errors` by field). In an application with `.error_body(..)` it has `body` in place of `problem`: the type you gave, or `undefined` when the answer was not JSON, as from a proxy.

`error.headers.get("retry-after")` says how long to wait after a 429 or 503. A page on another origin can read that one, and headers of your own when the application names them with `Cors::expose_headers`.

It uses `fetch` and has no dependencies. A call that sends a body or headers of its own does not follow a redirect, which would pass them on to another address: it fails, and `baseUrl` has to be the address that answers. `ClientOptions` takes `baseUrl`, `token` (a string or a function that returns one), `fetch`, and `keys` when the document declares API keys sent in headers or the application has a caller processor with a `HEADER`: `keys: { "x-org-id": () => currentOrg }` sends that header with each call of an endpoint that needs a signed-in caller. A method of an endpoint with request fields takes the request and then the options, as in `listPosts(request, options?)`. A method of an endpoint without them takes the options only: `me(options?)`, `listNotes(options?)`. The options hold `signal`. Methods of idempotent endpoints also take `idempotencyKey`; event-stream endpoints return an async iterable with `opened` and `close()`.

This runs against the walkthrough's application with `node` 26:

```ts
import { ApiError, createClient } from "./api.ts";

let token: string | undefined;
const api = createClient({ baseUrl: "http://127.0.0.1:3000", token: () => token ?? "" });

const pair = await api.login({ email: "ann@example.com", password: "correct horse" });
token = pair.access_token;

const post = await api.createPost({ title: "Second", slug: "second", published: false, category_id: 1 });
console.log(post.id, post.slug);

const page = await api.listPosts({ per_page: 5 });
console.log(page.total);

try {
  await api.createPost({ title: "Again", slug: "second", published: false, category_id: 1 });
} catch (error) {
  if (!(error instanceof ApiError)) throw error;
  console.log(error.status, error.problem.errors);
}
```

```text
2 second
2
409 { slug: [ 'is taken' ] }
```

Generate the client again after you change an endpoint. It is not updated by itself. TypeScript is the only language the command generates.

## What the generators do not do

- They write no business logic. Command, job and event handlers, processors, services and `add` endpoints are stubs. No generator writes an endpoint with a `RawBody`: change the request of one from `add`. A command with a required result answers 501 until you write it.
- They connect nothing to your endpoints: no endpoint for a command, no publishing of an event, no enqueueing of a job.
- Resources have no ownership rules, filtering, search, sorting or partial update. `make resource` does not put its endpoints in a group: add `c.group::<..>()` to each.
- The only relation they write is belongs-to. There is nothing for has-many or many-to-many, and no self-reference from the command line.
- They do not update what they wrote. A field added to an entity does not appear in its endpoints, and there is no command to add an operation to a resource that exists or to remove anything.
- They refuse entities they cannot carry over faithfully. See [make resource](#make-resource).
- Migrations only add tables and columns.
- Generated tests cover the generated behaviour. When you change that behaviour, change the tests.
