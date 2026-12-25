use std::fmt;
use std::sync::Arc;

use super::Principal;

pub(crate) type Policy = Arc<dyn Fn(&Principal) -> bool + Send + Sync>;

#[derive(Clone, Default)]
pub struct Access {
    pub(crate) anonymous: bool,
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

    pub(crate) fn require_roles(&mut self, any_of: Vec<String>) {
        add(&mut self.roles, &mut self.role_rules, any_of);
    }

    pub(crate) fn require_permissions(&mut self, any_of: Vec<String>) {
        add(&mut self.permissions, &mut self.permission_rules, any_of);
    }

    pub fn has_policy(&self) -> bool {
        !self.policies.is_empty()
    }

    pub(crate) fn has_rules(&self) -> bool {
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
