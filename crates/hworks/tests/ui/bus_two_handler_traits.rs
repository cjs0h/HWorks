use hworks::prelude::*;

#[command(stream = u32)]
pub struct Many;

#[command]
pub struct One;

#[command_handler]
pub struct Both;

impl CommandHandler for Both {
    type Command = One;

    async fn handle(&self, _: One) -> Result<()> {
        Ok(())
    }
}

impl StreamHandler for Both {
    type Command = Many;

    async fn handle(&self, _: Many, _: Sender<u32>) -> Result<()> {
        Ok(())
    }
}

fn main() {}
