//! `cargo hworks make auth`: accounts with passwords, and sign-in by token.

use std::collections::HashSet;

use super::changes::Changes;
use super::fields::{Field, Kind};
use super::reader::Entity;
use super::{chain, entity, manifest, migration, modules, render};

pub(super) const EXAMPLE: &str = "Example: cargo hworks make auth";

const USER: &str = include_str!("templates/auth/user.tmpl");
const FOLDER: &str = include_str!("templates/auth/mod.tmpl");
const TESTS: &str = include_str!("templates/auth/tests.tmpl");

const FILES: &[(&[&str], &str)] = &[
    (
        &["features", "auth", "login"],
        include_str!("templates/auth/login.tmpl"),
    ),
    (
        &["features", "auth", "logout"],
        include_str!("templates/auth/logout.tmpl"),
    ),
    (
        &["features", "auth", "me"],
        include_str!("templates/auth/me.tmpl"),
    ),
    (
        &["features", "auth", "password"],
        include_str!("templates/auth/password.tmpl"),
    ),
    (
        &["features", "auth", "refresh"],
        include_str!("templates/auth/refresh.tmpl"),
    ),
    (
        &["features", "auth", "register"],
        include_str!("templates/auth/register.tmpl"),
    ),
];

pub(super) fn plan(changes: &mut Changes) -> Result<(), String> {
    let calls = check(changes)?;
    // MySQL's `TIMESTAMP` would drop the fraction of a second and end in 2038.
    let created_at = if manifest::uses_mysql(changes)? {
        format!(
            "    #[sea_orm(column_type = \"custom(\\\"{}\\\")\")]\n",
            entity::MYSQL_DATETIME
        )
    } else {
        String::new()
    };
    let user = render(USER, &[("created_at", &created_at)]);
    modules::add(changes, &["entities", "user"], user)?;
    modules::add_folder(changes, &["features", "auth"], FOLDER.to_owned())?;
    for (path, content) in FILES {
        modules::add(changes, path, (*content).to_owned())?;
    }
    if migration::in_use(changes)? {
        migration::create_table(changes, &table())?;
    } else if calls.contains("migrations") {
        changes.next_step("no migration creates the table `user` yet: add one to your Migrator");
    }
    // Tokens need `jwt` itself, whatever else signs callers in.
    let signs = calls.contains("jwt");
    chain::add_jwt(changes)?;
    chain::add_call(
        changes,
        ".refresh_tokens(crate::features::auth::refresh_tokens())",
    )?;
    chain::add_call(changes, ".users::<crate::entities::user::Entity>()")?;
    // After the calls above: the tests build on `app()` as it will be.
    let start = function_body(&chain::test_app(changes, &[], true)?);
    let tests = render(TESTS, &[("start", &start)]);
    modules::add(changes, &["features", "auth", "tests"], tests)?;

    // An application with its own `.jwt(..)` may read its secret from elsewhere.
    let (root, _) = changes.parse(changes.project.root)?;
    if !signs || root.contains("\"JWT_SECRET\"") {
        changes.next_step(
            "the application now needs JWT_SECRET, 32 bytes or more, to start: run \
             `export JWT_SECRET=$(openssl rand -hex 32)`, then `cargo run`",
        );
    }
    let elsewhere = signs && !root.contains("\"JWT_SECRET\"");
    if elsewhere || calls.contains("cookie_auth") {
        changes.next_step(
            "every token and sign-in cookie is now looked up in the table `user`, by the caller's \
             id: a caller who is not in it, such as another service, needs an `Authenticator` of \
             its own, or remove `.users::<..>()` from `app()`",
        );
    }
    changes.next_step(
        "behind a reverse proxy every caller has the proxy's address, so all share one rate limit \
         and one address's tenth of the connections: let the proxy append the caller's address to `X-Forwarded-For` (nginx: `proxy_set_header \
         X-Forwarded-For $proxy_add_x_forwarded_for;`) and add `.trust_forwarded_for()` to \
         `app()`, only when every request comes through the proxy",
    );
    Ok(())
}

