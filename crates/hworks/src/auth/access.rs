use std::any::{TypeId, type_name};
use std::fmt;
use std::sync::Arc;

use super::{Authenticator, Principal};
use crate::services::walk::short_name;

pub(crate) type Policy = Arc<dyn Fn(&Principal) -> bool + Send + Sync>;

// An `Authenticator` that `sign_in_by` names.
#[derive(Clone, Copy)]
pub(crate) struct Named {
    pub(crate) id: TypeId,
    type_name: &'static str,
}

impl Named {
    pub(crate) fn name(&self) -> String {
        short_name(self.type_name)
    }
}

#[derive(Clone, Default)]
pub struct Access {
    pub(crate) anonymous: bool,
    // Asked for by name. Without it a caller who is not signed in is refused too, but an inner
    // group or an endpoint can still say `allow_anonymous()`.
    pub(crate) sign_in: bool,
    // The only ways to sign in here. `None` takes every one that does not ask to be named.
    pub(crate) sign_in_by: Option<Vec<Named>>,
    // Every name that some rule lists, which is not enough to decide access.
    pub(crate) roles: Option<Vec<String>>,
    pub(crate) permissions: Option<Vec<String>>,
    pub(crate) policies: Vec<Policy>,
    // One list per call: any one of its names passes it, and every list must be passed.
    role_rules: Vec<Vec<String>>,
    permission_rules: Vec<Vec<String>>,
}

impl Access {
    pub fn is_anonymous(&self) -> bool {
        self.anonymous
    }

    pub fn roles(&self) -> Option<&[String]> {
        self.roles.as_deref()
    }

    pub fn permissions(&self) -> Option<&[String]> {
        self.permissions.as_deref()
    }

    pub fn role_rules(&self) -> &[Vec<String>] {
        &self.role_rules
    }

    pub fn permission_rules(&self) -> &[Vec<String>] {
        &self.permission_rules
    }

    // Any one of those named on the same endpoint or group will do.
    pub(crate) fn sign_in_by<A: Authenticator>(&mut self) {
        let named = Named {
            id: TypeId::of::<A>(),
            type_name: type_name::<A>(),
        };
        let all = self.sign_in_by.get_or_insert_default();
        if !all.iter().any(|other| other.id == named.id) {
            all.push(named);
        }
    }

    pub(crate) fn require_roles(&mut self, any_of: Vec<String>) {
        add(&mut self.roles, &mut self.role_rules, any_of);
    }

    pub(crate) fn require_permissions(&mut self, any_of: Vec<String>) {
        add(&mut self.permissions, &mut self.permission_rules, any_of);
    }

    // What a group says, joined by what is said inside it. The rules of both have to be passed. A
    // rule inside closes what the group opened, and nothing inside opens what the group closed:
    // that leaves both set, which is refused at the start.
    pub(crate) fn also(&mut self, inner: Access) {
        if inner.has_rules() && !self.has_rules() {
            self.anonymous = false;
        }
        self.anonymous |= inner.anonymous;
        self.sign_in |= inner.sign_in;
        self.sign_in_by = match (self.sign_in_by.take(), inner.sign_in_by) {
            (Some(mut outer), Some(inner)) => {
                outer.retain(|named| inner.iter().any(|other| other.id == named.id));
                Some(outer)
            }
            (outer, inner) => outer.or(inner),
        };
        for any_of in inner.role_rules {
            self.require_roles(any_of);
        }
        for any_of in inner.permission_rules {
            self.require_permissions(any_of);
        }
        self.policies.extend(inner.policies);
    }

    pub fn has_policy(&self) -> bool {
        !self.policies.is_empty()
    }

    pub(crate) fn has_rules(&self) -> bool {
        self.sign_in || self.sign_in_by.is_some() || self.names_callers()
    }

    // Whether being signed in is not enough.
    pub(crate) fn names_callers(&self) -> bool {
        !self.role_rules.is_empty() || !self.permission_rules.is_empty() || self.has_policy()
    }

    pub(crate) fn allows(&self, principal: &Principal) -> bool {
        self.role_rules
            .iter()
            .all(|any_of| any_of.iter().any(|r| principal.has_role(r)))
            && self
                .permission_rules
                .iter()
                .all(|any_of| any_of.iter().any(|p| principal.has_permission(p)))
            && self.policies.iter().all(|policy| policy(principal))
    }

    pub(crate) fn sign_in_by_names(&self) -> Option<Vec<String>> {
        let named = self.sign_in_by.as_ref()?;
        Some(named.iter().map(Named::name).collect())
    }

    pub fn describe(&self) -> String {
        if self.anonymous {
            return "anonymous".to_owned();
        }
        let listed = |what: &'static str| {
            move |any_of: &Vec<String>| format!("{what}: {}", any_of.join(", "))
        };
        let mut rules: Vec<String> = self.role_rules.iter().map(listed("roles")).collect();
        rules.extend(self.permission_rules.iter().map(listed("permissions")));
        if self.has_policy() {
            rules.push("policy".to_owned());
        }
        if let Some(by) = self.sign_in_by_names() {
            rules.insert(0, format!("signed in by {}", by.join(" or ")));
        }
        if rules.is_empty() {
            "signed in".to_owned()
        } else {
            rules.join("; ")
        }
    }
}

fn add(named: &mut Option<Vec<String>>, rules: &mut Vec<Vec<String>>, any_of: Vec<String>) {
    let named = named.get_or_insert_default();
    for name in &any_of {
        if !named.contains(name) {
            named.push(name.clone());
        }
    }
    rules.push(any_of);
}

impl fmt::Debug for Access {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.describe())
    }
}
