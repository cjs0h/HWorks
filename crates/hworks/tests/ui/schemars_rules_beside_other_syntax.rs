use hworks::prelude::*;

// `!default` is not `Meta`, and the list holds a rule all the same.
#[dto]
pub struct Negated {
    #[serde(default)]
    #[schemars(!default, length(min = 1))]
    pub name: String,
}

#[dto]
pub struct NegatedExtend {
    #[serde(default)]
    #[schemars(!default, extend("x-note" = { "a": null }, "minLength" = 4))]
    pub name: String,
}

macro_rules! written_by_a_macro {
    ($rule:meta, $format:literal) => {
        #[dto]
        pub struct ByMacro {
            #[schemars($rule)]
            pub name: String,
        }

        #[dto]
        pub struct FormatByMacro {
            #[schemars(extend("format" = $format))]
            pub name: String,
        }
    };
}

written_by_a_macro!(length(min = 1), "email");

#[dto]
pub struct Linked {
    #[schemars(extend("format" = "uri"))]
    pub link: String,
}

fn main() {}
