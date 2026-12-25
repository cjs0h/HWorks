// A user table whose key is two columns.

use hworks::UserEntity;
use hworks::sea_orm;
use hworks::sea_orm::entity::prelude::*;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "member")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub tenant: i32,
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: i32,
    #[sea_orm(unique)]
    pub email: String,
    pub password_hash: Option<hworks::PasswordHash>,
    pub role: String,
    pub disabled: bool,
}

impl ActiveModelBehavior for ActiveModel {}

impl UserEntity for Entity {
    const EMAIL: Column = Column::Email;
    const PASSWORD_HASH: Column = Column::PasswordHash;
    const ROLE: Column = Column::Role;
    const DISABLED: Column = Column::Disabled;
}

fn main() {}
