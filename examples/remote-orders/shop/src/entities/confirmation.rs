use hworks::sea_orm;
use hworks::sea_orm::entity::prelude::*;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "confirmation")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub order_id: i32,
    pub product: String,
    pub quantity: i64,
    pub total_cents: i64,
    // How often the event has arrived.
    pub deliveries: i32,
}

impl ActiveModelBehavior for ActiveModel {}
