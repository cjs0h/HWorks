use hworks::prelude::*;

#[request]
pub enum Choice {
    One,
    Two,
}

#[request]
pub struct Generic<T> {
    pub value: T,
}

#[endpoint(path = "/x")]
pub struct WithArguments;

#[service]
pub struct Holder<T> {
    value: T,
}

#[mapper]
pub enum NotAStruct {}

fn main() {}
