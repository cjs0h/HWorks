pub mod avatar;
pub mod delete;
pub mod events;
pub mod get;
pub mod get_v2;
pub mod list;
pub mod register;
pub mod resend_welcome;
pub mod self_or_admin;
pub mod upload_avatar;
pub mod welcome_mail;

use hworks::ValidationError;
use hworks::prelude::*;
use hworks::sea_orm::prelude::ChronoUtc;

use crate::entities::user::{self, Role};

#[response]
pub struct UserResponse {
    pub id: i32,
    pub name: String,
    pub email: String,
}

// The address and the password are for `Users` to set.
pub struct NewAccount {
    pub name: String,
    pub email: String,
    pub role: Role,
}

#[mapper]
pub struct UserMapper;

impl ToEntity<NewAccount> for UserMapper {
    type Entity = user::ActiveModel;

    fn to_entity(&self, account: NewAccount) -> user::ActiveModel {
        user::ActiveModel {
            name: Set(account.name),
            email: Set(account.email),
            role: Set(account.role),
            created_at: Set(ChronoUtc::now()),
            ..Default::default()
        }
    }
}

impl FromEntity<user::Model> for UserMapper {
    type Response = UserResponse;

    fn from_entity(&self, user: user::Model) -> UserResponse {
        UserResponse {
            id: user.id,
            name: user.name,
            email: user.email,
        }
    }
}

// A name ends up in the welcome mail, where a line break would start a header.
pub fn single_line(text: &str) -> Result<(), ValidationError> {
    if text.chars().any(char::is_control) {
        let mut error = ValidationError::new("single_line");
        error.message = Some("may not contain line breaks or other control characters".into());
        return Err(error);
    }
    Ok(())
}
