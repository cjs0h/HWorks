use hworks::prelude::*;

#[response]
pub struct Named {
    #[validate(length(max = 3))]
    pub name: String,
}

#[response]
pub enum Choice {
    One {
        #[validate(range(max = 1))]
        n: u32,
    },
}

#[response]
pub struct Mailed {
    #[r#validate(email)]
    pub mail: String,
}

// `skip` is not a rule, and a `#[dto]`, which may be read as well, keeps its rules.
#[response]
pub struct Fine {
    #[validate(skip)]
    pub name: String,
}

#[dto]
pub struct Both {
    #[validate(length(max = 3))]
    pub name: String,
}

fn main() {}
