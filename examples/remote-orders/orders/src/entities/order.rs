use hworks::sea_orm;
use hworks::sea_orm::entity::prelude::*;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "customer_order")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub product: String,
    pub quantity: i64,
    pub total_cents: i64,
    pub announced: bool,
}

impl ActiveModelBehavior for ActiveModel {}
