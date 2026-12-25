use hworks::prelude::*;

#[command(result = u32, stream = u32)]
pub struct Both;

#[command(name = "")]
pub struct Nameless;

#[event(name = "  ")]
pub struct Blank;

#[command]
pub enum NotAStruct {
    One,
}

#[event(result = u32)]
pub struct Answered;

#[command]
pub struct Generic<T> {
    pub value: T,
}

#[command(returns = u32)]
pub struct Misspelled;

#[command_handler(Both)]
pub struct WithArguments;

#[event_handler]
pub enum EnumHandler {
    One,
}

#[command_middleware]
pub struct GenericMiddleware<T> {
    value: T,
}

fn main() {}
