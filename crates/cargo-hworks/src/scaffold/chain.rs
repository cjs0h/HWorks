//! The application that `app()` in the crate root builds: what it sets up, a call added to it,
//! and how a test builds on it.

use std::collections::HashSet;
use std::fs;

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::ToTokens;
use syn::spanned::Spanned;
use syn::{Expr, Item, ItemFn, Path, ReturnType, Stmt, Type};

use super::changes::Changes;
use super::manifest;

const SECRET: &str = ".jwt(Jwt::hs256(\"a-test-secret-that-is-long-enough-for-hs256\"))";
// How an application starts that shares nothing with `app()`, its database neither.
const ISOLATED: &str = ".without_discovery()";

/// The feature of a new project that its tests with a database need.
const DATABASE_TESTS: &str = "database-tests";
const TEST: &str = "#[tokio::test]";
const SWITCH: &str =
    "#[cfg_attr(not(feature = \"database-tests\"), ignore = \"database-tests is off\")]";

// An `app()` that returns something else, such as an axum router, is not the application.
fn app_function(file: &syn::File) -> Option<&ItemFn> {
    file.items.iter().find_map(|item| match item {
        Item::Fn(function)
            if function.sig.ident == "app"
                && function.sig.inputs.is_empty()
                && function.sig.asyncness.is_none()
                && returns(&function.sig.output, "App") =>
        {
            Some(function)
        }
        _ => None,
    })
}

fn returns(output: &ReturnType, name: &str) -> bool {
    matches!(output, ReturnType::Type(_, returned)
        if matches!(&**returned, Type::Path(path)
            if path.path.segments.last().is_some_and(|last| last.ident == name)))
}

/// The methods the crate root calls outside its modules, such as `database` or `jwt`; `None`
/// without a `fn app() -> App`.
pub(super) fn app_calls(changes: &Changes) -> Result<Option<HashSet<String>>, String> {
    let (_, file) = changes.parse(changes.project.root)?;
    if app_function(&file).is_none() {
        return Ok(None);
    }
    let mut calls = HashSet::new();
    for item in file.items.iter().filter(|item| !is_for_tests(item)) {
        method_calls(item.to_token_stream(), &mut calls);
    }
    Ok(Some(calls))
}

fn is_for_tests(item: &Item) -> bool {
    matches!(item, Item::Fn(function) if function.sig.ident == "test_app"
    || function.attrs.iter().any(|attribute| {
        attribute.path().is_ident("cfg")
            && attribute.parse_args::<Path>().is_ok_and(|only| only.is_ident("test"))
    }))
}

fn test_function(file: &syn::File) -> Option<&ItemFn> {
    file.items.iter().find_map(|item| match item {
        Item::Fn(function)
            if function.sig.ident == "test_app"
                && function.sig.inputs.is_empty()
                && function.sig.asyncness.is_some()
                && returns(&function.sig.output, "TestApp") =>
        {
            Some(function)
        }
        _ => None,
    })
}

// The names of the methods called outside inline modules such as `mod tests`.
fn method_calls(tokens: TokenStream, calls: &mut HashSet<String>) {
    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    for (number, token) in tokens.iter().enumerate() {
        match token {
            TokenTree::Group(group) => {
                let module = group.delimiter() == Delimiter::Brace
                    && number >= 2
                    && matches!(&tokens[number - 2], TokenTree::Ident(word) if word == "mod");
                if !module {
                    method_calls(group.stream(), calls);
                }
            }
            TokenTree::Ident(word) => {
                let dot = number > 0
                    && matches!(&tokens[number - 1], TokenTree::Punct(p) if p.as_char() == '.');
                // `.name(..)` and `.name::<T>(..)`.
                let called = match tokens.get(number + 1) {
                    Some(TokenTree::Group(group)) => group.delimiter() == Delimiter::Parenthesis,
                    Some(TokenTree::Punct(p)) => p.as_char() == ':',
                    _ => false,
                };
                if dot && called {
                    calls.insert(word.to_string());
                }
            }
            _ => {}
        }
    }
}

