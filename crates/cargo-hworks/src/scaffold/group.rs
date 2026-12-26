//! `make group`, and what `add --in-group` has to know of the group it names.

use clap::Args;
use syn::{Expr, FnArg, GenericArgument, ImplItem, ImplItemFn, Item, Lit, Pat, Stmt, Type};

use super::add::path_params;
use super::changes::Changes;
use super::messaging::{by_hand, new_name};
use super::names::{self, Name, kebab};
use super::{FOR_OPEN, chain, modules, open_to_all, render};

pub(super) const EXAMPLE: &str =
    "Example: cargo hworks make group Admin --prefix /admin --roles admin";

const GROUP: &str = include_str!("templates/group.tmpl");

#[derive(Args)]
pub(super) struct GroupArgs {
    #[arg(help = "Name of the group, such as Admin")]
    name: String,
    #[arg(
        long,
        help = "What goes in front of the route of each endpoint, / for nothing [default: /<name>]"
    )]
    prefix: Option<String>,
    #[arg(
        long,
        value_name = "role",
        value_delimiter = ',',
        help = "Roles that may call its endpoints, any one of them, such as admin,staff"
    )]
    roles: Vec<String>,
    #[arg(
        long,
        conflicts_with = "roles",
        help = "Open every endpoint of the group to anonymous users"
    )]
    anonymous: bool,
}

pub(super) fn group(args: &GroupArgs, changes: &mut Changes) -> Result<(), String> {
    let name = new_name(&args.name)?;
    // The file of an open group imports it.
    if args.anonymous && name.pascal == "Duration" {
        return Err(format!(
            "{:?} cannot be used as a name: the generated code uses `Duration` for something else",
            args.name
        ));
    }
    let prefix = match &args.prefix {
        Some(prefix) => prefix.clone(),
        None => format!("/{}", kebab(&name.snake)),
    };
    let params = prefix_params(&prefix)?;
    let prefix = prefix.trim_end_matches('/');
    for role in &args.roles {
        let plain = |c: char| c.is_ascii_alphanumeric() || "_-.:".contains(c);
        if role.is_empty() || !role.chars().all(plain) {
            return Err(format!(
                "--roles {role:?}: a role has letters, digits and _ - . : only"
            ));
        }
    }
    if prefix.is_empty() && args.roles.is_empty() && !args.anonymous {
        return Err(
            "the group has nothing to share: give it --prefix, --roles or --anonymous".to_owned(),
        );
    }

    let mut settings = String::new();
    if !prefix.is_empty() {
        settings.push_str(&format!(".prefix({prefix:?})"));
    }
    if !args.roles.is_empty() {
        settings.push_str(&format!(".roles({:?})", args.roles));
    }
    let imports = if args.anonymous {
        // The lower of the two limits, as the group does not know the methods.
        settings.push_str(&open_to_all("post"));
        FOR_OPEN
    } else {
        ""
    };

    let probe = format!("{}GroupProbe", name.pascal);
    let (request, input, value) = if params.is_empty() {
        (String::new(), "()".to_owned(), "()".to_owned())
    } else {
        let fields: String = params.iter().map(|p| format!("{p}: String, ")).collect();
        let values: String = params
            .iter()
            .map(|p| format!("{p}: String::from(\"1\"), "))
            .collect();
        (
            // Nothing reads the fields: they are there because the prefix has the parameters.
            format!(
                "    #[allow(dead_code)]\n    #[request]\n    struct {probe}Request {{ {fields}}}\n\n"
            ),
            format!("{probe}Request"),
            format!("{probe}Request {{ {values}}}"),
        )
    };
    let call = |caller: &str| format!("app{caller}.call::<{probe}>({value}).await");
    let checks = match args.roles.first() {
        Some(role) => format!(
            "        let stranger = {};\n        assert_eq!(stranger.status(), 401);\n        \
             let other = {};\n        assert_eq!(other.status(), 403);\n        \
             let res = {};\n        assert_eq!(res.status(), 204);",
            call(""),
            call(".as_user(Principal::new(\"u1\"))"),
            call(&format!(".as_user(Principal::new(\"u1\").role({role:?}))"))
        ),
        None => format!(
            "        let res = {};\n\n        assert_eq!(res.status(), 204);",
            call("")
        ),
    };
    let (test, access) = match (args.roles.is_empty(), args.anonymous) {
        (false, _) => ("asks_for_a_role", ""),
        (true, true) => ("lets_anyone_in", ""),
        // The group does not say who may call, and the test is only about its prefix.
        (true, false) => ("serves_an_endpoint", ".allow_anonymous()"),
    };

    let signed = !args.roles.is_empty();
    if signed {
        chain::require_sign_in(changes)?;
    }
    let own = [
        ".without_discovery()".to_owned(),
        format!(".endpoint::<{probe}>()"),
    ];
    let mut app = chain::test_app(changes, &own, signed)?;
    if by_hand(changes)? {
        let registered = format!("crate::app().endpoint::<{probe}>()");
        app = app.replacen("crate::app()", &registered, 1);
    }
    let content = render(
        GROUP,
        &[
            ("imports", imports),
            ("name", &name.pascal),
            ("settings", &settings),
            ("request", &request),
            ("input", &input),
            ("module", &name.snake),
            ("access", access),
            ("test", test),
            ("app", &app),
            ("checks", &checks),
        ],
    );
    modules::add(changes, &["groups", &name.snake], content)?;
    changes.next_step(format!(
        "add an endpoint to it with `cargo hworks add <feature>/<action> --in-group {}`, or in \
         the `configure` of one that is there add `c.group::<crate::groups::{}::{0}>();`",
        name.pascal, name.snake
    ));
    Ok(())
}

