use clap::{Args, ValueEnum};

use super::changes::Changes;
use super::names::{HIDING, is_identifier, is_snake_case, pascal, singular};
use super::{FOR_OPEN, chain, modules, open_to_all, render};

pub(super) const EXAMPLE: &str =
    "Example: cargo hworks make endpoint users/create --method post --route /users";

#[derive(Args)]
pub struct Add {
    #[command(flatten)]
    endpoint: Endpoint,
    #[arg(
        long,
        help = "Print what would be created and changed, and write nothing"
    )]
    dry_run: bool,
}

#[derive(Args)]
pub(super) struct Endpoint {
    #[arg(
        value_name = "group/action",
        help = "Where the endpoint goes, such as users/create"
    )]
    path: String,
    #[arg(long, value_enum, default_value_t = Method::Get)]
    method: Method,
    #[arg(long, help = "Route, such as /users/{id} [default: /<group>]")]
    route: Option<String>,
    #[arg(long, value_name = "TypeName", help = "Name of the endpoint type")]
    name: Option<String>,
    #[arg(long, help = "Open the endpoint to anonymous users")]
    anonymous: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl Method {
    fn call(self) -> &'static str {
        match self {
            Self::Get => "get",
            Self::Post => "post",
            Self::Put => "put",
            Self::Patch => "patch",
            Self::Delete => "delete",
        }
    }
}

const ENDPOINT: &str = include_str!("templates/endpoint.tmpl");

// Names the generated file uses itself.
const USED: &[&str] = &[
    "App",
    "Config",
    "CookieAuth",
    "Duration",
    "Endpoint",
    "Err",
    "Jwt",
    "None",
    "Ok",
    "Principal",
    "Result",
    "Self",
    "Some",
    "String",
    "TestApp",
];

fn segments(path: &str) -> Result<Vec<&str>, String> {
    let segments: Vec<&str> = path.split('/').collect();
    if !(2..=8).contains(&segments.len()) {
        return Err(format!(
            "{path:?}: give <group>/<action>, such as users/create, with at most 8 parts"
        ));
    }
    for segment in &segments {
        if !is_snake_case(segment) || segment.len() > 64 || HIDING.contains(segment) {
            return Err(format!(
                "{segment:?} cannot name a module: use a snake_case identifier that is not a \
                 keyword, at most 64 characters"
            ));
        }
    }
    Ok(segments)
}

// The route's parameters, when the route is one the framework can serve and a test can call.
fn route_params(route: &str) -> Result<Vec<&str>, String> {
    let refused = |why: &str| Err(format!("the route {route:?} {why}"));
    if !route.starts_with('/') {
        return refused("must start with `/`");
    }
    if route
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || "\"'`\\<>?#".contains(c))
    {
        return refused("cannot hold spaces, control characters, quotes, backquotes or \\ < > ? #");
    }
    if route
        .split('/')
        .any(|segment| segment.starts_with(':') || segment.starts_with('*'))
        || matchit::Router::new().insert(route, ()).is_err()
    {
        return refused("is not valid: write a parameter as {name}, or {*name} for the rest");
    }
    let mut params = Vec::new();
    for part in route.split('{').skip(1) {
        let name = part.split_once('}').map(|(name, _)| name);
        let name = name.map(|name| name.strip_prefix('*').unwrap_or(name));
        match name.filter(|name| is_snake_case(name) && !params.contains(name)) {
            Some(name) => params.push(name),
            None => {
                return refused(
                    "has a parameter that cannot be a field: name each one once, in snake_case",
                );
            }
        }
    }
    Ok(params)
}

// What hworks itself answers, which a second endpoint would stop the start of.
fn served_already(method: Method, route: &str, changes: &Changes) -> Result<(), String> {
    let Method::Get = method else {
        return Ok(());
    };
    let calls = chain::app_calls(changes)?.unwrap_or_default();
    let document = calls.contains("openapi") && ["/docs", "/openapi.json"].contains(&route);
    // The names of the releases are not known from here.
    let release = calls.contains("openapi_release")
        && route
            .strip_prefix("/openapi/")
            .is_some_and(|file| file.ends_with(".json") && !file.contains(['/', '{']));
    if document || release {
        return Err(format!(
            "the route {route:?} is one hworks serves itself: give the endpoint another with \
             --route"
        ));
    }
    Ok(())
}