/// Adds `call`, such as `.migrations::<migrations::Migrator>()`, to the chain that `app()`
/// returns, unless it is there. A crate root that `cargo fmt` leaves alone stays one that it
/// leaves alone. When the chain cannot be found with certainty the line is printed as a next step
/// instead, and `false` returned.
pub(super) fn add_call(changes: &mut Changes, call: &str) -> Result<bool, String> {
    let root = changes.project.root;
    let (text, file) = changes.parse(root)?;
    let chain = app_function(&file).and_then(chain_of);
    let Some(chain) = chain else {
        return Ok(by_hand(changes, call));
    };
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let squeeze = |text: &str| text.split_whitespace().collect::<String>();
    let there = lines
        .get(chain.first_line - 1..chain.end_line)
        .map(<[&str]>::concat)
        .unwrap_or_default();
    if squeeze(&there).contains(&squeeze(call)) {
        return Ok(true);
    }
    // Put right after the chain, the call is laid out by rustfmt, whatever shape the chain has.
    // That lays out the whole file, so only one that rustfmt would not change otherwise.
    if changes.formatted(&text).as_deref() == Some(text.as_str())
        && let Some(end) = offset(&lines, chain.end_line, chain.end_column)
    {
        let (head, tail) = text.split_at(end);
        let joined = format!("{head}{call}{tail}");
        // rustfmt leaves a whole chain as written when it cannot fit a part of it, such as a
        // long path: the call would stay glued to the one before it.
        let glued = |new: &str| {
            new == joined
                && (chain.first_line != chain.end_line
                    || new
                        .lines()
                        .any(|line| line.len() > 100 && line.contains(call)))
        };
        if let Some(new) = changes.formatted(&joined).filter(|new| !glued(new)) {
            changes.reshape(root, new)?;
            return Ok(true);
        }
    }
    match on_its_own_line(&text, &chain, call) {
        Some(new) => {
            changes.edit(root, new)?;
            Ok(true)
        }
        None => Ok(by_hand(changes, call)),
    }
}

fn by_hand(changes: &mut Changes, call: &str) -> bool {
    changes.next_step(format!(
        "add `{call}` to the application that `app()` returns"
    ));
    false
}

// Where the chain of calls on `App::new()` is that is all of `app()`.
struct Chain {
    first_line: usize,
    end_line: usize,
    end_column: usize,
    // The line with the name of the last method, when there is one.
    last_method: Option<usize>,
}

fn chain_of(function: &ItemFn) -> Option<Chain> {
    let [Stmt::Expr(chain, None)] = function.block.stmts.as_slice() else {
        return None;
    };
    let mut receiver = chain;
    let mut last_method = None;
    while let Expr::MethodCall(method) = receiver {
        last_method.get_or_insert(method.method.span().start().line);
        receiver = &method.receiver;
    }
    let Expr::Call(new) = receiver else {
        return None;
    };
    let Expr::Path(path) = &*new.func else {
        return None;
    };
    let mut names = path
        .path
        .segments
        .iter()
        .rev()
        .map(|segment| &segment.ident);
    if !(names.next()? == "new" && names.next()? == "App") {
        return None;
    }
    let (start, end) = (chain.span().start(), chain.span().end());
    Some(Chain {
        first_line: start.line,
        end_line: end.line,
        end_column: end.column,
        last_method,
    })
}

// The byte at a line and column of `proc-macro2`, which counts characters and does not count a
// byte order mark.
fn offset(lines: &[&str], line: usize, column: usize) -> Option<usize> {
    let before: usize = lines.get(..line - 1)?.iter().map(|line| line.len()).sum();
    let text = lines.get(line - 1)?;
    let text = if line == 1 {
        text.trim_start_matches('\u{feff}')
    } else {
        text
    };
    let mark = lines[line - 1].len() - text.len();
    let within = text
        .char_indices()
        .nth(column)
        .map_or(text.len(), |(at, _)| at);
    Some(before + mark + within)
}

// Without rustfmt, or in a file it would change anyway: the call on a line of its own, when the
// chain ends its line.
fn on_its_own_line(text: &str, chain: &Chain, call: &str) -> Option<String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let ending = lines.get(chain.end_line - 1)?;
    let after: String = ending.chars().skip(chain.end_column).collect();
    if !(after.trim().is_empty() || after.trim().starts_with("//")) {
        return None;
    }
    let indent_of = |line: &str| line[..line.len() - line.trim_start().len()].to_owned();
    // As the other calls are indented; four more than `App::new()` when none has its own line.
    let indent = chain
        .last_method
        .and_then(|line| lines.get(line - 1))
        .filter(|line| line.trim_start().starts_with('.'))
        .map(|line| indent_of(line))
        .unwrap_or_else(|| format!("{}    ", indent_of(lines[chain.first_line - 1])));
    let at: usize = lines
        .iter()
        .take(chain.end_line)
        .map(|line| line.len())
        .sum();
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let (head, tail) = text.split_at(at);
    if !head.ends_with('\n') {
        return None;
    }
    Some(format!("{head}{indent}{call}{newline}{tail}"))
}

