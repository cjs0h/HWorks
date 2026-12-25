use example_orders_contracts::{OrderAccepted, OrderPlaced, PlaceOrder};
use hworks::prelude::*;
use hworks::sea_orm::sea_query::{Expr, ExprTrait};

use super::announce_order::AnnounceOrder;
use crate::entities::{order, product};

#[command_handler]
pub struct PlaceOrderHandler {
    db: Db,
    jobs: Jobs,
}

impl CommandHandler for PlaceOrderHandler {
    type Command = PlaceOrder;

    async fn handle(&self, command: PlaceOrder) -> Result<OrderAccepted> {
        // A command is not validated on its way in, and it may come from another application.
        let PlaceOrder { product, quantity } = command;
        if quantity == 0 {
            return Err(ApiError::invalid("quantity", "must be at least 1"));
        }
        let wanted = i64::from(quantity);

        let transaction = self.db.begin().await?;
        // Takes the stock only if there is enough, so that two orders cannot take the same.
        let taken = product::Entity::update_many()
            .col_expr(
                product::Column::Stock,
                Expr::col(product::Column::Stock).sub(wanted),
            )
            .filter(product::Column::Name.eq(product.as_str()))
            .filter(product::Column::Stock.gte(wanted))
            .exec(&transaction)
            .await?;
        let product = product::Entity::find_by_id(product)
            .one(&transaction)
            .await?
            .ok_or_else(|| ApiError::invalid("product", "is not sold here"))?;
        if taken.rows_affected == 0 {
            let message = format!("only {} of `{}` left", product.stock, product.name);
            return Err(ApiError::conflict(message));
        }
        let order = order::ActiveModel {
            product: Set(product.name),
            quantity: Set(wanted),
            total_cents: Set(product.price_cents * wanted),
            announced: Set(false),
            ..Default::default()
        }
        .insert(&transaction)
        .await?;
        // The job is written with the order: both are kept, or neither is.
        let placed = OrderPlaced {
            order_id: order.id,
            product: order.product,
            quantity,
            total_cents: order.total_cents,
        };
        self.jobs
            .enqueue_in(&transaction, AnnounceOrder { order: placed })
            .await?;
        transaction.commit().await?;

        Ok(OrderAccepted {
            order_id: order.id,
            total_cents: order.total_cents,
        })
    }
}
