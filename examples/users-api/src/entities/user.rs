// The derives name `sea_orm`, so it has to be in scope.
use hworks::sea_orm::{self, entity::prelude::*};
use hworks::{PasswordHash, UserEntity, dto};

pub type Users = hworks::Users<Entity>;

#[dto]
#[derive(Clone, Copy, Debug, PartialEq, Eq, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "String", db_type = "String(StringLen::N(16))")]
#[serde(rename_all = "lowercase")]
pub enum Role {
    #[sea_orm(string_value = "member")]
    Member,
    #[sea_orm(string_value = "admin")]
    Admin,
}

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "user")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub name: String,
    #[sea_orm(unique)]
    pub email: String,
    pub password_hash: PasswordHash,
    pub role: Role,
    #[sea_orm(default_value = false)]
    pub disabled: bool,
    pub avatar: Option<String>,
    pub created_at: DateTimeUtc,
}

impl ActiveModelBehavior for ActiveModel {}

// What `Users` keeps accounts by, and `App::users` looks callers up by.
impl UserEntity for Entity {
    const EMAIL: Column = Column::Email;
    const PASSWORD_HASH: Column = Column::PasswordHash;
    const ROLE: Column = Column::Role;
    const DISABLED: Column = Column::Disabled;
}