/// Gives `app()` a way to tell who a caller is when it has none, since an application that has a
/// protected endpoint and no such way does not start. Without the secret it does not start either.
pub(super) fn require_sign_in(changes: &mut Changes) -> Result<(), String> {
    let others = ["cookie_auth", "authenticator", "authenticator_with"];
    let calls = app_calls(changes)?;
    let signed = calls.is_some_and(|calls| others.iter().any(|way| calls.contains(*way)));
    if !signed && add_jwt(changes)? {
        changes.next_step(
            "set JWT_SECRET, 32 bytes or more, before the application runs; `cargo hworks make \
             auth` adds a way to sign in",
        );
    }
    Ok(())
}

/// Adds `.jwt(..)`, its secret from the environment, to an `app()` that has none, whatever else
/// signs callers in. Gives whether the call went in.
pub(super) fn add_jwt(changes: &mut Changes) -> Result<bool, String> {
    if app_calls(changes)?.is_none_or(|calls| calls.contains("jwt")) {
        return Ok(false);
    }
    let (text, _) = changes.parse(changes.project.root)?;
    let prelude = text.contains("hworks::prelude::*");
    let call = if prelude {
        ".jwt(Jwt::hs256(Env(\"JWT_SECRET\")))"
    } else {
        ".jwt(hworks::Jwt::hs256(hworks::Env(\"JWT_SECRET\")))"
    };
    let added = add_call(changes, call)?;
    if added {
        let secret = if prelude {
            SECRET.to_owned()
        } else {
            SECRET.replace("Jwt::", "hworks::Jwt::")
        };
        sign_tests_in(changes, &secret)?;
    }
    Ok(added)
}

fn sign_tests_in(changes: &mut Changes, secret: &str) -> Result<(), String> {
    let (_, file) = changes.parse(changes.project.root)?;
    if let Some(function) = test_function(&file) {
        let mut calls = HashSet::new();
        method_calls(function.to_token_stream(), &mut calls);
        if !calls.contains("jwt") {
            changes.next_step(format!(
                "add `{secret}` to the application that `test_app()` starts: `app()` now reads \
                 JWT_SECRET"
            ));
        }
        return Ok(());
    }
    let files = starting_app(changes, "src");
    if !files.is_empty() {
        changes.next_step(format!(
            "add `{secret}` to `crate::app()` in the tests of {}: `app()` now reads JWT_SECRET",
            files.join(", ")
        ));
    }
    Ok(())
}

fn starting_app(changes: &Changes, folder: &str) -> Vec<String> {
    let entries = changes.project.path(folder).ok().map(fs::read_dir);
    let mut found = Vec::new();
    for entry in entries.into_iter().flatten().flatten().flatten() {
        let (Ok(kind), Ok(name)) = (entry.file_type(), entry.file_name().into_string()) else {
            continue;
        };
        let name = format!("{folder}/{name}");
        if kind.is_dir() {
            found.extend(starting_app(changes, &name));
        } else if name.ends_with(".rs")
            && let Ok(Some(text)) = changes.read(&name)
            && text.contains("TestApp::new(")
            && text.contains("crate::app()")
            && !text.contains(".jwt(")
        {
            found.push(name);
        }
    }
    found.sort();
    found
}

/// The statement `let app = ..;` for a test function in `mod tests`, indented as rustfmt leaves
/// it, without a final newline.
///
/// `own` is what an application needs that has only what is tested, for a project without `app()`.
pub(super) fn test_app(
    changes: &mut Changes,
    own: &[String],
    signed: bool,
) -> Result<String, String> {
    let (_, file) = changes.parse(changes.project.root)?;
    if test_function(&file).is_some() {
        return Ok("        let app = crate::test_app().await;".to_owned());
    }
    let Some(calls) = app_calls(changes)? else {
        return Ok(isolated(own, signed));
    };
    let mut settings = Vec::new();
    // A setting of several lines goes first, or rustfmt would lay the chain out anew.
    if calls.contains("cookie_auth") {
        settings.push(
            ".cookie_auth(\n                    \
             CookieAuth::new(\"a-test-key-that-is-long-enough-for-cookies\")\n                        \
             .valid_for(std::time::Duration::from_secs(3600)),\n                )"
                .to_owned(),
        );
    }
    if calls.contains("database") {
        if manifest::tests_lack_sqlite(changes)? {
            settings.push(".test_database(Env(\"TEST_DATABASE_URL\"))".to_owned());
            changes.next_step(server_for_tests(manifest::uses_mysql(changes)?));
        } else {
            settings.push(".database(\"sqlite::memory:\")".to_owned());
        }
    }
    if calls.contains("jwt") || (signed && !calls.contains("cookie_auth")) {
        settings.push(SECRET.to_owned());
    }
    Ok(statement("crate::app()", &settings))
}

