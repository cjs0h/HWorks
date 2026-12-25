use std::fmt;

use serde::Serialize;
use serde_json::{Map, Value};

#[derive(Clone, PartialEq)]
pub struct Principal {
    pub(crate) id: String,
    pub(crate) roles: Vec<String>,
    pub(crate) permissions: Vec<String>,
    pub(crate) claims: Map<String, Value>,
}

impl Principal {
    pub fn new(id: impl ToString) -> Self {
        Self {
            id: id.to_string(),
            roles: Vec::new(),
            permissions: Vec::new(),
            claims: Map::new(),
        }
    }

    pub fn role(mut self, role: impl Into<String>) -> Self {
        self.roles.push(role.into());
        self
    }

    pub fn permission(mut self, permission: impl Into<String>) -> Self {
        self.permissions.push(permission.into());
        self
    }

    pub fn claim(mut self, name: impl Into<String>, value: impl Serialize) -> Self {
        let name = name.into();
        let value = serde_json::to_value(value)
            .unwrap_or_else(|_| panic!("the claim `{name}` cannot be written as JSON"));
        self.claims.insert(name, value);
        self
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn roles(&self) -> &[String] {
        &self.roles
    }

    pub fn permissions(&self) -> &[String] {
        &self.permissions
    }

    pub fn has_role(&self, role: &str) -> bool {
        self.roles.iter().any(|r| r == role)
    }

    pub fn has_permission(&self, permission: &str) -> bool {
        self.permissions.iter().any(|p| p == permission)
    }

    pub fn claim_value(&self, name: &str) -> Option<Value> {
        match name {
            "sub" => Some(Value::String(self.id.clone())),
            "roles" => Some(self.roles.clone().into()),
            "permissions" => Some(self.permissions.clone().into()),
            _ => self.claims.get(name).cloned(),
        }
    }
}

impl fmt::Debug for Principal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Principal")
            .field("id", &self.id)
            .field("roles", &self.roles)
            .field("permissions", &self.permissions)
            .field("claims", &self.claims.keys().collect::<Vec<_>>())
            .finish()
    }
}
