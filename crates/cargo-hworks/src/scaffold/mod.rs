//! `cargo hworks new`, `add` and `make`.
//!
//! A generator plans what it writes in `Changes`; the other shared modules are `project`,
//! `modules`, `chain`, `manifest`, `names` and `fields`.

mod add;
mod auth;
mod chain;
mod changes;
mod columns;
mod entity;
mod fields;
mod files;
mod group;
mod history;
mod make;
mod manifest;
mod messaging;
mod migration;
mod modules;
mod names;
mod new;
mod parts;
mod project;
mod reader;
mod resource;
mod types;

pub use add::{Add, add};
pub use make::{Make, make};
pub use new::{New, new_project};

// Fills the `@@key@@` places of a template. One pass, so a value is never read as a template.
// What an endpoint that is open to everyone says of itself, and what its file imports for it. Anyone
// may call it, so it limits how often one client address does.
fn open_to_all(method: &str) -> String {
    let calls = if method == "get" { 300 } else { 30 };
    format!(
        "\n            .allow_anonymous()\n            .throttle({calls}, Duration::from_secs(60))"
    )
}

const FOR_OPEN: &str = "use std::time::Duration;\n\n";

fn render(template: &str, values: &[(&str, &str)]) -> String {
    let parts = template.split("@@").enumerate();
    parts
        .map(|(number, part)| match number % 2 {
            0 => part,
            _ => values
                .iter()
                .find(|(key, _)| *key == part)
                .map(|(_, value)| *value)
                .expect("a template names a value it is not given"),
        })
        .collect()
}
