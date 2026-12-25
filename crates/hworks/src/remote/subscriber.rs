// Gets the events of the applications this one subscribes to, and runs its handlers for them.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::join_all;
use tokio::sync::Semaphore;
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};

use super::client::{Links, Target};
use super::wire::{BATCH, CONFIRM, Claim, Delivery, MAX_WAIT, RENEW, Ticket, cut};
use super::{HANDLER_TIME_LIMIT, Remote};
use crate::bus::seams::at_depth;
use crate::bus::{Bus, refused};
use crate::log;
use crate::services::{Startup, Tasks};

// The pause before connecting again, which doubles up to the last one.
const FIRST_RECONNECT: Duration = Duration::from_millis(100);
const LAST_RECONNECT: Duration = Duration::from_secs(30);
// An application that answers sooner than this without events is not asked in a tight loop.
const SHORTEST_POLL: Duration = Duration::from_millis(500);
const SHORTEST_LEASE: Duration = Duration::from_millis(150);
// Longer than any handler runs: what a publisher says beyond it is taken as this.
const LONGEST_LEASE: Duration = Duration::from_secs(365 * 24 * 60 * 60);
// How often an instance whose places are all taken still says what it asks for.
const HEARTBEAT: Duration = Duration::from_secs(10);
// After this long with every place taken, it says so.
const STUCK: Duration = Duration::from_secs(60);

// One subscriber name, with every event it asks one application for.
pub(super) struct Group {
    pub(super) target: Arc<Target>,
    pub(super) subscriber: String,
    pub(super) events: Vec<&'static str>,
    time_limit: Duration,
}

impl Group {
    pub(super) fn all(remote: &Remote, target: &Arc<Target>) -> Vec<Arc<Group>> {
        let mut names: BTreeMap<&str, Vec<&'static str>> = BTreeMap::new();
        for subscription in &remote.subscriptions {
            names
                .entry(&subscription.subscriber)
                .or_default()
                .push(subscription.event.name);
        }
        let time_limit = remote.handler_time_limit.unwrap_or(HANDLER_TIME_LIMIT);
        names
            .into_iter()
            .map(|(subscriber, events)| {
                Arc::new(Group {
                    target: target.clone(),
                    subscriber: subscriber.to_owned(),
                    events,
                    time_limit,
                })
            })
            .collect()
    }

    pub(super) fn claim(&self, max: usize, wait: Duration) -> Claim {
        Claim {
            subscriber: self.subscriber.clone(),
            events: self.events.iter().map(|&event| event.to_owned()).collect(),
            max,
            wait_ms: u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
        }
    }

    // Runs the handlers for one event of the claim that was asked for at `asked`, keeps hold of
    // it while they run, and confirms it when all of them succeeded in time. What is not
    // confirmed comes again.
    pub(super) async fn handle(&self, bus: &Bus, delivery: Delivery, asked: Instant) {
        let Delivery {
            id,
            claim,
            event,
            lease_ms,
            depth,
            payload,
        } = delivery;
        let target = &self.target;
        let base = &target.base;
        let Some(&event) = self.events.iter().find(|name| **name == event) else {
            target.say("not asked for", log::warn, || {
                format!(
                    "{base} sent an event `{}` that was not asked for",
                    cut(&event)
                )
            });
            return;
        };
        let ticket = Ticket {
            subscriber: self.subscriber.clone(),
            id,
            claim,
        };
        let lease = Duration::from_millis(lease_ms).clamp(SHORTEST_LEASE, LONGEST_LEASE);
        // Until when the event is this instance's: counted on its own steady clock from before
        // it asked, or last renewed, so that it is never later than the publisher counts.
        let mut ends = asked + lease;
        // A claim waits for events, so this one may have been made long after it was asked for.
        if asked.elapsed() >= lease / 3 {
            let sent = Instant::now();
            if !matches!(
                timeout(lease, target.tell(RENEW, &ticket)).await,
                Ok(Ok(true))
            ) {
                target.say("not held", log::warn, || {
                    format!(
                        "an event `{event}` of {base} is no longer held, so it was not handled: \
                         it comes again"
                    )
                });
                return;
            }
            ends = sent + lease;
        }
        let delivery = at_depth(depth, bus.deliver(event, payload));
        let delivered = tokio::select! {
            delivered = timeout(self.time_limit, delivery) => delivered,
            () = self.keep(&ticket, event, lease, ends) => {
                target.say("lost hold", log::warn, || {
                    format!(
                        "lost hold of an event `{event}` of {base}, so its handlers were \
                         stopped: it comes again"
                    )
                });
                return;
            }
        };
        match delivered {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                // The bus logs what it refuses, at most once a second.
                if !refused(&error) {
                    target.say("not handled", log::warn, || {
                        format!(
                            "an event `{event}` of {base} was not handled: it comes again later"
                        )
                    });
                }
                return;
            }
            // The handlers were stopped where they waited.
            Err(_) => {
                target.say("too slow", log::warn, || {
                    format!(
                        "the handlers of an event `{event}` of {base} did not finish within \
                         {:?}, so it was given up: it comes again later",
                        self.time_limit
                    )
                });
                return;
            }
        }
        match target.tell(CONFIRM, &ticket).await {
            Ok(true) => {}
            Ok(false) => target.say("held too long", log::warn, || {
                format!(
                    "the handlers of `{event}` took longer than the event was held: it comes \
                     again"
                )
            }),
            Err(why) => target.say("confirm", log::warn, || {
                format!("cannot confirm an event `{event}`, so it comes again: {why}")
            }),
        }
    }

    // Renews the hold until it is lost: the publisher says so, or it is not renewed in time
    // before `ends`.
    async fn keep(&self, ticket: &Ticket, event: &str, lease: Duration, mut ends: Instant) {
        let margin = lease / 10;
        let mut next = ends - lease + lease / 3;
        loop {
            sleep_until(next.min(ends - margin)).await;
            let sent = Instant::now();
            if sent >= ends - margin {
                return;
            }
            match timeout_at(ends - margin, self.target.tell(RENEW, ticket)).await {
                Ok(Ok(true)) => ends = sent + lease,
                Ok(Ok(false)) | Err(_) => return,
                Ok(Err(why)) => self.target.say("renew", log::warn, || {
                    format!("cannot keep hold of an event `{event}`: {why}")
                }),
            }
            next = sent + lease / 3;
        }
    }

    // Every event of a batch at once.
    pub(super) async fn handle_all(&self, bus: &Bus, batch: Vec<Delivery>, asked: Instant) {
        let handled = batch
            .into_iter()
            .map(|delivery| self.handle(bus, delivery, asked));
        join_all(handled).await;
    }
}

