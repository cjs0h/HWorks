use hworks::prelude::*;

#[command_handler]
pub struct HandlesNothing;

#[event_handler]
pub struct HearsNothing;

#[command_middleware]
pub struct DoesNothing;

pub struct Unmarked;

impl CommandHandler for Unmarked {
    type Command = Ping;

    async fn handle(&self, _: Ping) -> Result<()> {
        Ok(())
    }
}

#[command]
pub struct Ping;

#[command]
pub struct Pong;

fn main() {
    let _ = App::new().command_handler::<Unmarked>();
    let _ = App::new().command_middleware::<DoesNothing>();
}
