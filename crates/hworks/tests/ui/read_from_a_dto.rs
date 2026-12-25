use std::borrow::Cow;

use hworks::prelude::*;

#[dto]
#[derive(Clone)]
pub struct Raw {
    #[validate(length(min = 3))]
    pub name: String,
}

// Serde makes the one from the other before anything is validated.
#[dto]
#[serde(from = "Raw")]
pub struct Name {
    pub text: String,
}

#[dto]
#[serde(try_from = "Vec<Raw>")]
pub struct FromMany {
    pub text: String,
}

#[dto]
#[serde(from = "Cow<'static, Raw>")]
pub struct FromCow {
    pub text: String,
}

// It has no rule of its own, and holds one that has.
#[dto]
pub struct Helper {
    pub raw: Option<Raw>,
}

#[dto]
#[serde(from = "Helper")]
pub struct FromHelper {
    pub text: String,
}

// It has no rule, but how deep it goes cannot be known.
#[dto]
pub struct Node {
    pub next: Option<Box<Node>>,
}

#[dto]
#[serde(from = "Node")]
pub struct FromNode {
    pub text: String,
}

// A source named through a macro is seen all the same.
macro_rules! from {
    ($source:literal) => {
        #[dto]
        #[serde(from = $source)]
        pub struct ByMacro {
            pub text: String,
        }

        impl From<Raw> for ByMacro {
            fn from(raw: Raw) -> Self {
                ByMacro { text: raw.name }
            }
        }
    };
}

from!("Raw");

impl From<Raw> for Name {
    fn from(raw: Raw) -> Self {
        Name { text: raw.name }
    }
}

impl From<Vec<Raw>> for FromMany {
    fn from(_: Vec<Raw>) -> Self {
        FromMany { text: String::new() }
    }
}

impl From<Cow<'static, Raw>> for FromCow {
    fn from(_: Cow<'static, Raw>) -> Self {
        FromCow { text: String::new() }
    }
}

impl From<Node> for FromNode {
    fn from(_: Node) -> Self {
        FromNode { text: String::new() }
    }
}

impl From<Helper> for FromHelper {
    fn from(_: Helper) -> Self {
        FromHelper { text: String::new() }
    }
}

fn main() {}
