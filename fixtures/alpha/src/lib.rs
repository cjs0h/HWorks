#![forbid(unsafe_code)]

use std::sync::{LazyLock, Mutex};

use hworks::prelude::*;
use hworks::regex::Regex;

static SKU: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Z]{3}-\d+$").unwrap());

#[response]
pub struct Greeting {
    pub from: String,
}

#[dto]
#[derive(Clone, Copy)]
pub enum Size {
    Small,
    Large,
}

#[dto]
pub struct Line {
    #[validate(regex(path = *SKU))]
    pub sku: String,
    pub size: Size,
}

#[request]
pub struct OrderRequest {
    pub id: u32,
    #[header("x-tenant")]
    pub tenant: Option<String>,
    #[claim("sub")]
    pub buyer: String,
    #[validate(length(min = 1), nested)]
    pub lines: Vec<Line>,
}

#[response]
pub struct OrderResponse {
    pub id: u32,
    pub buyer: String,
    pub lines: usize,
    pub tenant: Option<String>,
}

#[service]
pub struct Numbers;

impl Numbers {
    pub fn next(&self, id: u32) -> u32 {
        id + 1
    }
}

#[mapper]
pub struct Orders {
    numbers: Numbers,
}

impl FromEntity<OrderRequest> for Orders {
    type Response = OrderResponse;

    fn from_entity(&self, request: OrderRequest) -> OrderResponse {
        OrderResponse {
            id: self.numbers.next(request.id),
            buyer: request.buyer,
            lines: request.lines.len(),
            tenant: request.tenant,
        }
    }
}

#[processor]
pub struct Stamp;

impl<E: Endpoint> PreProcessor<E> for Stamp {
    async fn run(&self, ctx: &mut PreContext<'_, E>) -> Result<()> {
        match ctx.header("x-closed") {
            Some(_) => Err(ApiError::conflict("the shop is closed")),
            None => Ok(()),
        }
    }
}

#[endpoint]
pub struct Ping;

impl Endpoint for Ping {
    type Request = ();
    type Response = Greeting;

    fn configure(c: &mut Config<Self>) {
        c.get("/alpha").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<Greeting> {
        Ok(Greeting {
            from: "alpha".into(),
        })
    }
}

#[endpoint]
pub struct PlaceOrder {
    orders: Orders,
}

impl Endpoint for PlaceOrder {
    type Request = OrderRequest;
    type Response = Created<OrderResponse>;

    fn configure(c: &mut Config<Self>) {
        c.post("/alpha/orders/{id}").pre_processor::<Stamp>();
    }

    async fn handle(&self, req: OrderRequest) -> Result<Created<OrderResponse>> {
        Ok(Created(self.orders.from_entity(req)))
    }
}

#[command(result = String)]
pub struct Greet {
    pub name: String,
}

#[command_handler]
pub struct GreetHandler {
    numbers: Numbers,
}

impl CommandHandler for GreetHandler {
    type Command = Greet;

    async fn handle(&self, command: Greet) -> Result<String> {
        let number = self.numbers.next(0);
        Ok(format!("hello {} from alpha {number}", command.name))
    }
}

#[event]
pub struct Visited {
    pub id: u32,
}

static VISITS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

pub fn visited(id: u32) -> bool {
    VISITS.lock().unwrap().contains(&id)
}

#[event_handler]
pub struct OnVisited;

impl EventHandler for OnVisited {
    type Event = Visited;

    async fn handle(&self, event: &Visited) -> Result<()> {
        VISITS.lock().unwrap().push(event.id);
        Ok(())
    }
}
