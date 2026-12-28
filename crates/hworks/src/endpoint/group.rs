use std::any::{TypeId, type_name};

use super::{Config, Endpoint, VersionChoice};
use crate::openapi::RequiredHeaders;
use crate::services::walk::short_name;

/// Settings that several endpoints share. An endpoint joins with [`Config::group`], and a group
/// joins another one the same way, inside its own `configure`.
///
/// `configure` runs once for each member and can call whatever the `configure` of an endpoint
/// can, but for the route. A processor named here has to be one for every endpoint, as in
/// `impl<E: Endpoint> PreProcessor<E> for Audit`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a group of endpoints",
    note = "implement `EndpointGroup` for it"
)]
pub trait EndpointGroup: 'static {
    fn configure<E: Endpoint>(c: &mut Config<E>);
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct GroupInfo {
    pub type_id: TypeId,
    pub type_name: &'static str,
}

impl GroupInfo {
    pub fn name(&self) -> String {
        short_name(self.type_name)
    }
}

pub(super) struct Joined<E: Endpoint> {
    info: GroupInfo,
    configure: fn(&mut Config<E>),
}

impl<E: Endpoint> Config<E> {
    /// Takes over the settings of `G`, wherever in `configure` this is called:
    ///
    /// - Prefixes, tags, documented responses, processors and access rules add up. An access rule
    ///   of a group can only be added to, never lifted. One of the endpoint, or of an inner group,
    ///   closes what the group opened with `allow_anonymous()`. Of the ways to sign in that two
    ///   name with `sign_in_by`, those that both name are left.
    /// - Of any other setting the endpoint's own counts, then that of the innermost group.
    ///
    /// Of two calls, the first names the outer group. The pre-processors of an outer group run
    /// first, and its post-processors last.
    pub fn group<G: EndpointGroup>(&mut self) -> &mut Self {
        self.groups.push(Joined {
            info: GroupInfo {
                type_id: TypeId::of::<G>(),
                type_name: type_name::<G>(),
            },
            configure: G::configure::<E>,
        });
        self
    }

    /// Goes in front of the route, after the version. In a group it goes in front of the route of
    /// every member. A parameter in it, as in `/shops/{shop}`, is a field of every request.
    pub fn prefix(&mut self, prefix: impl Into<String>) -> &mut Self {
        self.prefix = prefix.into();
        self
    }

    // Outermost first. What is wrong with a group is told once, not for each of its members.
    pub(super) fn with_groups(self) -> (Self, Vec<GroupInfo>, Vec<String>) {
        let mut joining = Joining::default();
        let mut config = joining.settle(self);
        if let Some(why) = config.settle_prefix() {
            config.problems.push(why);
        }
        (config, joining.joined, joining.problems)
    }

    fn settle_prefix(&mut self) -> Option<String> {
        let given = std::mem::take(&mut self.prefix);
        let trimmed = given.trim_end_matches('/');
        if trimmed.is_empty() && (given.is_empty() || given.starts_with('/')) {
            return None;
        }
        if !trimmed.starts_with('/') || trimmed.contains(['*', '?', '#']) {
            return Some(format!(
                "prefix(\"{given}\"): use a path that starts with `/`, such as \"/admin\" or \
                 \"/shops/{{shop}}\""
            ));
        }
        self.prefix = trimmed.to_owned();
        None
    }

    fn inside(self, outer: Self) -> Self {
        let mut access = outer.access;
        access.also(self.access);

        let mut tags = outer.tags;
        for tag in self.tags {
            if !tags.contains(&tag) {
                tags.push(tag);
            }
        }

        let mut own = self.extensions;
        if let Some(outer) = outer.extensions.get::<RequiredHeaders>() {
            own.get_or_default::<RequiredHeaders>().also(outer);
        }
        let mut extensions = outer.extensions;
        extensions.replace_with(own);

        Self {
            routes: self.routes,
            prefix: outer.prefix + &self.prefix,
            groups: Vec::new(),
            access,
            summary: self.summary.or(outer.summary),
            description: self.description.or(outer.description),
            tags,
            responds: joined(outer.responds, self.responds),
            version: match self.version {
                VersionChoice::Default => outer.version,
                own => own,
            },
            deprecate_at: self.deprecate_at.or(outer.deprecate_at),
            pre: joined(outer.pre, self.pre),
            post: joined(self.post, outer.post),
            extensions,
            problems: joined(outer.problems, self.problems),
        }
    }
}

fn joined<T>(mut first: Vec<T>, then: Vec<T>) -> Vec<T> {
    first.extend(then);
    first
}

#[derive(Default)]
struct Joining {
    // The groups being settled, each inside the one after it.
    open: Vec<GroupInfo>,
    joined: Vec<GroupInfo>,
    problems: Vec<String>,
}

impl Joining {
    fn settle<E: Endpoint>(&mut self, mut own: Config<E>) -> Config<E> {
        let mut outer = Config::new();
        for group in std::mem::take(&mut own.groups) {
            let id = group.info.type_id;
            if let Some(start) = self.open.iter().position(|open| open.type_id == id) {
                self.report_cycle(start);
                continue;
            }
            // One that is reached in two ways counts once.
            if self.joined.iter().any(|joined| joined.type_id == id) {
                continue;
            }
            let mut config = Config::new();
            (group.configure)(&mut config);
            let mut problems = std::mem::take(&mut config.problems);
            problems.extend(config.settle_prefix());
            if let Some((method, route)) = config.routes.first() {
                problems.push(format!(
                    "a group has no route of its own ({method} {route}): call c.prefix for what \
                     its endpoints have in common"
                ));
                config.routes.clear();
            }
            let name = group.info.name();
            let named = problems.iter().map(|why| format!("group `{name}`: {why}"));
            self.problems.extend(named);

            self.open.push(group.info);
            let config = self.settle(config);
            self.joined.extend(self.open.pop());
            outer = config.inside(outer);
        }
        own.inside(outer)
    }

    // From the group whose name comes first, so that every member reports the same cycle.
    fn report_cycle(&mut self, start: usize) {
        let mut chain: Vec<String> = self.open[start..].iter().map(GroupInfo::name).collect();
        let first = chain.iter().min().cloned().unwrap_or_default();
        let turn = chain.iter().position(|n| *n == first).unwrap_or_default();
        chain.rotate_left(turn);
        chain.push(first.clone());
        self.problems.push(format!(
            "group `{first}` is inside itself ({}): remove one of the calls of c.group",
            chain.join(" -> ")
        ));
    }
}
