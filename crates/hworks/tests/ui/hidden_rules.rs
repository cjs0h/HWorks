use hworks::prelude::*;

#[dto]
pub struct Card {
    #[cfg_attr(all(), validate(length(min = 1)))]
    pub number: String,
    #[cfg_attr(all(), schemars(length(min = 1)))]
    pub name: String,
    #[cfg_attr(all(), cfg_attr(all(), garde(length(min = 1))))]
    pub holder: String,
}

#[request]
pub struct PayRequest {
    #[cfg_attr(test, schemars(title = "Amount"))]
    pub amount: u32,
}

#[response]
pub struct Paid {
    #[cfg_attr(all(), schemars(range(min = 1)))]
    pub amount: u32,
}

#[dto]
pub enum Method {
    #[cfg_attr(all(), schemars(extend("minProperties" = 1)))]
    Cash { amount: u32 },
}

#[dto]
#[cfg_attr(all(), schemars(extend("required" = ["name"])))]
pub struct Titled {
    pub name: Option<String>,
}

// A rule written through a `macro_rules` of the developer's is read all the same.
macro_rules! conditional {
    ($rule:meta) => {
        #[dto]
        pub struct Made {
            #[cfg_attr(all(), $rule)]
            pub name: String,
        }
    };
}

conditional!(validate(email));

#[dto]
pub struct SkippedWithARule {
    #[validate(skip, length(max = 1))]
    pub name: String,
}

#[dto]
pub struct SkippedBesideARule {
    #[validate(email)]
    #[validate(skip)]
    pub mail: String,
}

#[dto]
pub struct SkippedAndNested {
    #[validate(nested, skip)]
    pub card: Card,
}

#[dto]
pub struct NoScheme {
    #[validate(url(schemes()))]
    pub link: String,
}

#[dto]
pub struct MoreThanAScheme {
    #[validate(url(schemes("ftp://")))]
    pub link: String,
}

#[dto]
pub struct SchemesOfAMailAddress {
    #[validate(email(schemes("ftp")))]
    pub mail: String,
}

#[dto]
pub struct SchemeNotInAList {
    #[validate(url(schemes = "ftp"))]
    pub link: String,
}

fn main() {}
