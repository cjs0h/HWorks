#![forbid(unsafe_code)]

use hworks::Env;

#[tokio::main]
async fn main() -> Result<(), hworks::StartupError> {
    example_orders::app()
        .serve(Env("ADDRESS").or("127.0.0.1:3001"))
        .await
}
