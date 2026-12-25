use example_orders_contracts::OrderPlaced;
use hworks::prelude::*;
use hworks::sea_orm::sea_query::Expr;

use crate::entities::order;

// Queued with each order, so that no crash can keep the order and lose the event.
#[command]
pub struct AnnounceOrder {
    pub order: OrderPlaced,
}

#[command_handler]
pub struct AnnounceOrderHandler {
    db: Db,
    bus: Bus,
}

impl CommandHandler for AnnounceOrderHandler {
    type Command = AnnounceOrder;

    async fn handle(&self, command: AnnounceOrder) -> Result<()> {
        let id = command.order.order_id;
        // A job can run again, so the event can be published twice.
        self.bus.publish(command.order).await?;
        order::Entity::update_many()
            .col_expr(order::Column::Announced, Expr::value(true))
            .filter(order::Column::Id.eq(id))
            .exec(&self.db)
            .await?;
        Ok(())
    }
}
