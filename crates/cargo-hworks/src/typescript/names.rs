use std::collections::HashSet;
use std::fmt::Write;

// Invisible and direction-changing characters can make source read differently from what it does.
fn is_hidden(c: char) -> bool {
    matches!(c, '\u{7f}'..='\u{9f}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
        | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

pub fn literal(text: &str) -> String {
    let quoted = serde_json::Value::from(text).to_string();
    let mut out = String::with_capacity(quoted.len());
    for c in quoted.chars() {
        if is_hidden(c) {
            let _ = write!(out, "\\u{:04x}", u32::from(c));
        } else {
            out.push(c);
        }
    }
    out
}

fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

pub fn property(text: &str) -> String {
    if is_identifier(text) {
        text.to_owned()
    } else {
        literal(text)
    }
}

pub fn pascal(text: &str) -> String {
    let mut out = String::new();
    let mut upper = true;
    for c in text.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(if upper { c.to_ascii_uppercase() } else { c });
            upper = false;
        } else {
            upper = true;
        }
    }
    if out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    if out.is_empty() {
        out.push_str("Unnamed");
    }
    out
}

pub fn camel(text: &str) -> String {
    let mut name = pascal(text);
    let run = name.chars().take_while(char::is_ascii_uppercase).count();
    let next_is_lower = name
        .chars()
        .nth(run)
        .is_some_and(|c| c.is_ascii_lowercase());
    let lower = if run > 1 && next_is_lower {
        run - 1
    } else {
        run
    };
    name[..lower].make_ascii_lowercase();
    name
}

pub struct Names(HashSet<String>);

impl Names {
    pub fn reserving(reserved: &[&str]) -> Self {
        Self(reserved.iter().map(|name| (*name).to_owned()).collect())
    }

    pub fn is_taken(&self, name: &str) -> bool {
        self.0.contains(name)
    }

    pub fn claim(&mut self, base: &str) -> String {
        let mut name = base.to_owned();
        let mut number = 1;
        while !self.0.insert(name.clone()) {
            number += 1;
            name = format!("{base}{number}");
        }
        name
    }
}

// Globals and names the generated file relies on; schema names are capitalised before the check.
pub const RESERVED_TYPES: &[&str] = &[
    "AbortController",
    "AbortSignal",
    "ApiError",
    "Array",
    "AsyncGenerator",
    "AsyncIterable",
    "Blob",
    "BodyInit",
    "Boolean",
    "CallOptions",
    "Client",
    "ClientOptions",
    "Date",
    "Error",
    "EventStream",
    "File",
    "FormData",
    "Function",
    "Headers",
    "IdempotentOptions",
    "JSON",
    "NonNullable",
    "Number",
    "Object",
    "Operation",
    "Partial",
    "Problem",
    "Promise",
    "Record",
    "RequestInit",
    "Response",
    "ReturnType",
    "String",
    "Symbol",
    "T",
    "TextDecoder",
    "TypeError",
    "URLSearchParams",
];

// An object literal inherits these, so an optional field of the same name must also accept them.
pub const PROTOTYPE_MEMBERS: &[&str] = &[
    "constructor",
    "hasOwnProperty",
    "isPrototypeOf",
    "propertyIsEnumerable",
    "toLocaleString",
    "toString",
    "valueOf",
];

pub const RESERVED_METHODS: &[&str] = &["__proto__", "then"];

#[cfg(test)]
mod tests {
    use super::{RESERVED_TYPES, pascal};

    #[test]
    fn every_reserved_type_name_can_be_produced() {
        for name in RESERVED_TYPES {
            assert_eq!(pascal(name), *name);
        }
    }
}
