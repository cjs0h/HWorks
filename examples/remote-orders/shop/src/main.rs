#![forbid(unsafe_code)]

use hworks::Env;

#[tokio::main]
async fn main() -> Result<(), hworks::StartupError> {
    example_shop::app(Env("ORDERS_URL"), Env("REMOTE_KEY"))
        .serve(Env("ADDRESS").or("127.0.0.1:3000"))
        .await
}