// The columns of `entities::user`, for the migration. The hash is one of text.
fn table() -> Entity {
    let column = Field::new;
    Entity {
        module: "user".to_owned(),
        table: "user".to_owned(),
        big_id: false,
        id_column: "id".to_owned(),
        stamps: Entity::stamp_columns(),
        fields: vec![
            column("email", Kind::String, false, true),
            column("password_hash", Kind::String, true, false),
            column("role", Kind::String, false, false),
            column("disabled", Kind::Bool, false, false),
            column("created_at", Kind::Datetime, false, false),
        ],
        timestamps: false,
        server: Vec::new(),
        hooked: None,
        unknown: Vec::new(),
        hidden: Vec::new(),
        lines: std::collections::BTreeMap::new(),
    }
}

// Everything that would leave the project not compiling, not starting or overruled. Gives what
// `app()` calls.
fn check(changes: &Changes) -> Result<HashSet<String>, String> {
    let root = changes.project.root;
    let Some(calls) = chain::app_calls(changes)? else {
        return Err(format!(
            "make auth adds sign-in to `app()`, and {root} has no `fn app() -> App`: write that \
             first"
        ));
    };
    if !calls.contains("database") {
        return Err(
            "accounts are kept in a database, and `app()` sets none: call `.database(..)` there \
             first"
                .to_owned(),
        );
    }
    let migrated = migration::in_use(changes)? && calls.contains("migrations");
    if !(migrated || calls.contains("sync_schema")) {
        return Err(
            "nothing would create the user table: call `.sync_schema(..)` in `app()`, or run \
             `cargo hworks make migration` first"
                .to_owned(),
        );
    }
    if calls.contains("refresh_tokens") {
        return Err(
            "`app()` already calls `.refresh_tokens(..)`, and make auth sets up refresh tokens \
             itself: remove that call and run this again"
                .to_owned(),
        );
    }
    if calls.contains("users") {
        return Err(
            "`app()` already calls `.users::<..>()`, and make auth writes a user table of its \
             own: remove that call and run this again"
                .to_owned(),
        );
    }
    Ok(calls)
}

