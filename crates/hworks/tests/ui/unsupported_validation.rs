use hworks::prelude::*;

#[request]
pub struct UnknownRule {
    #[validate(made_up)]
    pub name: String,
}

#[request]
pub struct UnknownArgument {
    #[validate(email(strict = true))]
    pub email: String,
}

#[dto]
pub enum OnAVariant {
    One {
        #[validate(length(min = 1))]
        name: String,
    },
}

// The schema would be looser than what is checked.

#[request]
pub struct TwoLengths {
    #[validate(length(min = 1), length(max = 5))]
    pub name: String,
}

#[request]
pub struct TwoRanges {
    #[validate(range(min = 1))]
    #[validate(range(max = 5))]
    pub count: u32,
}

#[request]
pub struct TwoPatterns {
    #[validate(regex(path = "CODE"), contains(pattern = "-"))]
    pub code: String,
}

#[request]
pub struct TwoFormats {
    #[validate(email, url)]
    pub contact: String,
}

#[request]
pub struct EqualAndMin {
    #[validate(length(min = 2, equal = 5))]
    pub name: String,
}

#[request]
pub struct RepeatedKey {
    #[validate(length(min = 1, min = 5))]
    pub name: String,
}

// Nothing would read it.
#[request]
pub struct Code {
    #[validate(email(code = "taken"))]
    pub email: String,
}

// Rules of other crates, which HWorks would not run.

#[dto]
pub struct ForSchemars {
    #[schemars(length(min = 4))]
    pub name: String,
}

#[request]
pub struct ForExtend {
    #[schemars(extend("x-note" = { "a": null }, "minLength" = 4))]
    pub name: String,
}

#[dto]
pub enum ForSchemarsOnAVariant {
    One(#[schemars(regex(pattern = "a"))] String),
}

#[request]
pub struct ForGarde {
    #[garde(length(min = 4))]
    pub name: String,
}

fn main() {}
