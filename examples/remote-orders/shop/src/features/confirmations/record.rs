use example_orders_contracts::OrderPlaced;
use hworks::prelude::*;
use hworks::sea_orm::sea_query::{Expr, ExprTrait, OnConflict};

use crate::entities::confirmation;

#[event_handler]
pub struct RecordConfirmation {
    db: Db,
}

impl EventHandler for RecordConfirmation {
    type Event = OrderPlaced;

    async fn handle(&self, event: &OrderPlaced) -> Result<()> {
        let confirmation = confirmation::ActiveModel {
            order_id: Set(event.order_id),
            product: Set(event.product.clone()),
            quantity: Set(i64::from(event.quantity)),
            total_cents: Set(event.total_cents),
            deliveries: Set(1),
        };
        // An event can arrive more than once: it is one row, which counts them.
        let deliveries = confirmation::Column::Deliveries;
        let again = OnConflict::column(confirmation::Column::OrderId)
            .value(
                deliveries,
                Expr::col((confirmation::Entity, deliveries)).add(1),
            )
            .to_owned();
        confirmation::Entity::insert(confirmation)
            .on_conflict(again)
            .exec_without_returning(&self.db)
            .await?;
        Ok(())
    }
}
