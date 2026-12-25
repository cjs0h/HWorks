#![forbid(unsafe_code)]

// The endpoints sit in private modules and nothing names them: discovery alone finds them.
mod features {
    pub mod ping {
        use hworks::prelude::*;

        #[endpoint]
        pub struct Ping;

        impl Endpoint for Ping {
            type Request = ();
            type Response = String;

            fn configure(c: &mut Config<Self>) {
                c.get("/beta").allow_anonymous();
            }

            async fn handle(&self, _: ()) -> Result<String> {
                Ok("beta".into())
            }
        }
    }

    pub mod who {
        use hworks::prelude::*;

        #[endpoint]
        pub struct WhoAmI {
            user: Principal,
        }

        impl Endpoint for WhoAmI {
            type Request = ();
            type Response = String;

            fn configure(c: &mut Config<Self>) {
                c.get("/beta/me");
            }

            async fn handle(&self, _: ()) -> Result<String> {
                Ok(self.user.id().to_owned())
            }
        }
    }
}

#[hworks::command(result = String)]
pub struct Farewell {
    pub name: String,
}

#[hworks::event]
pub struct Left {
    pub id: u32,
}

static LEAVERS: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

pub fn left(id: u32) -> bool {
    LEAVERS.lock().unwrap().contains(&id)
}

// Nothing names these handlers either.
mod handlers {
    use hworks::prelude::*;

    use super::{Farewell, LEAVERS, Left};

    #[command_handler]
    pub struct FarewellHandler;

    impl CommandHandler for FarewellHandler {
        type Command = Farewell;

        async fn handle(&self, command: Farewell) -> Result<String> {
            Ok(format!("goodbye {} from beta", command.name))
        }
    }

    #[event_handler]
    pub struct OnLeft;

    impl EventHandler for OnLeft {
        type Event = Left;

        async fn handle(&self, event: &Left) -> Result<()> {
            LEAVERS.lock().unwrap().push(event.id);
            Ok(())
        }
    }
}
