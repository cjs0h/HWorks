use hworks::prelude::*;
use hworks::{BoxError, Startup};

use crate::entities::user::{self, Role, Users};
use crate::features::users::{NewAccount, UserMapper};

#[service]
pub struct Accounts {
    users: Users,
    map: UserMapper,
}

impl Accounts {
    pub async fn find(&self, id: i32) -> Result<user::Model> {
        let found = self.users.find(id).await?;
        found.ok_or_else(ApiError::not_found)
    }

    pub async fn create(
        &self,
        name: String,
        email: String,
        password: String,
        role: Role,
    ) -> Result<user::Model> {
        let account = NewAccount { name, email, role };
        self.users
            .create(self.map.to_entity(account), password)
            .await
    }
}

// The first administrator, when `ADMIN_EMAIL` and `ADMIN_PASSWORD` are set.
#[derive(Clone)]
pub struct AdminAccount(Option<(String, String)>);

impl AdminAccount {
    #[cfg(test)]
    pub fn new(email: impl Into<String>, password: impl Into<String>) -> Self {
        Self(Some((email.into(), password.into())))
    }

    pub fn from_env(startup: &Startup) -> Self {
        let email = startup.env("ADMIN_EMAIL");
        let password = startup.env("ADMIN_PASSWORD");
        Self(email.ok().zip(password.ok()))
    }
}

pub async fn seed_admin(startup: Startup) -> Result<(), BoxError> {
    let AdminAccount(Some((email, password))) = startup.get::<AdminAccount>()? else {
        return Ok(());
    };
    if password.len() < 10 {
        return Err("ADMIN_PASSWORD needs at least 10 characters".into());
    }
    let accounts = startup.get::<Accounts>()?;
    if accounts.users.find_by_email(&email).await?.is_none() {
        let name = "Administrator".to_owned();
        accounts.create(name, email, password, Role::Admin).await?;
    }
    Ok(())
}