// users/create is CreateUser, and orders/items/list is ListOrderItems.
fn type_name(segments: &[&str]) -> String {
    let Some((action, group)) = segments.split_last() else {
        return String::new();
    };
    let many = ["list", "search"].iter().any(|verb| {
        action
            .strip_prefix(verb)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('_'))
    });
    let mut name = pascal(action);
    for (number, word) in group.iter().enumerate() {
        if many && number + 1 == group.len() {
            name.push_str(&pascal(word));
        } else {
            name.push_str(&pascal(&singular(word)));
        }
    }
    name
}

fn check_type_name(name: &str) -> Result<(), String> {
    let pascal_case = name.starts_with(|c: char| c.is_ascii_uppercase())
        && name.chars().all(|c| c.is_ascii_alphanumeric())
        && is_identifier(name);
    if !pascal_case || USED.contains(&name) {
        return Err(format!(
            "{name:?} cannot name the endpoint: give --name a PascalCase identifier that the \
             generated code does not use itself"
        ));
    }
    Ok(())
}

fn endpoint(args: &Endpoint, name: &str, route: &str, params: &[&str], app: &str) -> String {
    let (fields, value) = if params.is_empty() {
        ("{}".to_owned(), "{}".to_owned())
    } else {
        let each =
            |line: fn(&str) -> String| -> String { params.iter().copied().map(line).collect() };
        (
            format!("{{\n{}}}", each(|p| format!("    pub {p}: String,\n"))),
            format!(
                "{{\n{}        }}",
                each(|p| format!("            {p}: String::from(\"1\"),\n"))
            ),
        )
    };
    let call = if args.anonymous {
        format!("app.call::<{name}>(request).await")
    } else {
        format!(
            "app\n            .as_user(Principal::new(\"u1\"))\n            \
             .call::<{name}>(request)\n            .await"
        )
    };
    let (imports, access) = if args.anonymous {
        (FOR_OPEN, open_to_all(args.method.call()))
    } else {
        ("", String::new())
    };
    render(
        ENDPOINT,
        &[
            ("imports", imports),
            ("name", name),
            ("fields", &fields),
            ("method", args.method.call()),
            ("route", &format!("{route:?}")),
            ("access", &access),
            ("app", app),
            ("value", &value),
            ("call", &call),
        ],
    )
}

pub(super) fn plan(args: &Endpoint, changes: &mut Changes) -> Result<(), String> {
    let segments = segments(&args.path)?;
    let route = match &args.route {
        Some(route) => route.clone(),
        None => format!("/{}", segments[..segments.len() - 1].join("/")),
    };
    let params = route_params(&route)?;
    served_already(args.method, &route, changes)?;
    let name = match &args.name {
        Some(name) => name.clone(),
        None => type_name(&segments),
    };
    check_type_name(&name)?;

    if !args.anonymous {
        chain::require_sign_in(changes)?;
    }
    let own = [
        ".without_discovery()".to_owned(),
        format!(".endpoint::<{name}>()"),
    ];
    let app = chain::test_app(changes, &own, !args.anonymous)?;
    let content = endpoint(args, &name, &route, &params, &app);
    let path: Vec<&str> = ["features"].iter().chain(&segments).copied().collect();
    modules::add(changes, &path, content)?;
    if !args.anonymous {
        changes.note(format!(
            "`{name}` needs a signed-in user: --anonymous makes an endpoint open to everyone"
        ));
    }
    Ok(())
}

pub fn add(args: &Add) -> Result<(), String> {
    let mut changes = Changes::open()?;
    plan(&args.endpoint, &mut changes)?;
    changes.finish(args.dry_run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_type_name_is_derived_from_the_path() {
        for (path, name) in [
            ("users/create", "CreateUser"),
            ("users/get", "GetUser"),
            ("users/list", "ListUsers"),
            ("users/list_active", "ListActiveUsers"),
            ("orders/items/list", "ListOrderItems"),
            ("orders/items/create", "CreateOrderItem"),
            ("categories/delete", "DeleteCategory"),
            ("addresses/update", "UpdateAddress"),
            ("boxes/search", "SearchBoxes"),
            ("statuses/get", "GetStatus"),
            ("status/get", "GetStatus"),
            ("order_lines/add_note", "AddNoteOrderLine"),
        ] {
            assert_eq!(type_name(&segments(path).unwrap()), name, "{path}");
        }
    }
}
