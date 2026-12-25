#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};

use hworks::prelude::*;
use hworks::serde_json::{self, json};

#[derive(Clone, Default)]
pub struct Journal(Arc<Mutex<Vec<String>>>);

// A macro sees the derives below its attribute, so what it would add goes there. The others go
// on either side.
#[derive(Clone, Debug)]
#[response]
#[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema, PartialEq, Eq, Default)]
pub struct Greeting {
    pub text: String,
}

#[derive(Clone, Debug)]
#[command(result = Greeting)]
#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq, Default)]
pub struct Greet {
    pub name: String,
}

#[derive(Clone, Debug)]
#[event]
#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq, Default)]
pub struct Greeted {
    pub name: String,
}

#[command_handler]
pub struct Greeter {
    bus: Bus,
}

impl CommandHandler for Greeter {
    type Command = Greet;

    async fn handle(&self, cmd: Greet) -> Result<Greeting> {
        let name = cmd.name.clone();
        self.bus.publish(Greeted { name }).await?;
        let text = format!("hello {}", cmd.name);
        Ok(Greeting { text })
    }
}

#[event_handler]
pub struct Note {
    journal: Journal,
}

impl EventHandler for Note {
    type Event = Greeted;

    async fn handle(&self, event: &Greeted) -> Result<()> {
        self.journal.0.lock().unwrap().push(format!("{event:?}"));
        Ok(())
    }
}

#[endpoint]
pub struct Hello {
    bus: Bus,
}

impl Endpoint for Hello {
    type Request = ();
    type Response = Greeting;

    fn configure(c: &mut Config<Self>) {
        c.get("/hello").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<Greeting> {
        let name = "Ann".to_owned();
        self.bus.send(Greet { name }).await
    }
}

#[tokio::test]
async fn a_derive_the_developer_wrote_is_not_added_twice() {
    let journal = Journal::default();
    let app = TestApp::new(App::new().service(journal.clone())).await;
    let greeting = app.call::<Hello>(()).await.body();

    let expected = Greeting {
        text: "hello Ann".to_owned(),
    };
    assert_eq!(greeting.clone(), expected);
    assert_eq!(
        journal.0.lock().unwrap().clone(),
        [r#"Greeted { name: "Ann" }"#]
    );
    let written = serde_json::to_value(&greeting).unwrap();
    assert_eq!(written, json!({ "text": "hello Ann" }));
    assert_eq!(
        serde_json::from_value::<Greeting>(written).unwrap(),
        greeting
    );
    let read: Greet = serde_json::from_value(json!({ "name": "Ann" })).unwrap();
    assert_eq!(read, Greet { name: "Ann".into() });
    let read: Greeted = serde_json::from_value(json!({ "name": "Ann" })).unwrap();
    assert_eq!(read, Greeted { name: "Ann".into() });
}