/// Whether a test that a generator writes runs on SQLite.
pub(super) fn tests_use_sqlite(changes: &Changes) -> Result<bool, String> {
    let (_, file) = changes.parse(changes.project.root)?;
    if let Some(function) = test_function(&file) {
        return Ok(function.to_token_stream().to_string().contains("\"sqlite:"));
    }
    let database = app_calls(changes)?.is_some_and(|calls| calls.contains("database"));
    Ok(database && !manifest::tests_lack_sqlite(changes)?)
}

/// What to do before `cargo test` where the tests run on a server.
pub(super) fn server_for_tests(mysql: bool) -> String {
    let url = match mysql {
        true => "mysql://root:password@127.0.0.1/mysql",
        false => "postgres://postgres:password@127.0.0.1/postgres",
    };
    format!(
        "before `cargo test`, set TEST_DATABASE_URL to the URL of a server on which the tests may \
         create databases, such as {url}: each test gets a new one, and nothing else on the \
         server is touched"
    )
}

/// `source`, its tests ignored without the feature `database-tests` if they use a database and
/// the project has the feature.
pub(super) fn switched(changes: &Changes, source: String) -> Result<String, String> {
    if !source.contains(TEST)
        || source.contains(ISOLATED)
        || !manifest::has_feature(changes, DATABASE_TESTS)?
        || !app_calls(changes)?.is_some_and(|calls| calls.contains("database"))
    {
        return Ok(source);
    }
    let switched = source.split_inclusive('\n').map(|line| {
        if line.trim() == TEST {
            format!("{line}{}", line.replace(TEST, SWITCH))
        } else {
            line.to_owned()
        }
    });
    Ok(switched.collect())
}

pub(super) fn isolated(own: &[String], signed: bool) -> String {
    let mut settings = vec![ISOLATED.to_owned()];
    settings.extend_from_slice(own);
    if signed {
        settings.push(SECRET.to_owned());
    }
    statement("App::new()", &settings)
}