// Background work of `serve`: it ends when the application is told to stop.
pub(super) async fn run(startup: Startup) {
    let (Ok(links), Ok(bus)) = (startup.get::<Arc<Links>>(), startup.get::<Bus>()) else {
        return;
    };
    let tasks = startup.tasks().clone();
    drop(startup);
    let groups = links
        .0
        .iter()
        .flat_map(|link| Group::all(&link.remote, &link.target));
    join_all(groups.map(|group| receive(group, bus.clone(), tasks.clone()))).await;
}

pub(super) async fn receive(group: Arc<Group>, bus: Bus, tasks: Tasks) {
    // Each event is handled by a task of its own, so that a slow or failing one does not hold
    // back the others. This is how many may run at once.
    let room = Arc::new(Semaphore::new(BATCH));
    let mut delay = FIRST_RECONNECT;
    let mut lost = false;
    while !tasks.is_stopping() {
        // Waits for a free place. While all are taken, it still says now and then what it asks
        // for, and when that lasts, it says so in the log.
        let full = Instant::now();
        let mut said = false;
        loop {
            let place = tokio::select! {
                () = tasks.stopping() => return,
                place = timeout(HEARTBEAT, room.acquire()) => place,
            };
            if place.is_ok() {
                break;
            }
            if !said && full.elapsed() >= STUCK {
                said = true;
                log::warn(&format!(
                    "all {BATCH} places of the subscriber `{}` have been taken for {:?}, so it \
                     gets no more events: its handlers are slow or hang",
                    group.subscriber, STUCK
                ));
            }
            // A failure is said when it next asks for events.
            let still = group.claim(0, Duration::ZERO);
            tokio::select! {
                () = tasks.stopping() => return,
                _ = group.target.claim(&still) => {}
            }
        }
        let claim = group.claim(room.available_permits(), MAX_WAIT);
        let started = Instant::now();
        let claimed = tokio::select! {
            () = tasks.stopping() => return,
            claimed = group.target.claim(&claim) => claimed,
        };
        let pause = match claimed {
            Ok(batch) => {
                if std::mem::take(&mut lost) {
                    group.target.say("receiving again", log::info, || {
                        format!("receiving events of {} again", group.target.base)
                    });
                }
                delay = FIRST_RECONNECT;
                // What was not asked for does not count, or it could keep this loop busy.
                let asked = |delivery: &Delivery| group.events.contains(&&*delivery.event);
                let empty = !batch.iter().any(asked);
                for delivery in batch {
                    // Never more than were asked for: only this loop takes the room.
                    let Ok(place) = room.clone().try_acquire_owned() else {
                        break;
                    };
                    let (group, bus) = (group.clone(), bus.clone());
                    // Tracked, and not cut short when the application stops: what runs gets
                    // the grace period.
                    tasks.spawn(async move {
                        group.handle(&bus, delivery, started).await;
                        drop(place);
                    });
                }
                match empty {
                    true => SHORTEST_POLL.saturating_sub(started.elapsed()),
                    false => Duration::ZERO,
                }
            }
            Err(why) => {
                // Said once, and not for every try.
                if !std::mem::replace(&mut lost, true) {
                    group.target.say("lost", log::warn, || {
                        format!(
                            "cannot receive events as `{}`, and will keep trying: {why}",
                            group.subscriber
                        )
                    });
                }
                let pause = delay;
                delay = (delay * 2).min(LAST_RECONNECT);
                pause
            }
        };
        tokio::select! {
            () = tasks.stopping() => return,
            () = sleep(pause) => {}
        }
    }
}
