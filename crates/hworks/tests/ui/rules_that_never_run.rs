use hworks::prelude::*;

// The client cannot send it.
#[dto]
pub struct Skipped {
    #[serde(skip)]
    #[validate(range(min = 1))]
    pub n: u32,
}

#[request]
pub struct NotRead {
    #[serde(skip_deserializing)]
    #[validate(email)]
    pub email: String,
}

#[dto]
#[serde(from = "u32")]
pub struct Converted {
    #[validate(range(max = 1))]
    pub n: u32,
}

#[dto]
#[serde(try_from = "u32")]
pub struct ConvertedAndSkipped {
    #[serde(skip)]
    #[validate(range(max = 1))]
    pub n: u32,
}

impl From<u32> for Converted {
    fn from(n: u32) -> Self {
        Converted { n }
    }
}

impl From<u32> for ConvertedAndSkipped {
    fn from(n: u32) -> Self {
        ConvertedAndSkipped { n }
    }
}

// What arrives is the other crate's type.
#[dto]
#[serde(remote = "std::time::Duration")]
pub struct Wait {
    #[serde(getter = "std::time::Duration::as_secs")]
    #[validate(range(max = 60))]
    pub secs: u64,
}

impl From<Wait> for std::time::Duration {
    fn from(wait: Wait) -> Self {
        std::time::Duration::from_secs(wait.secs)
    }
}

// The rule is found wherever it stands among the other attributes.
#[dto]
pub struct Documented {
    /// Before the rule.
    #[serde(skip)]
    #[validate(email)]
    /// And after it.
    pub mail: String,
}

fn main() {}
