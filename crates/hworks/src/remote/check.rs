// Startup checks 15 and 16, check 21 for what is listed for remote calls, and whatever else
// can be seen in a `Remote` or `RemoteServer` without reading the environment.

use std::any::TypeId;
use std::collections::{BTreeMap, BTreeSet};

use super::wire::{self, PREFIX};
use super::{Listed, configured};
use crate::app::Model;
use crate::bus::seams::{Handled, catalog};
use crate::services::walk::short_name;
use crate::setting::Setting;

pub(super) fn check(model: &Model, problems: &mut Vec<String>) {
    let Some(configured) = configured(model) else {
        return;
    };
    let catalog = catalog(model);
    if let Some(server) = &configured.server {
        literal_key("RemoteServer::new", &server.key, problems);
        if server.lease.is_zero() {
            problems.push(
                "RemoteServer::event_lease: a claim that lasts no time can never be confirmed: \
                 give it some seconds"
                    .to_owned(),
            );
        }
        if server.event_life.is_zero() {
            problems.push(
                "RemoteServer::expire_events_after: every event would expire at once: give it \
                 some time"
                    .to_owned(),
            );
        }
        for name in &server.known_subscribers {
            subscriber("RemoteServer::known_subscribers", name, problems);
        }
        for served in &server.commands {
            if !catalog.has_handler(served.command.id) {
                let command = short_name(served.command.type_name);
                problems.push(format!(
                    "`{command}` is listed on RemoteServer but has no handler here: add a \
                     #[command_handler] for it, or remove .command::<{command}>()"
                ));
            }
        }
        for endpoint in model.endpoints() {
            if endpoint.path.starts_with(PREFIX) {
                problems.push(format!(
                    "`{}`: the path `{}` is reserved for remote calls: give the endpoint a route \
                     outside `{PREFIX}`",
                    endpoint.name, endpoint.path
                ));
            }
        }
    }
    // What several `Remote`s list is reported once.
    let mut reported = BTreeSet::new();
    for remote in &configured.remotes {
        literal_key("Remote::new", &remote.key, problems);
        if let Some(Err(why)) = remote.url.literal().map(wire::base_url) {
            problems.push(format!("Remote::new: the URL {why}"));
        }
        if remote
            .handler_time_limit
            .is_some_and(|limit| limit.is_zero())
        {
            problems.push(
                "Remote::handler_time_limit: handlers that get no time cannot handle an event: \
                 give them some seconds"
                    .to_owned(),
            );
        }
        for command in remote.commands.iter().map(|called| &called.command) {
            if catalog.has_handler(command.id) && reported.insert(command.id) {
                let command = short_name(command.type_name);
                problems.push(format!(
                    "`{command}` has a handler here and is also listed on a Remote: remove the \
                     handler, or remove .command::<{command}>() from the Remote{}",
                    of_another_application(model)
                ));
            }
        }
        for subscription in &remote.subscriptions {
            let id = subscription.event.id;
            if !catalog.events.iter().any(|event| event.type_id == id) && reported.insert(id) {
                let event = short_name(subscription.event.type_name);
                problems.push(format!(
                    "`{event}` is subscribed on a Remote but has no handler here: add an \
                     #[event_handler] for it, or remove .subscribe::<{event}>(..)"
                ));
            }
            subscriber("Remote::subscribe", &subscription.subscriber, problems);
        }
    }

    let served = configured.server.iter().flat_map(|server| &server.commands);
    let called = configured
        .remotes
        .iter()
        .flat_map(|remote| &remote.commands);
    let commands = served
        .map(|served| &served.command)
        .chain(called.map(|called| &called.command));
    names(model, "command", &catalog.commands, commands, problems);
    let published = configured.server.iter().flat_map(|server| &server.events);
    let received = configured
        .remotes
        .iter()
        .flat_map(|remote| &remote.subscriptions)
        .map(|subscription| &subscription.event);
    let events = published.map(|published| &published.event).chain(received);
    names(model, "event", &catalog.events, events, problems);
}

// A program that links more than one application finds the handlers of all of them.
fn of_another_application(model: &Model) -> &'static str {
    match model.discovers_every_crate() {
        true => {
            ". If this binary links more than one application, limit each with \
             `App::discover_in([..])`"
        }
        false => "",
    }
}

fn literal_key(owner: &str, key: &Setting, problems: &mut Vec<String>) {
    if let Some(why) = key.literal().and_then(wire::key_problem) {
        problems.push(format!("{owner}: the key {why}"));
    }
}

fn subscriber(owner: &str, name: &str, problems: &mut Vec<String>) {
    if !wire::subscriber_ok(name) {
        problems.push(format!(
            "{owner}: {name:?} is not a subscriber name: use 1 to 64 letters, digits, `.`, `_` \
             or `-`"
        ));
    }
}

// Check 21 over what is handled and what is listed, and whether each listed name can travel.
fn names<'a>(
    model: &Model,
    what: &str,
    handled: &'a [Handled],
    listed: impl Iterator<Item = &'a Listed>,
    problems: &mut Vec<String>,
) {
    let mut by_name: BTreeMap<&str, BTreeMap<TypeId, &str>> = BTreeMap::new();
    for one in handled {
        let types = by_name.entry(one.name).or_default();
        types.insert(one.type_id, one.type_name);
    }
    let mut only_listed = BTreeSet::new();
    for one in listed {
        let types = by_name.entry(one.name).or_default();
        if types.insert(one.id, one.type_name).is_none() {
            only_listed.insert(one.id);
        }
        if !wire::name_ok(one.name) {
            problems.push(format!(
                "`{}`: the name {:?} cannot go over a remote call: give it one of up to {} \
                 letters, digits, `.`, `_`, `-` or `:` with #[{what}(name = \"..\")]",
                short_name(one.type_name),
                one.name,
                wire::NAME_LIMIT
            ));
        }
    }
    for (name, types) in by_name {
        // Two types this application handles under one name are reported by the bus.
        if types.len() < 2 || !types.keys().any(|id| only_listed.contains(id)) {
            continue;
        }
        let full: BTreeSet<&str> = types.values().copied().collect();
        let short: BTreeSet<String> = full.iter().map(|full| short_name(full)).collect();
        let types: Vec<String> = full
            .iter()
            .map(|one| match short.len() == types.len() {
                true => format!("`{}`", short_name(one)),
                false => format!("`{one}`"),
            })
            .collect();
        // Then one of them may be of another application that was found by accident.
        let found = handled.iter().any(|one| one.name == name);
        let hint = if found {
            of_another_application(model)
        } else {
            ""
        };
        problems.push(format!(
            "{} are both {what}s named `{name}`: give one of them another name with \
             #[{what}(name = \"..\")]{hint}",
            types.join(" and ")
        ));
    }
}
