#![deny(unused_must_use)]

use hworks::prelude::*;

pub async fn refresh(tokens: Tokens, request: TokenRequest) -> Result<()> {
    tokens.redeem(&request).await?;
    Ok(())
}

fn main() {}
