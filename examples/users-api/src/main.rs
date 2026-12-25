#![forbid(unsafe_code)]

mod accounts;
mod app;
mod entities;
mod features;
mod storage;
#[cfg(test)]
mod tests;

#[tokio::main]
async fn main() -> Result<(), hworks::StartupError> {
    let address = std::env::var("ADDRESS");
    let address = address.as_deref().unwrap_or("127.0.0.1:3000");
    app::app().serve(address).await
}
