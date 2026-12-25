use hworks::ValidationError;
use hworks::prelude::*;
use hworks::schemars::JsonSchema;
use hworks::serde::{Deserialize, Serialize};

fn known(_: &str) -> Result<(), ValidationError> {
    Ok(())
}

// Each without #[dto], so its rule would never run.
macro_rules! forgotten {
    ($name:ident { $($body:tt)* }) => {
        #[derive(Serialize, Deserialize, JsonSchema)]
        #[serde(crate = "hworks::serde")]
        #[schemars(crate = "hworks::schemars")]
        pub struct $name { $($body)* }
    };
}

forgotten!(Custom {
    #[validate(custom(function = known))]
    pub code: String,
});

forgotten!(Required {
    #[validate(required)]
    pub code: Option<String>,
});

forgotten!(MustMatch {
    pub password: String,
    #[validate(must_match(other = password))]
    pub again: String,
});

forgotten!(Card {
    #[validate(credit_card)]
    pub number: String,
});

#[request]
pub struct ForgottenRequest {
    pub custom: Custom,
    pub required: Option<Required>,
    pub passwords: Vec<MustMatch>,
    pub cards: Box<Card>,
}

fn main() {}
