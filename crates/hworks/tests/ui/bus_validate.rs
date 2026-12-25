use hworks::prelude::*;

#[command]
pub struct Charge {
    #[validate(range(min = 1))]
    pub cents: u32,
}

#[event]
pub struct Charged {
    #[validate(range(min = 1))]
    pub cents: u32,
}

#[command]
pub struct Refund {
    #[cfg_attr(all(), validate(range(min = 1)))]
    pub cents: u32,
}

fn main() {}