// A prefix is a route that something always follows.
fn prefix_params(prefix: &str) -> Result<Vec<String>, String> {
    if prefix.contains('*') {
        return Err(format!(
            "the prefix {prefix:?} cannot hold `*`: the route of each endpoint follows it"
        ));
    }
    path_params("prefix", prefix)
}

/// A group that is there, for an endpoint that joins it.
pub(super) struct Group {
    pub name: String,
    /// From the crate root, such as `crate::groups::admin::Admin`.
    pub path: String,
    pub file: String,
    pub shared: Shared,
}

/// What an endpoint takes over from its group, as far as the source of the group tells.
#[derive(Default)]
pub(super) struct Shared {
    pub prefix: String,
    /// One name of each rule, which is enough to pass it.
    pub roles: Vec<String>,
    pub permissions: Vec<String>,
    open: bool,
    closed: bool,
    /// What may ask more of a request than is known here.
    pub unclear: Vec<String>,
}

impl Shared {
    /// Whether it has an access rule, which no endpoint in it can lift.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Whether an endpoint in it is open to everyone without saying so.
    pub fn is_open(&self) -> bool {
        self.open && !self.closed
    }

    pub fn params(&self) -> Result<Vec<String>, String> {
        if self.prefix.is_empty() {
            return Ok(Vec::new());
        }
        prefix_params(&self.prefix)
    }

    // As the framework puts a group into the one it joins.
    fn inside(self, mut outer: Self) -> Self {
        outer.prefix.push_str(&self.prefix);
        outer.roles.extend(self.roles);
        outer.permissions.extend(self.permissions);
        outer.open = self.open || outer.open && !self.closed;
        outer.closed |= self.closed;
        outer.unclear.extend(self.unclear);
        outer
    }
}

/// The group that `--in-group` names, under `src/groups/`.
pub(super) fn find(text: &str, changes: &Changes) -> Result<Group, String> {
    let name = names::name(text)?;
    read(&name, changes, &mut Vec::new())?.ok_or_else(|| {
        format!(
            "there is no group `{}` under src/groups/: add it with `cargo hworks make group {0}`",
            name.pascal
        )
    })
}

fn read(name: &Name, changes: &Changes, seen: &mut Vec<String>) -> Result<Option<Group>, String> {
    for file in changes.files_in("src/groups")? {
        let Some(module) = file
            .strip_prefix("src/groups/")
            .and_then(|file| file.strip_suffix(".rs"))
        else {
            continue;
        };
        let (_, parsed) = changes.parse(&file)?;
        let Some(configure) = parsed
            .items
            .iter()
            .find_map(|item| configure_of(item, &name.pascal))
        else {
            continue;
        };
        let module = match module {
            "mod" => String::new(),
            _ if names::is_snake_case(module) => format!("{module}::"),
            _ => return Err(format!("{file} is not a module's file")),
        };
        seen.push(name.pascal.clone());
        return Ok(Some(Group {
            name: name.pascal.clone(),
            path: format!("crate::groups::{module}{}", name.pascal),
            shared: shared(configure, changes, seen)?,
            file,
        }));
    }
    Ok(None)
}

