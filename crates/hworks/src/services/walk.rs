use std::any::TypeId;
use std::collections::HashSet;

use super::inject::{Dependency, Kind, Source};

pub(crate) fn short_name(full: &str) -> String {
    let mut out = String::new();
    let mut segment = String::new();
    for c in full.chars() {
        match c {
            ':' => segment.clear(),
            '<' | '>' | ',' | ' ' | '&' | '(' | ')' | '[' | ']' | ';' => {
                out.push_str(&segment);
                segment.clear();
                out.push(c);
            }
            _ => segment.push(c),
        }
    }
    out.push_str(&segment);
    out
}

// On an endpoint, or on the application for its global pre-processors: what takes the caller,
// so that its answers may differ from one caller to another.
pub(crate) struct TakesCaller {
    pub(crate) owner: String,
    pub(crate) field: &'static str,
}

// On the application: what its global pre-processors take.
pub(crate) struct GlobalTakesCaller(pub(crate) TakesCaller);

// On the application: what its global post-processors with `Order::Before` take. An endpoint's
// own post-processors run after them and can put what they noted into the answer.
pub(crate) struct EarlierPostTakesCaller(pub(crate) TakesCaller);

// On an endpoint: it has post-processors of its own.
pub(crate) struct OwnPostProcessors;

// The first `Principal` that `owner` or anything built for it takes.
pub(crate) fn takes_caller(
    owner: &str,
    dependencies: &[Dependency],
    provided: &dyn Fn(TypeId) -> bool,
    seen: &mut HashSet<TypeId>,
) -> Option<TakesCaller> {
    dependencies
        .iter()
        .find_map(|dependency| match dependency.source {
            Source::Principal { .. } => Some(TakesCaller {
                owner: owner.to_owned(),
                field: dependency.field,
            }),
            // A registered value is not built, so what it would need is not looked at.
            Source::Built {
                id,
                dependencies: built,
                ..
            } if !dependency.keys.iter().any(|key| provided(*key)) && seen.insert(id) => {
                let name = short_name(dependency.type_name);
                takes_caller(&name, &built(), provided, seen)
            }
            _ => None,
        })
}

pub(crate) struct Walk<'a> {
    pub(crate) provided: &'a dyn Fn(TypeId) -> bool,
    // What lets anonymous callers reach the types being checked, if anything does.
    pub(crate) anonymous: Option<&'a str>,
    pub(crate) problems: &'a mut Vec<String>,
}

impl Walk<'_> {
    pub(crate) fn check(&mut self, owner: &str, kind: Kind, dependencies: Vec<Dependency>) {
        self.visit(
            owner,
            kind,
            dependencies,
            &mut Vec::new(),
            &mut HashSet::new(),
        );
    }

    fn visit(
        &mut self,
        owner: &str,
        kind: Kind,
        dependencies: Vec<Dependency>,
        path: &mut Vec<(TypeId, String)>,
        done: &mut HashSet<TypeId>,
    ) {
        for dependency in dependencies {
            let field = dependency.field;
            let name = short_name(dependency.type_name);
            let registered = dependency.keys.iter().any(|key| (self.provided)(*key));
            match dependency.source {
                Source::Registry { hint } if !registered => {
                    let fix = hint.unwrap_or(
                        "register it with App::service or App::service_with, \
                         or mark the type #[service] or #[mapper]",
                    );
                    self.problems.push(format!(
                        "`{owner}`: nothing provides `{name}` for the field `{field}`: {fix}"
                    ));
                }
                Source::Built {
                    id,
                    kind,
                    dependencies,
                } if !registered => {
                    if let Some(start) = path.iter().position(|(seen, _)| *seen == id) {
                        let mut chain: Vec<&str> =
                            path[start..].iter().map(|(_, n)| n.as_str()).collect();
                        let first = chain.iter().copied().min().unwrap_or_default();
                        let turn = chain.iter().position(|n| *n == first).unwrap_or_default();
                        chain.rotate_left(turn);
                        chain.push(first);
                        self.problems.push(format!(
                            "`{first}` needs itself ({}): break the cycle, or register one of \
                             these types with App::service",
                            chain.join(" -> ")
                        ));
                        continue;
                    }
                    if done.contains(&id) {
                        continue;
                    }
                    let built = name
                        .strip_prefix("Box<")
                        .or_else(|| name.strip_prefix("Arc<"))
                        .and_then(|inner| inner.strip_suffix('>'))
                        .unwrap_or(&name)
                        .to_owned();
                    path.push((id, built.clone()));
                    self.visit(&built, kind, dependencies(), path, done);
                    path.pop();
                    done.insert(id);
                }
                Source::Principal { .. } | Source::RequestState if !kind.takes_request_data() => {
                    let noun = kind.noun();
                    self.problems.push(format!(
                        "`{owner}` is a {noun}: the field `{field}` holds `{name}`, which only \
                         endpoints and processors can take; pass it in as an argument instead"
                    ));
                }
                #[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
                Source::Check(check) => {
                    self.problems
                        .extend(check().map(|why| format!("`{owner}`: {why}")));
                }
                Source::Principal { optional: false } if self.anonymous.is_some() => {
                    let who = self.anonymous.unwrap_or_default();
                    self.problems.push(format!(
                        "`{owner}`: the field `{field}` is a `Principal`, but {who} anonymous \
                         callers: use `Option<Principal>` or remove allow_anonymous()"
                    ));
                }
                _ => {}
            }
        }
    }
}
