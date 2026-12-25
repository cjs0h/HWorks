use hworks::prelude::*;

use crate::entities::order;

#[dto]
pub struct OrderLine {
    pub order_id: i32,
    pub product: String,
    pub quantity: i64,
    pub total_cents: i64,
    pub announced: bool,
}

#[response]
pub struct OrderList {
    pub orders: Vec<OrderLine>,
}

#[endpoint]
pub struct ListOrders {
    db: Db,
}

impl Endpoint for ListOrders {
    type Request = ();
    type Response = OrderList;

    fn configure(c: &mut Config<Self>) {
        c.get("/orders")
            .roles(["staff"])
            .summary("The latest 100 orders");
    }

    async fn handle(&self, _: ()) -> Result<OrderList> {
        let orders = order::Entity::find()
            .order_by_desc(order::Column::Id)
            .limit(100)
            .all(&self.db)
            .await?;
        let orders = orders
            .into_iter()
            .map(|order| OrderLine {
                order_id: order.id,
                product: order.product,
                quantity: order.quantity,
                total_cents: order.total_cents,
                announced: order.announced,
            })
            .collect();
        Ok(OrderList { orders })
    }
}
