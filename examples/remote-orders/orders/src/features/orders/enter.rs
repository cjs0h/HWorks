use example_orders_contracts::{OrderAccepted, PlaceOrder};
use hworks::prelude::*;

#[request]
pub struct StaffOrderRequest {
    #[validate(length(min = 1, max = 64))]
    pub product: String,
    #[validate(range(min = 1, max = 100))]
    pub quantity: u32,
}

// For orders taken by staff, at this service itself.
#[endpoint]
pub struct EnterOrder {
    bus: Bus,
}

impl Endpoint for EnterOrder {
    type Request = StaffOrderRequest;
    type Response = Created<OrderAccepted>;

    fn configure(c: &mut Config<Self>) {
        c.post("/orders")
            .roles(["staff"])
            .summary("Enter an order")
            .responds(409, "Not enough in stock");
    }

    async fn handle(&self, req: StaffOrderRequest) -> Result<Created<OrderAccepted>> {
        let command = PlaceOrder {
            product: req.product,
            quantity: req.quantity,
        };
        Ok(Created(self.bus.send(command).await?))
    }
}