// Laid out as rustfmt would.
fn statement(start: &str, settings: &[String]) -> String {
    match settings {
        [] => format!("        let app = TestApp::new({start}).await;"),
        [only] if start.len() + only.len() <= 60 => {
            format!("        let app = TestApp::new({start}{only}).await;")
        }
        _ => {
            let settings: String = settings
                .iter()
                .map(|setting| format!("\n                {setting}"))
                .collect();
            format!(
                "        let app = TestApp::new(\n            {start}{settings},\n        )\n        \
                 .await;"
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::scaffold::changes::tests::scratch;

    const CALL: &str = ".migrations::<migrations::Migrator>()";

    fn added(main: &str) -> (bool, String) {
        let folder = scratch("chain");
        fs::create_dir(folder.join("src")).unwrap();
        fs::write(folder.join("src/main.rs"), main).unwrap();
        let mut changes = Changes::start(&folder);
        let added = add_call(&mut changes, CALL).unwrap();
        let text = changes.read("src/main.rs").unwrap().unwrap();
        fs::remove_dir_all(folder).unwrap();
        (added, text)
    }

    #[test]
    fn a_call_goes_at_the_end_of_the_chain() {
        let main = "pub fn app() -> App {\n    App::new()\n        .database(\"x\") // kept\n        \
                    .openapi(\n            \"a\",\n        ) // kept too\n}\n";
        let (ok, text) = added(main);
        assert!(ok);
        assert_eq!(
            text,
            main.replace("// kept too\n", &format!("// kept too\n        {CALL}\n"))
        );
        assert_eq!(added(&text), (true, text.clone()));

        let (ok, text) = added("fn app() -> hworks::App {\r\n    hworks::App::new()\r\n}\r\n");
        assert!(ok);
        assert_eq!(
            text,
            format!(
                "fn app() -> hworks::App {{\r\n    hworks::App::new()\r\n        {CALL}\r\n}}\r\n"
            )
        );
    }

    // `cargo fmt` would leave each of these alone, before and after.
    #[test]
    fn a_formatted_chain_of_any_shape_stays_formatted() {
        for main in [
            "fn app() -> App {\n    App::new()\n}\n",
            "fn app() -> App {\n    App::new().database(\"sqlite::memory:\")\n}\n",
            "use hworks::prelude::*;\n\nmod features;\n\npub fn app() -> App {\n    \
             App::new().openapi(\"a\", \"1\")\n}\n",
            "fn app() -> App {\n    App::new()\n        .database(\"sqlite::memory:\")\n        \
             // The document.\n        .openapi(\"a\", \"1\")\n}\n",
            "fn app() -> App {\n    App::new().database(\"x\") // kept\n}\n",
        ] {
            let folder = scratch("shape");
            fs::create_dir(folder.join("src")).unwrap();
            fs::write(folder.join("src/main.rs"), main).unwrap();
            let mut changes = Changes::start(&folder);
            assert_eq!(changes.formatted(main).as_deref(), Some(main), "{main}");

            assert!(add_call(&mut changes, CALL).unwrap(), "{main}");

            let text = changes.read("src/main.rs").unwrap().unwrap();
            assert_eq!(
                changes.formatted(&text).as_deref(),
                Some(text.as_str()),
                "{main}"
            );
            assert_eq!(text.matches(CALL).count(), 1, "{text}");
            for line in main.lines().filter(|line| line.contains("//")) {
                let comment = line.split_once("//").unwrap().1;
                assert!(text.contains(comment), "{text}");
            }
            assert!(add_call(&mut changes, CALL).unwrap());
            assert_eq!(changes.read("src/main.rs").unwrap().unwrap(), text);
            fs::remove_dir_all(folder).unwrap();
        }
    }

    #[test]
    fn a_call_too_long_for_rustfmt_gets_a_line_of_its_own() {
        let long = format!(
            ".command_middleware::<middleware::{0}::{0}>()",
            "a".repeat(64)
        );
        for main in [
            "fn app() -> App {\n    App::new()\n}\n",
            "fn app() -> App {\n    App::new().database(\"x\")\n}\n",
            "fn app() -> App {\n    App::new()\n        .database(\"x\")\n        \
             .openapi(\"a\", \"1\")\n}\n",
        ] {
            let folder = scratch("long");
            fs::create_dir(folder.join("src")).unwrap();
            fs::write(folder.join("src/main.rs"), main).unwrap();
            let mut changes = Changes::start(&folder);

            assert!(add_call(&mut changes, &long).unwrap(), "{main}");
            assert!(add_call(&mut changes, CALL).unwrap(), "{main}");

            let text = changes.read("src/main.rs").unwrap().unwrap();
            for call in [long.as_str(), CALL] {
                let own = text.lines().any(|line| line.trim() == call);
                assert!(own, "{main}\n{text}");
            }
            assert_eq!(
                changes.formatted(&text).as_deref(),
                Some(text.as_str()),
                "{main}"
            );
            fs::remove_dir_all(folder).unwrap();
        }
    }

    #[test]
    fn what_the_tests_set_up_is_not_what_the_application_calls() {
        let app = "fn app() -> App {\n    App::new().database(1)\n}\n";
        for tests in [
            "async fn test_app() -> TestApp {\n    TestApp::new(app().jwt(2)).await\n}\n",
            "#[cfg(test)]\nfn other() {\n    app().jwt(2);\n}\n",
            "#[cfg(test)]\nmod tests {\n    fn other() {\n        app().jwt(2);\n    }\n}\n",
        ] {
            let folder = scratch("calls");
            fs::create_dir(folder.join("src")).unwrap();
            fs::write(folder.join("src/main.rs"), format!("{app}{tests}")).unwrap();
            let calls = app_calls(&Changes::start(&folder)).unwrap().unwrap();
            assert!(calls.contains("database"), "{calls:?}");
            assert!(!calls.contains("jwt"), "{tests}: {calls:?}");
            fs::remove_dir_all(folder).unwrap();
        }
    }

    #[test]
    fn a_chain_that_is_not_certain_is_left_alone() {
        for main in [
            "fn main() {}\n",
            "fn app() -> App { App::new() }\n",
            "fn app() -> App {\n    let app = App::new();\n    app\n}\n",
            "fn app() -> App {\n    build().jwt(1)\n}\n",
            "fn app() -> App {\n    Other::new()\n        .jwt(1)\n}\n",
            "fn app() -> Router {\n    App::new()\n}\n",
            "mod tests {\n    fn app() -> App {\n        App::new()\n    }\n}\n",
        ] {
            assert_eq!(added(main), (false, main.to_owned()), "{main}");
        }
    }
}