// The `configure` of `impl EndpointGroup for <name>`.
fn configure_of<'a>(item: &'a Item, name: &str) -> Option<&'a ImplItemFn> {
    let Item::Impl(implementation) = item else {
        return None;
    };
    let (implemented, _) = implementation.trait_.as_ref()?;
    if implemented.segments.last()?.ident != "EndpointGroup"
        || last_name(&implementation.self_ty)? != name
    {
        return None;
    }
    implementation.items.iter().find_map(|item| match item {
        ImplItem::Fn(function) if function.sig.ident == "configure" => Some(function),
        _ => None,
    })
}

fn last_name(kind: &Type) -> Option<String> {
    match kind {
        Type::Path(path) => Some(path.path.segments.last()?.ident.to_string()),
        _ => None,
    }
}

// Settings that neither ask anything of a request nor decide who may call.
const HARMLESS: &[&str] = &[
    "cache",
    "cache_with",
    "deprecate_at",
    "description",
    "max_body",
    "output_cache",
    "output_cache_with",
    "post_processor",
    "responds",
    "summary",
    "tag",
    "throttle",
    "unversioned",
    "version",
];

fn shared(
    configure: &ImplItemFn,
    changes: &Changes,
    seen: &mut Vec<String>,
) -> Result<Shared, String> {
    let mut own = Shared::default();
    let mut outer = Shared::default();
    let config = match configure.sig.inputs.first() {
        Some(FnArg::Typed(argument)) => match &*argument.pat {
            Pat::Ident(name) => Some(&name.ident),
            _ => None,
        },
        _ => None,
    };
    for statement in &configure.block.stmts {
        let calls = match statement {
            Stmt::Expr(expression, _) => config.and_then(|config| calls_on(expression, config)),
            _ => None,
        };
        let Some(calls) = calls else {
            own.unclear
                .push("a statement that is not a chain of calls".to_owned());
            continue;
        };
        for call in calls {
            let setting = call.method.to_string();
            let known = match setting.as_str() {
                "prefix" => match call.args.first().and_then(text_of) {
                    Some(prefix) => {
                        own.prefix = prefix.trim_end_matches('/').to_owned();
                        true
                    }
                    None => false,
                },
                "roles" | "permissions" => {
                    own.closed = true;
                    let names = match setting.as_str() {
                        "roles" => &mut own.roles,
                        _ => &mut own.permissions,
                    };
                    let one = call.args.first().and_then(first_text);
                    let known = one.is_some();
                    names.extend(one);
                    known
                }
                "policy" => {
                    own.closed = true;
                    false
                }
                "require_sign_in" => {
                    own.closed = true;
                    true
                }
                "allow_anonymous" => {
                    own.open = true;
                    true
                }
                "group" => match joined(call).map(|name| names::name(&name)) {
                    // One that is reached in two ways counts once.
                    Some(Ok(name)) if seen.contains(&name.pascal) => true,
                    Some(Ok(name)) => match read(&name, changes, seen)? {
                        Some(group) => {
                            outer = group.shared.inside(outer);
                            true
                        }
                        None => false,
                    },
                    _ => false,
                },
                other => HARMLESS.contains(&other),
            };
            if !known {
                own.unclear.push(format!("`{setting}`"));
            }
        }
    }
    Ok(own.inside(outer))
}

// The calls of a chain that starts at `config`, in the order they are written.
fn calls_on<'a>(
    mut expression: &'a Expr,
    config: &syn::Ident,
) -> Option<Vec<&'a syn::ExprMethodCall>> {
    let mut calls = Vec::new();
    while let Expr::MethodCall(call) = expression {
        calls.push(call);
        expression = &call.receiver;
    }
    calls.reverse();
    match expression {
        Expr::Path(path) if path.path.is_ident(config) => Some(calls),
        _ => None,
    }
}

// `Admin` of `.group::<crate::groups::admin::Admin>()`.
fn joined(call: &syn::ExprMethodCall) -> Option<String> {
    match call.turbofish.as_ref()?.args.first()? {
        GenericArgument::Type(kind) => last_name(kind),
        _ => None,
    }
}

fn text_of(expression: &Expr) -> Option<String> {
    match expression {
        Expr::Lit(literal) => match &literal.lit {
            Lit::Str(text) => Some(text.value()),
            _ => None,
        },
        _ => None,
    }
}

fn first_text(expression: &Expr) -> Option<String> {
    match expression {
        Expr::Array(array) => array.elems.first().and_then(text_of),
        _ => None,
    }
}
