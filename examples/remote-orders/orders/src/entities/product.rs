use hworks::sea_orm;
use hworks::sea_orm::entity::prelude::*;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "product")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub name: String,
    pub price_cents: i64,
    pub stock: i64,
}

impl ActiveModelBehavior for ActiveModel {}
