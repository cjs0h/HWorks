use std::time::Duration;

use example_orders_contracts::{OrderAccepted, PlaceOrder};
use hworks::StatusCode;
use hworks::prelude::*;

#[request]
pub struct OrderRequest {
    #[validate(length(min = 1, max = 64))]
    pub product: String,
    #[validate(range(min = 1, max = 100))]
    pub quantity: u32,
}

#[endpoint]
pub struct SubmitOrder {
    bus: Bus,
}

impl Endpoint for SubmitOrder {
    type Request = OrderRequest;
    type Response = Created<OrderAccepted>;

    fn configure(c: &mut Config<Self>) {
        c.post("/orders")
            .allow_anonymous()
            .throttle(30, Duration::from_secs(60))
            .summary("Place an order")
            .responds(409, "Not enough in stock")
            .responds(503, "The orders service cannot be reached");
    }

    async fn handle(&self, req: OrderRequest) -> Result<Created<OrderAccepted>> {
        // The orders service runs it: its result and its refusals come back here.
        let command = PlaceOrder {
            product: req.product,
            quantity: req.quantity,
        };
        let accepted = self.bus.send(command).await.map_err(|error| {
            match remote_failure(&error) {
                // It never left, so the client may safely try again. The log says why it
                // did not leave, which the client is not told.
                Some(RemoteFailure::NotSent) => ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "the orders service cannot be reached: nothing was ordered",
                )
                .with_cause(error),
                // Anything else stays as it is: without an answer, the order may have run.
                _ => error,
            }
        })?;
        Ok(Created(accepted))
    }
}
