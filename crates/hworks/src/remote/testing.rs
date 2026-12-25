// Two `TestApp`s as two applications, without a socket (design 7.13).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use super::client::{Link, Links};
use super::subscriber::Group;
use super::wire::BATCH;
use super::{Configured, Remote, RemoteServer};
use crate::testing::TestApp;

fn links(app: &TestApp) -> Arc<Links> {
    app.services()
        .get()
        .expect("the application has no App::remote")
}

// Whether `remote` names anything that `server` serves.
fn goes_to(remote: &Remote, server: &RemoteServer) -> bool {
    let commands = remote.commands.iter().any(|called| {
        server
            .commands
            .iter()
            .any(|served| served.command.name == called.command.name)
    });
    let events = remote.subscriptions.iter().any(|subscription| {
        server
            .events
            .iter()
            .any(|published| published.event.name == subscription.event.name)
    });
    commands || events
}

// Whether the two name a command or an event of the same name.
fn overlap(one: &Remote, other: &Remote) -> bool {
    let commands = one.commands.iter().any(|a| {
        other
            .commands
            .iter()
            .any(|b| a.command.name == b.command.name)
    });
    let events = one.subscriptions.iter().any(|a| {
        other
            .subscriptions
            .iter()
            .any(|b| a.event.name == b.event.name)
    });
    commands || events
}

impl TestApp {
    /// Connects this application to `server` in-process: every `App::remote` of this one that
    /// names a command or event `server` lists now goes there. Its subscribers are registered,
    /// and `receive_remote_events` gets what `server` publishes. Of several addresses that name
    /// the same, one call takes one, in the order given and those not linked yet first: link
    /// once for each of them.
    pub async fn link(&self, server: &TestApp) {
        let served = server
            .model()
            .extensions()
            .get::<Configured>()
            .and_then(|configured| configured.server.clone())
            .expect("the application linked to has no App::remote_server");
        let links = links(self);
        let matching = links.0.iter();
        let mut matching: Vec<&Link> = matching
            .filter(|link| goes_to(&link.remote, &served))
            .collect();
        matching.sort_by_key(|link| link.target.is_linked());
        let mut taken: Vec<&Link> = Vec::new();
        for link in matching {
            if taken
                .iter()
                .any(|other| overlap(&other.remote, &link.remote))
            {
                continue;
            }
            taken.push(link);
            link.target.use_router(server.router());
            for group in Group::all(&link.remote, &link.target) {
                let register = group.claim(0, Duration::ZERO);
                if let Err(why) = group.target.claim(&register).await {
                    panic!("cannot subscribe as `{}`: {why}", group.subscriber);
                }
            }
        }
        assert!(
            !taken.is_empty(),
            "no App::remote of this application names what the other one serves"
        );
    }

    /// Runs this application's handlers for every remote event that waits for it, and returns
    /// when they have finished. As under `serve`, an event is confirmed when all of them
    /// succeeded, and comes again otherwise, some time later.
    pub async fn receive_remote_events(&self) {
        let bus = self.bus();
        let mut seen = HashSet::new();
        for (number, link) in links(self).0.iter().enumerate() {
            for group in Group::all(&link.remote, &link.target) {
                let claim = group.claim(BATCH, Duration::ZERO);
                loop {
                    let asked = Instant::now();
                    let mut batch = match group.target.claim(&claim).await {
                        Ok(batch) => batch,
                        Err(why) => panic!("cannot receive events: {why}"),
                    };
                    // One that failed is not run again by the same call.
                    batch.retain(|delivery| seen.insert((number, delivery.id)));
                    if batch.is_empty() {
                        break;
                    }
                    group.handle_all(&bus, batch, asked).await;
                }
            }
        }
    }
}
