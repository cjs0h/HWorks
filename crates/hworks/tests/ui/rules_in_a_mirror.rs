use hworks::prelude::*;

#[dto]
pub struct Secs {
    #[validate(range(max = 60))]
    pub n: u64,
}

#[dto]
pub struct Card {
    #[validate(length(min = 1))]
    pub number: String,
}

// Standing for another crate's types.
mod other {
    pub struct Timeout {
        pub secs: super::Secs,
    }

    pub struct Deck(pub Vec<super::Card>);

    pub struct Pair {
        pub plain: u64,
        pub card: super::Card,
    }

    pub struct Held<T> {
        pub value: T,
    }
}

// The value that arrives is a `Timeout`, so the rules of `Secs` would never run.
#[dto]
#[serde(remote = "other::Timeout")]
pub struct TimeoutDef {
    pub secs: Secs,
}

#[dto]
#[serde(remote = "other::Deck")]
pub struct DeckDef(pub Vec<Card>);

// Every field is looked into, not only the first.
#[dto]
#[serde(remote = "other::Pair")]
pub struct PairDef {
    pub plain: u64,
    pub card: Card,
}

// Nothing calls a mirror's checks, so a generic one cannot be looked into.
#[dto]
#[serde(remote = "other::Held")]
pub struct HeldDef<T> {
    pub value: T,
}

fn main() {}
