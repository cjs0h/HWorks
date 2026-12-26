use std::time::Duration;

use hworks::prelude::*;

use crate::entities::confirmation;

#[dto]
pub struct Confirmation {
    pub order_id: i32,
    pub product: String,
    pub quantity: i64,
    pub total_cents: i64,
    pub deliveries: i32,
}

#[response]
pub struct ConfirmationList {
    pub confirmations: Vec<Confirmation>,
}

#[endpoint]
pub struct ListConfirmations {
    db: Db,
}

impl Endpoint for ListConfirmations {
    type Request = ();
    type Response = ConfirmationList;

    fn configure(c: &mut Config<Self>) {
        c.get("/confirmations")
            .allow_anonymous()
            .throttle(300, Duration::from_secs(60))
            .summary("The latest 100 confirmed orders");
    }

    async fn handle(&self, _: ()) -> Result<ConfirmationList> {
        let rows = confirmation::Entity::find()
            .order_by_desc(confirmation::Column::OrderId)
            .limit(100)
            .all(&self.db)
            .await?;
        let confirmations = rows
            .into_iter()
            .map(|row| Confirmation {
                order_id: row.order_id,
                product: row.product,
                quantity: row.quantity,
                total_cents: row.total_cents,
                deliveries: row.deliveries,
            })
            .collect();
        Ok(ConfirmationList { confirmations })
    }
}
