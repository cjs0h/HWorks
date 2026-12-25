use hworks::prelude::*;
use hworks::{BoxError, Startup};

use crate::entities::product;

// Name, price in cents and stock. There are never any anvils.
const CATALOGUE: [(&str, i64, i64); 3] =
    [("kettle", 2500, 20), ("lamp", 1800, 3), ("anvil", 9900, 0)];

pub async fn seed(startup: Startup) -> Result<(), BoxError> {
    let db: Db = startup.get()?;
    let products = CATALOGUE.map(|(name, price_cents, stock)| product::ActiveModel {
        name: Set(name.to_owned()),
        price_cents: Set(price_cents),
        stock: Set(stock),
    });
    product::Entity::insert_many(products)
        .on_conflict_do_nothing()
        .exec(&db)
        .await?;
    Ok(())
}
