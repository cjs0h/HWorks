use clap::{Args, ValueEnum};

use super::changes::Changes;
use super::group::{self, Group};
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
        value_name = "feature/action",
        help = "Where the endpoint goes, such as users/create"
    )]
    path: String,
    #[arg(long, value_enum, default_value_t = Method::Get)]
    method: Method,
    #[arg(long, help = "Route, such as /users/{id} [default: /<feature>]")]
    route: Option<String>,
    #[arg(long, value_name = "TypeName", help = "Name of the endpoint type")]
    name: Option<String>,
    #[arg(long, help = "Open the endpoint to anonymous users")]
    anonymous: bool,
    #[arg(
        long,
        value_name = "Group",
        help = "Group it joins, one under src/groups/; the route then follows the group's prefix"
    )]
    in_group: Option<String>,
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
            "{path:?}: give <feature>/<action>, such as users/create, with at most 8 parts"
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

/// The parameters of a route, or of the prefix of a group: `what` it is goes into the errors. One
/// that the framework cannot serve or a test cannot call is refused.
pub(super) fn path_params(what: &str, route: &str) -> Result<Vec<String>, String> {
    let refused = |why: &str| Err(format!("the {what} {route:?} {why}"));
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
    let mut params: Vec<String> = Vec::new();
    for part in route.split('{').skip(1) {
        let name = part.split_once('}').map(|(name, _)| name);
        let name = name.map(|name| name.strip_prefix('*').unwrap_or(name));
        match name.filter(|name| is_snake_case(name) && !params.iter().any(|p| p == name)) {
            Some(name) => params.push(name.to_owned()),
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

// Who may call the endpoint, and what its test needs for that.
struct Access<'a> {
    group: Option<&'a Group>,
    open: bool,
}

impl Access<'_> {
    // A caller that the access rules of the group let in.
    fn caller(&self) -> String {
        let mut caller = "Principal::new(\"u1\")".to_owned();
        if let Some(group) = self.group {
            for role in &group.shared.roles {
                caller.push_str(&format!(".role({role:?})"));
            }
            for permission in &group.shared.permissions {
                caller.push_str(&format!(".permission({permission:?})"));
            }
        }
        caller
    }

    fn note(&self, name: &str) -> Option<String> {
        match self.group {
            Some(Group {
                name: group,
                shared,
                ..
            }) if shared.is_open() => Some(format!(
                "`{name}` is open to everyone, as its group `{group}` is"
            )),
            Some(Group {
                name: group,
                shared,
                ..
            }) if shared.is_closed() => Some(format!(
                "`{name}` needs a signed-in user that its group `{group}` lets in"
            )),
            _ if !self.open => Some(format!(
                "`{name}` needs a signed-in user: --anonymous makes an endpoint open to everyone"
            )),
            _ => None,
        }
    }
}

fn endpoint(
    args: &Endpoint,
    name: &str,
    route: &str,
    params: &[String],
    access: &Access<'_>,
    app: &str,
) -> String {
    let (fields, value) = if params.is_empty() {
        ("{}".to_owned(), "{}".to_owned())
    } else {
        let each =
            |line: fn(&str) -> String| -> String { params.iter().map(|p| line(p)).collect() };
        (
            format!("{{\n{}}}", each(|p| format!("    pub {p}: String,\n"))),
            format!(
                "{{\n{}        }}",
                each(|p| format!("            {p}: String::from(\"1\"),\n"))
            ),
        )
    };
    let call = if access.open {
        format!("app.call::<{name}>(request).await")
    } else {
        format!(
            "app\n            .as_user({})\n            \
             .call::<{name}>(request)\n            .await",
            access.caller()
        )
    };
    // In a group that is open, the group says so and has the limit.
    let opened = access.group.is_some_and(|group| group.shared.is_open());
    let (imports, open) = if args.anonymous && !opened {
        (FOR_OPEN, open_to_all(args.method.call()))
    } else {
        ("", String::new())
    };
    let (joined, group) = match access.group {
        Some(group) => (
            format!("\nuse {};\n", group.path),
            format!(".group::<{}>()", group.name),
        ),
        None => (String::new(), String::new()),
    };
    render(
        ENDPOINT,
        &[
            ("imports", imports),
            ("joined", &joined),
            ("group", &group),
            ("name", name),
            ("fields", &fields),
            ("method", args.method.call()),
            ("route", &format!("{route:?}")),
            ("access", &open),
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
    let group = match &args.in_group {
        Some(name) => Some(group::find(name, changes)?),
        None => None,
    };
    let mut params = path_params("route", &route)?;
    let mut served = route.clone();
    if let Some(Group { name, shared, .. }) = &group {
        let mut given = shared.params()?;
        if let Some(twice) = given.iter().find(|param| params.contains(param)) {
            return Err(format!(
                "the route {route:?} has the parameter `{twice}`, which the prefix {:?} of the \
                 group `{name}` has already: give it another name",
                shared.prefix
            ));
        }
        given.append(&mut params);
        params = given;
        if !shared.prefix.is_empty() {
            served = format!("{}{}", shared.prefix, route.trim_end_matches('/'));
        }
        if args.anonymous && shared.is_closed() {
            return Err(format!(
                "the group `{name}` has an access rule, which --anonymous cannot lift: leave out \
                 one of the two"
            ));
        }
    }
    served_already(args.method, &served, changes)?;
    let name = match &args.name {
        Some(name) => name.clone(),
        None => type_name(&segments),
    };
    check_type_name(&name)?;
    if let Some(Group { name: group, .. }) = &group
        && ["", "Request", "Response"]
            .iter()
            .any(|end| format!("{name}{end}") == *group)
    {
        return Err(format!(
            "the endpoint `{name}` would have a type named like its group `{group}`: give it \
             another name with --name"
        ));
    }

    let access = Access {
        group: group.as_ref(),
        open: args.anonymous || group.as_ref().is_some_and(|group| group.shared.is_open()),
    };
    if !access.open {
        chain::require_sign_in(changes)?;
    }
    let own = [
        ".without_discovery()".to_owned(),
        format!(".endpoint::<{name}>()"),
    ];
    let app = chain::test_app(changes, &own, !access.open)?;
    let content = endpoint(args, &name, &route, &params, &access, &app);
    let path: Vec<&str> = ["features"].iter().chain(&segments).copied().collect();
    modules::add(changes, &path, content)?;
    if let Some(note) = access.note(&name) {
        changes.note(note);
    }
    if let Some(group) = &group
        && !group.shared.unclear.is_empty()
    {
        changes.next_step(format!(
            "check the request and the test of `{name}`: what {} in {} asks of them could not be \
             told",
            group.shared.unclear.join(" and "),
            group.file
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
