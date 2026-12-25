use hworks::prelude::*;
use tokio::sync::broadcast::{self, error::RecvError};

use super::delete::UserDeleted;
use super::register::UserRegistered;

#[dto]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Change {
    Registered,
    Deleted,
}

#[response]
#[derive(Clone, Debug)]
pub struct UserNotice {
    pub change: Change,
    pub user_id: i32,
}

// What the streams of this instance listen to. A listener that falls behind misses notices.
#[derive(Clone)]
pub struct Feed(broadcast::Sender<UserNotice>);

impl Default for Feed {
    fn default() -> Self {
        Self(broadcast::channel(64).0)
    }
}

impl Feed {
    fn tell(&self, change: Change, user_id: i32) {
        // Fails only when nobody is listening.
        let _ = self.0.send(UserNotice { change, user_id });
    }
}

#[event_handler]
pub struct AnnounceRegistration {
    feed: Feed,
}

impl EventHandler for AnnounceRegistration {
    type Event = UserRegistered;

    async fn handle(&self, event: &UserRegistered) -> Result<()> {
        self.feed.tell(Change::Registered, event.user_id);
        Ok(())
    }
}

#[event_handler]
pub struct AnnounceDeletion {
    feed: Feed,
}

impl EventHandler for AnnounceDeletion {
    type Event = UserDeleted;

    async fn handle(&self, event: &UserDeleted) -> Result<()> {
        self.feed.tell(Change::Deleted, event.user_id);
        Ok(())
    }
}

#[endpoint]
pub struct WatchUsers {
    feed: Feed,
}

impl Endpoint for WatchUsers {
    type Request = ();
    type Response = EventStream<UserNotice>;

    fn configure(c: &mut Config<Self>) {
        c.get("/users/events")
            .roles(["admin"])
            .summary("Follow registrations and deletions");
    }

    async fn handle(&self, _: ()) -> Result<EventStream<UserNotice>> {
        let mut notices = self.feed.0.subscribe();
        Ok(EventStream::new("user", move |out| async move {
            loop {
                match notices.recv().await {
                    Ok(notice) => out.send(notice).await?,
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return Ok(()),
                }
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::features::users::delete::{DeleteUser, DeleteUserRequest};
    use crate::tests::{admin, member, register, start};
    use tokio::time::timeout;

    #[tokio::test]
    async fn streams_registrations_and_deletions() {
        let app = start().await;
        let mut events = app.as_user(admin()).stream::<WatchUsers>(()).await;

        let user = register(&app, "ann@example.com").await;
        let res = app
            .as_user(admin())
            .call::<DeleteUser>(DeleteUserRequest { id: user.id })
            .await;
        assert_eq!(res.status(), 204);

        for change in [Change::Registered, Change::Deleted] {
            let notice = timeout(Duration::from_secs(10), events.next()).await;
            let notice = notice.expect("no event").expect("the stream closed");
            assert_eq!((notice.change, notice.user_id), (change, user.id));
        }
    }

    #[tokio::test]
    async fn only_an_admin_may_follow() {
        let app = start().await;

        assert_eq!(app.call::<WatchUsers>(()).await.status(), 401);
        let res = app.as_user(member(1)).call::<WatchUsers>(()).await;
        assert_eq!(res.status(), 403);
    }
}