// The `let app = ..;` of a test, as the body of a function that returns the application.
fn function_body(statement: &str) -> String {
    let lines: Vec<&str> = statement
        .lines()
        .map(|line| line.strip_prefix("    ").unwrap_or(line))
        .collect();
    lines
        .join("\n")
        .replacen("let app = ", "", 1)
        .trim_end_matches(';')
        .to_owned()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::scaffold::changes::tests::scratch;
    use crate::scaffold::reader;

    const MAIN: &str = "#![forbid(unsafe_code)]\n\nuse hworks::prelude::*;\n\nmod entities;\n\
         mod features;\n\npub fn app() -> App {\n    App::new()\n        \
         .database(Env(\"DATABASE_URL\"))\n        .sync_schema(\"p::entities::*\")\n}\n\n\
         fn main() {}\n";
    const SYNC: &str = ".sync_schema(\"p::entities::*\")";
    const MIGRATE: &str = ".migrations::<migrations::Migrator>()";
    const MIGRATOR: &str = "use hworks::sea_orm_migration::prelude::*;\n\npub struct Migrator;\n\n\
         impl MigratorTrait for Migrator {\n    fn migrations() -> Vec<Box<dyn MigrationTrait>> {\n        \
         vec![\n            // Applied in this order: the oldest first.\n        ]\n    }\n}\n";
    const JWT: &str = ".jwt(Jwt::hs256(Env(\"JWT_SECRET\")))";
    const REFRESH: &str = ".refresh_tokens(crate::features::auth::refresh_tokens())";
    const USERS: &str = ".users::<crate::entities::user::Entity>()";
    const LOOKED_UP: &str = "is now looked up in the table `user`";
    const MANIFEST: &str = "[package]\nname = \"p\"\n\n[dependencies]\nhworks = \"0.1\"\n";

    // A project as `new` lays it out, with `main` and `manifest` and the files of `more`.
    fn project(main: &str, manifest: &str, more: &[(&str, &str)]) -> PathBuf {
        let folder = scratch("auth");
        let files = [
            ("Cargo.toml", manifest),
            ("src/main.rs", main),
            ("src/entities/mod.rs", "pub mod note;\n"),
            ("src/features/mod.rs", "pub mod notes;\n"),
        ];
        for (file, content) in files.iter().chain(more) {
            let path = folder.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        folder
    }

    fn planned(folder: &Path) -> Result<Changes, String> {
        let mut changes = Changes::start(folder);
        plan(&mut changes)?;
        Ok(changes)
    }

    fn holds(changes: &Changes, file: &str) -> String {
        changes.read(file).unwrap().unwrap()
    }

    fn says(changes: &Changes, part: &str) -> bool {
        changes.notes().iter().any(|note| note.contains(part))
    }

    // The migration of the plan that creates the user table.
    fn migration_of(changes: &Changes) -> Option<String> {
        let files = changes.files_in("src/migrations").unwrap();
        let file = files
            .iter()
            .find(|file| file.ends_with("_create_user.rs"))?;
        Some(holds(changes, file))
    }

    #[test]
    fn a_project_gets_the_files_and_the_calls() {
        let folder = project(MAIN, MANIFEST, &[]);

        let changes = planned(&folder).unwrap();

        let main = holds(&changes, "src/main.rs");
        assert!(!main.contains("mod services;"), "{main}");
        let chain = format!("{SYNC}\n        {JWT}\n        {REFRESH}\n        {USERS}\n}}");
        assert!(main.contains(&chain), "{main}");
        // The accounts and the hashing are HWorks': the project needs no crate of its own.
        assert_eq!(holds(&changes, "Cargo.toml"), MANIFEST);
        assert_eq!(
            holds(&changes, "src/entities/mod.rs"),
            "pub mod note;\npub mod user;\n"
        );
        assert!(
            !changes
                .files_in("src")
                .unwrap()
                .iter()
                .any(|file| file.contains("services"))
        );
        assert_eq!(
            holds(&changes, "src/features/mod.rs"),
            "pub mod auth;\npub mod notes;\n"
        );
        assert_eq!(holds(&changes, "src/features/auth/mod.rs"), FOLDER);
        let tests = holds(&changes, "src/features/auth/tests.rs");
        assert!(
            tests.contains(
                "async fn start() -> TestApp {\n    TestApp::new(\n        crate::app()\n            \
                 .database(\"sqlite::memory:\")\n            \
                 .jwt(Jwt::hs256(\"a-test-secret-that-is-long-enough-for-hs256\")),\n    )\n    \
                 .await\n}\n"
            ),
            "{tests}"
        );
        let user = holds(&changes, "src/entities/user.rs");
        assert!(
            !user.contains("datetime(6)") && !user.contains("@@"),
            "{user}"
        );
        assert_eq!(migration_of(&changes), None);
        assert!(says(&changes, "export JWT_SECRET=$(openssl rand -hex 32)"));
        assert!(!says(&changes, LOOKED_UP), "nobody signed in before");
        assert!(!says(&changes, "make auth"), "{:?}", changes.notes());
        assert!(!folder.join("src/features/auth").exists(), "only planned");
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn what_is_written_is_safe_to_ship() {
        let folder = project(MAIN, MANIFEST, &[]);

        let changes = planned(&folder).unwrap();

        let file = |name: &str| holds(&changes, &format!("src/features/auth/{name}.rs"));
        // What is open to anyone, or checks a password, is throttled by client address.
        for (name, hits) in [
            ("register", 5),
            ("login", 10),
            ("refresh", 60),
            ("logout", 60),
        ] {
            let text = file(name);
            assert!(text.contains("allow_anonymous()"), "{name}");
            let throttle = format!(".throttle({hits}, Duration::from_secs(60))");
            assert!(text.contains(&throttle), "{name}");
        }
        for name in ["register", "login"] {
            assert!(file(name).contains("deserialize_with = \"hworks::trimmed_lowercase\""));
        }
        let password = file("password");
        assert!(password.contains(".throttle(5, Duration::from_secs(60))"));
        assert!(!password.contains("allow_anonymous"));
        assert!(password.contains("length(min = 8, max = 128)"));
        let register = file("register");
        let request = &register[..register.find("pub struct RegisterResponse").unwrap()];
        assert!(!request.contains("role"), "{request}");
        assert!(request.contains("length(min = 8, max = 128)"));
        assert!(!file("me").contains("allow_anonymous"));
        // The environment alone gives the secret; a test module alone holds one as text.
        assert!(FOLDER.contains("#[cfg(test)]\nmod tests;"));
        for (path, text) in FILES.iter().chain(&[(&["mod"][..], FOLDER)]) {
            assert!(
                !text.contains("Jwt::") && !text.contains("-secret-"),
                "{path:?}"
            );
        }
        assert!(holds(&changes, "src/main.rs").contains(JWT));
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_sign_in_that_is_there_is_kept() {
        for (there, told) in [
            (".jwt(Jwt::hs256(Env(\"JWT_SECRET\")))", true),
            (".jwt(Jwt::hs256(Env(\"MY_KEY\")).issuer(\"me\"))", false),
        ] {
            let main = MAIN.replace(SYNC, &format!("{SYNC}\n        {there}"));
            let folder = project(&main, MANIFEST, &[]);

            let changes = planned(&folder).unwrap();

            let main = holds(&changes, "src/main.rs");
            assert_eq!(main.matches(".jwt(").count(), 1, "{main}");
            assert!(main.contains(REFRESH) && main.contains(USERS), "{main}");
            assert_eq!(says(&changes, "JWT_SECRET"), told, "{there}");
            assert_eq!(says(&changes, LOOKED_UP), !told, "{there}");
            fs::remove_dir_all(folder).unwrap();
        }
    }

    // Tokens need `jwt`, whatever else signs callers in.
    #[test]
    fn a_project_that_signs_in_by_cookie_gets_tokens_too() {
        let main = MAIN.replace(SYNC, &format!("{SYNC}\n        .cookie_auth(mine())"));
        let folder = project(&main, MANIFEST, &[]);

        let changes = planned(&folder).unwrap();

        let main = holds(&changes, "src/main.rs");
        assert!(main.contains(JWT), "{main}");
        // Told once, and not to run the command that is running.
        assert!(says(&changes, "export JWT_SECRET"));
        assert!(says(&changes, LOOKED_UP));
        assert!(!says(&changes, "make auth"), "{:?}", changes.notes());
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_project_with_migrations_gets_one_for_the_user_table() {
        let migrator = [("src/migrations/mod.rs", MIGRATOR)];
        // Tables from migrations alone, and from both.
        for calls in [MIGRATE.to_owned(), format!("{SYNC}\n        {MIGRATE}")] {
            let folder = project(&MAIN.replace(SYNC, &calls), MANIFEST, &migrator);

            let changes = planned(&folder).unwrap();

            let migration = migration_of(&changes).unwrap();
            for column in [
                ".col(pk_auto(\"id\"))",
                ".col(string_uniq(\"email\"))",
                ".col(string_null(\"password_hash\"))",
                ".col(string(\"role\"))",
                ".col(boolean(\"disabled\"))",
                ".col(timestamp_with_time_zone(\"created_at\"))",
            ] {
                assert!(migration.contains(column), "{column}: {migration}");
            }
            assert!(!migration.contains("if_not_exists"), "{migration}");
            let list = holds(&changes, "src/migrations/mod.rs");
            assert!(list.contains("_create_user::Migration),"), "{list}");
            assert!(says(&changes, "`cargo hworks migrate`"));

            // Each field of the entity has its column.
            let entity = reader::read(&changes, "user").unwrap();
            let fields = entity.fields.iter().map(Field::column);
            let names: Vec<String> = fields
                .chain(entity.unknown.into_iter().map(|field| field.name))
                .collect();
            assert_eq!(names.len(), table().fields.len(), "{names:?}");
            for name in names {
                assert!(migration.contains(&format!("\"{name}\"")), "{name}");
            }
            fs::remove_dir_all(folder).unwrap();
        }
    }

    #[test]
    fn a_migrator_elsewhere_is_left_alone() {
        let main = MAIN.replace(
            SYNC,
            &format!("{SYNC}\n        .migrations::<other::Migrator>()"),
        );
        let folder = project(&main, MANIFEST, &[]);

        let changes = planned(&folder).unwrap();

        assert_eq!(migration_of(&changes), None);
        assert!(says(&changes, "add one to your Migrator"));
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn dates_on_mysql_keep_their_fraction() {
        let manifest = MANIFEST.replace(
            "hworks = \"0.1\"",
            "hworks = { version = \"0.1\", features = [\"mysql\"] }",
        );
        let migrator = [("src/migrations/mod.rs", MIGRATOR)];
        let folder = project(&MAIN.replace(SYNC, MIGRATE), &manifest, &migrator);

        let changes = planned(&folder).unwrap();

        let user = holds(&changes, "src/entities/user.rs");
        assert!(
            user.contains(
                "    #[sea_orm(column_type = \"custom(\\\"datetime(6)\\\")\")]\n    pub created_at"
            ),
            "{user}"
        );
        let migration = migration_of(&changes).unwrap();
        assert!(
            migration.contains("custom(\"created_at\", \"datetime(6)\")"),
            "{migration}"
        );
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_project_that_cannot_take_accounts_is_refused() {
        let no_app = "mod features;\n\nfn main() {}\n";
        let no_database =
            MAIN.replace(".database(Env(\"DATABASE_URL\"))", ".openapi(\"p\", \"1\")");
        let no_tables = MAIN.replace(SYNC, ".openapi(\"p\", \"1\")");
        let no_migrator = MAIN.replace(SYNC, MIGRATE);
        let refreshes = MAIN.replace(SYNC, &format!("{SYNC}\n        .refresh_tokens(mine())"));
        let looks_up = MAIN.replace(SYNC, &format!("{SYNC}\n        .users::<mine::Entity>()"));
        let migrator = ("src/migrations/mod.rs", MIGRATOR);
        let nothing = "nothing would create the user table";

        for (main, manifest, more, why) in [
            (no_app, MANIFEST, None, "has no `fn app() -> App`"),
            (&no_database, MANIFEST, None, "call `.database(..)`"),
            (&no_tables, MANIFEST, None, nothing),
            // A Migrator that `app()` does not run, and the other way round.
            (&no_tables, MANIFEST, Some(migrator), nothing),
            (&no_migrator, MANIFEST, None, nothing),
            (
                &refreshes,
                MANIFEST,
                None,
                "already calls `.refresh_tokens(..)`",
            ),
            (&looks_up, MANIFEST, None, "already calls `.users::<..>()`"),
        ] {
            let folder = project(main, manifest, more.as_slice());
            let error = planned(&folder).err().unwrap();
            assert!(error.contains(why), "{why}: {error}");
            fs::remove_dir_all(folder).unwrap();
        }
    }

    #[test]
    fn a_file_that_is_there_is_not_replaced() {
        for file in [
            "src/entities/user.rs",
            "src/features/auth.rs",
            "src/features/auth/mod.rs",
            "src/features/auth/login.rs",
            "src/features/auth/password.rs",
            "src/features/auth/tests.rs",
        ] {
            let folder = project(MAIN, MANIFEST, &[(file, "")]);
            let error = planned(&folder).err().unwrap();
            assert!(error.contains("exists"), "{file}: {error}");
            fs::remove_dir_all(folder).unwrap();
        }
    }

    #[test]
    fn a_chain_that_is_not_certain_gets_the_lines_to_add() {
        let main = "mod entities;\nmod features;\n\nfn app() -> App {\n    \
                    let app = App::new().database(\"x\").sync_schema(\"p::entities::*\");\n    \
                    app\n}\n";
        let folder = project(main, MANIFEST, &[]);

        let changes = planned(&folder).unwrap();

        assert!(!holds(&changes, "src/main.rs").contains(".jwt("));
        for call in [
            ".jwt(hworks::Jwt::hs256(hworks::Env(\"JWT_SECRET\")))",
            REFRESH,
        ] {
            let step = format!("next: add `{call}` to the application that `app()` returns");
            assert!(changes.notes().contains(&step), "{:?}", changes.notes());
        }
        fs::remove_dir_all(folder).unwrap();
    }
}
