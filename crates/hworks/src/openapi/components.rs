use std::collections::{BTreeMap, BTreeSet};

use percent_encoding::percent_decode_str;
use schemars::SchemaGenerator;
use serde_json::{Map, Value};

use super::TypeEntry;
use crate::errors::Problem;

// Until every schema is read and named, a `$ref` or `x-hworks-request` holds one of these
// marks followed by the identity of a type.
pub(super) const INPUT: &str = "\u{1}I";
pub(super) const OUTPUT: &str = "\u{1}O";
pub(super) const BODY: &str = "\u{1}B";
pub(super) const REQUEST: &str = "\u{1}R";

// Schemas by the identity of their type: its module path, name and type arguments.
pub(super) type Schemas = BTreeMap<String, Value>;

// A type, and what follows its name where its two shapes are listed apart.
type Key<'a> = (&'a str, &'static str);

// Identities that schemars gives types of other crates.
const FOREIGN: [&str; 10] = [
    "std::num::",
    "std::time::",
    "std::ffi::",
    "chrono::",
    "jiff::",
    "uuid::Uuid",
    "url::Url",
    "semver::Version",
    "bytes::Bytes",
    "either::Either<",
];

// What the requests and responses define, by identity, and where two of them first define
// one identity differently.
#[derive(Default)]
pub(super) struct Definitions {
    pub(super) inputs: Schemas,
    pub(super) outputs: Schemas,
    // Request types as a whole.
    pub(super) requests: Schemas,
    // Each shape as first met, and the request or response that had it.
    met: BTreeMap<(&'static str, String), (Value, String)>,
    // The identity's mark, and the two places.
    clashes: BTreeMap<String, (&'static str, String, String)>,
}

impl Definitions {
    // `mark` is `INPUT` or `OUTPUT`, and `found` what a generator of that one request or
    // response defined.
    pub(super) fn add(&mut self, mark: &'static str, found: Schemas, origin: &str) {
        for (id, schema) in found {
            self.meet(mark, &id, &schema, origin);
            let all = if mark == INPUT {
                &mut self.inputs
            } else {
                &mut self.outputs
            };
            all.entry(id).or_insert(schema);
        }
    }

    // A whole request type is compared as `mark`.
    pub(super) fn add_request(
        &mut self,
        mark: &'static str,
        id: &str,
        schema: &Value,
        origin: &str,
    ) {
        self.meet(mark, id, schema, origin);
        self.requests.insert(id.to_owned(), schema.clone());
    }

    fn meet(&mut self, mark: &'static str, id: &str, schema: &Value, origin: &str) {
        let met = self.met.entry((mark, id.to_owned()));
        let (first, from) = met.or_insert_with(|| (schema.clone(), origin.to_owned()));
        if first != schema {
            let places = || (mark, from.clone(), origin.to_owned());
            self.clashes.entry(id.to_owned()).or_insert_with(places);
        }
    }
}

// Takes a generator's definitions, and marks their references and those of `roots`.
pub(super) fn take<'a>(
    generator: &mut SchemaGenerator,
    mark: &str,
    roots: impl IntoIterator<Item = &'a mut Value>,
) -> Schemas {
    let definitions = generator.take_definitions(true);
    let ids = identities(generator, &definitions);
    let marked = |reference: &str| {
        let id = ids.get(&target(reference)?)?;
        Some(format!("{mark}{id}"))
    };
    for root in roots {
        rewrite(root, &marked);
    }
    definitions
        .into_iter()
        .map(|(name, mut schema)| {
            rewrite(&mut schema, &marked);
            (ids[&name].clone(), schema)
        })
        .collect()
}

#[cfg(test)]
thread_local! {
    // Stands for a schemars whose `Debug` output no longer names the types.
    static UNREADABLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// schemars does not say which type a definition's name stands for. Its `Debug` output does.
fn identities(
    generator: &SchemaGenerator,
    definitions: &Map<String, Value>,
) -> BTreeMap<String, String> {
    let contract = generator.contract();
    let debug = format!("{generator:?}");
    #[cfg(test)]
    let debug = if UNREADABLE.get() {
        String::new()
    } else {
        debug
    };
    let identity = |name: &String| {
        let end = debug.find(&format!("\", {contract:?}): {name:?}"))?;
        let opening = "SchemaUid(\"";
        let start = debug[..end].rfind(opening)? + opening.len();
        Some(debug[start..end].to_owned())
    };
    definitions
        .keys()
        .map(|name| (name.clone(), identity(name).unwrap_or_else(|| name.clone())))
        .collect()
}

// False once a newer schemars stops showing which type a name stands for.
pub(super) fn can_identify() -> bool {
    let mut generator = SchemaGenerator::default();
    generator.subschema_for::<Problem>();
    let definitions = generator.take_definitions(false);
    let ids = identities(&generator, &definitions);
    ids.values().any(|id| id.ends_with("::Problem"))
}

// Names every schema the document leads to, writes the references and returns the components,
// with the types that could not be given a name of their own.
// `bodies` are the request types listed as a component.
pub(super) fn assemble(
    document: &mut Value,
    definitions: &Definitions,
    bodies: &Schemas,
) -> (Map<String, Value>, Vec<String>) {
    let Definitions {
        inputs,
        outputs,
        requests,
        clashes,
        ..
    } = definitions;
    let differing = differing(inputs, outputs, requests);
    let declared: Vec<&TypeEntry> = inventory::iter::<TypeEntry>.into_iter().collect();
    let used = inputs.keys().chain(outputs.keys()).chain(requests.keys());
    let mut problems = Vec::new();
    shared_identities(&declared, &used.collect(), &mut problems);

    let mut reached = BTreeSet::new();
    let mut pending = Vec::new();
    marks(document, &mut pending);
    while let Some(mark) = pending.pop() {
        let (kind, id) = mark.split_at(INPUT.len());
        let schema = match kind {
            INPUT => inputs.get(id),
            OUTPUT => outputs.get(id),
            BODY => bodies.get(id),
            _ => None,
        };
        if reached.insert(mark)
            && let Some(schema) = schema
        {
            marks(schema, &mut pending);
        }
    }

    // Told from the type alone, so that a new endpoint never moves a name. A request type
    // keeps its name for what it reads, and any other type for what it writes.
    let suffix = |kind: &str, id: &str| {
        let request = || declared.iter().any(|t| t.request && t.stands_for(id));
        match (differing.contains(id), kind == OUTPUT) {
            (true, true) if request() => "Output",
            (true, false) if !request() => "Input",
            _ => "",
        }
    };
    let mut schemas: BTreeMap<Key, &Value> = BTreeMap::new();
    let mut wanted = BTreeSet::new();
    // In this order: a body stands for its type's input, and equal shapes are the output's.
    for mark in &reached {
        let (kind, id) = mark.split_at(INPUT.len());
        let key = (id, suffix(kind, id));
        match kind {
            BODY => drop(schemas.insert(key, &bodies[id])),
            INPUT => drop(schemas.entry(key).or_insert(&inputs[id])),
            OUTPUT => drop(schemas.insert(key, &outputs[id])),
            _ => drop(wanted.insert(key)),
        }
    }
    wanted.extend(schemas.keys().copied());
    let starts = |id: &str| starts(id, [inputs, outputs, requests]);
    let names = names(&wanted, starts, &declared, &mut problems);
    for (id, (mark, first, second)) in clashes {
        // Declared twins are already reported, by their names. A type that the document does
        // not list cannot be described wrongly.
        let twins = declared.iter().filter(|entry| entry.stands_for(id)).count() > 1;
        let form = names.get(&(id.as_str(), suffix(mark, id)));
        let any = || names.iter().find(|((listed, _), _)| listed == id);
        if let Some(name) = form.or_else(|| any().map(|(_, name)| name))
            && !twins
        {
            problems.push(format!(
                "{first} and {second} define `{name}` differently, so the OpenAPI document cannot \
                 list it once: give one of the two types another published name with \
                 #[serde(rename = \"..\")], or another `schema_name` and `schema_id` if its schema \
                 is written by hand"
            ));
        }
    }

    let written = |mark: &str| {
        let (kind, id) = mark.split_at_checked(INPUT.len())?;
        let name = names.get(&(id, suffix(kind, id)))?;
        match kind {
            REQUEST => Some(name.clone()),
            _ => Some(format!("#/components/schemas/{name}")),
        }
    };
    let components = schemas
        .iter()
        .map(|(key, schema)| {
            let mut schema = (*schema).clone();
            rewrite(&mut schema, &written);
            (names[key].clone(), schema)
        })
        .collect();
    rewrite(document, &written);
    (components, problems)
}

// Two declared types with one identity would both be described by whichever was read first.
fn shared_identities(
    declared: &[&TypeEntry],
    used: &BTreeSet<&String>,
    problems: &mut Vec<String>,
) {
    let mut types: BTreeMap<(&str, &str), Vec<&TypeEntry>> = BTreeMap::new();
    for &entry in declared {
        let identity = (entry.module, entry.published);
        types.entry(identity).or_default().push(entry);
    }
    for ((module, published), entries) in types {
        if entries.len() > 1 && used.iter().any(|id| entries[0].stands_for(id)) {
            let mut names: Vec<String> = entries
                .iter()
                .map(|entry| format!("{module}::{}", entry.name))
                .collect();
            names.sort_unstable();
            names.dedup();
            problems.push(if names.len() < entries.len() {
                format!(
                    "two types published as `{published}` are both defined in the module \
                     `{module}` (for example inside different functions), so OpenAPI cannot tell \
                     them apart: give one of them another published name with \
                     #[serde(rename = \"..\")]"
                )
            } else {
                format!(
                    "`{}` are both published as `{published}`, so OpenAPI would describe one with \
                     the shape of the other: give one another name with #[serde(rename = \"..\")]",
                    names.join("` and `")
                )
            });
        }
    }
}

// The types that a request reads and a response would write differently.
fn differing<'a>(
    inputs: &'a Schemas,
    outputs: &'a Schemas,
    requests: &'a Schemas,
) -> BTreeSet<&'a str> {
    let both: Vec<(&str, &Value, &Value)> = outputs
        .iter()
        .filter_map(|(id, written)| {
            let read = inputs.get(id).or_else(|| requests.get(id))?;
            Some((id.as_str(), read, written))
        })
        .collect();
    let unmarked = |schema: &Value| {
        let mut schema = schema.clone();
        rewrite(&mut schema, &|mark| {
            mark.get(INPUT.len()..).map(str::to_owned)
        });
        schema
    };
    let mut differing: BTreeSet<&str> = both
        .iter()
        .filter(|(_, read, written)| unmarked(read) != unmarked(written))
        .map(|(id, ..)| *id)
        .collect();
    // And those that hold one of them.
    loop {
        let holds = |schema: &Value| {
            let mut found = Vec::new();
            marks(schema, &mut found);
            found
                .iter()
                .any(|mark| differing.contains(&mark[INPUT.len()..]))
        };
        let more: Vec<&str> = both
            .iter()
            .filter(|(id, read, _)| !differing.contains(id) && holds(read))
            .map(|(id, ..)| *id)
            .collect();
        if more.is_empty() {
            return differing;
        }
        differing.extend(more);
    }
}

// What can start a type argument with nothing before it: a path into the crate of the type or
// of one it holds at any depth, or one that schemars gives itself. Told by the type alone.
fn starts(id: &str, schemas: [&Schemas; 3]) -> BTreeSet<String> {
    let mut held = BTreeSet::new();
    let mut pending = vec![id.to_owned()];
    while let Some(id) = pending.pop() {
        let mut referred = Vec::new();
        for schema in schemas.iter().filter_map(|all| all.get(&id)) {
            marks(schema, &mut referred);
        }
        if held.insert(id) {
            pending.extend(referred.iter().map(|mark| mark[INPUT.len()..].to_owned()));
        }
    }
    held.iter()
        .filter_map(|id| id.split_once("::"))
        .map(|(first, _)| format!("{first}::"))
        .chain(FOREIGN.map(str::to_owned))
        .collect()
}

// A type is called by its name and type arguments alone, so that no other type ever moves
// its name. Two types that would get the same one are a startup problem.
fn names<'a>(
    wanted: &BTreeSet<Key<'a>>,
    starts: impl Fn(&str) -> BTreeSet<String>,
    declared: &[&TypeEntry],
    problems: &mut Vec<String>,
) -> BTreeMap<Key<'a>, String> {
    let names: BTreeMap<Key, String> = wanted
        .iter()
        .map(|&(id, suffix)| ((id, suffix), name(id, &starts(id)) + suffix))
        .collect();
    let mut holders: BTreeMap<&str, Vec<Key>> = BTreeMap::new();
    for (&key, name) in &names {
        holders.entry(name).or_default().push(key);
    }
    for (name, keys) in holders.iter().filter(|(_, keys)| keys.len() > 1) {
        let mut paths: Vec<String> = keys.iter().map(|&(id, _)| path(id, declared)).collect();
        paths.sort_unstable();
        let suffixed = if keys.iter().any(|(_, suffix)| !suffix.is_empty()) {
            " (a type that is read differently from how it is written is also listed with \
             `Input` or `Output` after its name)"
        } else {
            ""
        };
        problems.push(format!(
            "`{}` would be listed under the one name `{name}` in the OpenAPI document{suffixed}: \
             give one of them another published name with #[serde(rename = \"..\")]",
            paths.join("` and `")
        ));
    }
    names
}

// The Rust path of a type, which its identity no longer tells once it is renamed.
fn path(id: &str, declared: &[&TypeEntry]) -> String {
    let mut entries = declared.iter().filter(|entry| entry.stands_for(id));
    match (entries.next(), entries.next()) {
        (Some(entry), None) => {
            let arguments = id.find('<').map_or("", |at| &id[at..]);
            format!("{}::{}{arguments}", entry.module, entry.name)
        }
        _ => id.to_owned(),
    }
}

// `app::Page<app::Order>` is `PageOrder`.
fn name(id: &str, starts: &BTreeSet<String>) -> String {
    // schemars writes some paths as `std :: num :: ..`, and runs type arguments together:
    // `app::Pair<uint32app::Order>`.
    let id = id.replace(" :: ", "::");
    let mut spaced = String::new();
    let mut skip = 0;
    for (at, c) in id.char_indices() {
        // The longest that starts here, and none inside it: `hworks::` also ends
        // `acme_hworks::`.
        let starting = starts
            .iter()
            .filter(|start| id[at..].starts_with(start.as_str()));
        if at >= skip
            && let Some(length) = starting.map(String::len).max()
        {
            skip = at + length;
            if spaced.ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '>') {
                spaced.push(' ');
            }
        }
        spaced.push(c);
    }
    let generic = id.contains(['<', '[']);
    let parts: Vec<&str> = if generic {
        spaced = spaced.replace('[', " List ");
        spaced
            .split(['<', '>', ',', ' ', '(', ')', ']', ';'])
            .filter(|part| !part.is_empty())
            .collect()
    } else {
        vec![id.as_str()]
    };
    let last = |part: &&str| {
        let last = part.rsplit("::").next().unwrap_or(part);
        let mut letters = last.chars();
        match letters.next() {
            Some(first) if generic => first.to_uppercase().chain(letters).collect(),
            _ => last.to_owned(),
        }
    };
    sanitize(&parts.iter().map(last).collect::<String>())
}

// OpenAPI allows only these characters in a component's name.
pub(super) fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn target(reference: &str) -> Option<String> {
    let name = reference.strip_prefix("#/components/schemas/")?;
    let name = percent_decode_str(name).decode_utf8().ok()?;
    Some(name.replace("~1", "/").replace("~0", "~"))
}

// Replaces the strings under `$ref` and `x-hworks-request`.
fn rewrite(value: &mut Value, with: &impl Fn(&str) -> Option<String>) {
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                match value {
                    Value::String(text) if key == "$ref" || key == "x-hworks-request" => {
                        if let Some(replacement) = with(text) {
                            *text = replacement;
                        }
                    }
                    _ => rewrite(value, with),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| rewrite(item, with)),
        _ => {}
    }
}

fn marks(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                match value {
                    Value::String(text) if key == "$ref" || key == "x-hworks-request" => {
                        if text.starts_with('\u{1}') {
                            found.push(text.clone());
                        }
                    }
                    _ => marks(value, found),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|item| marks(item, found)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use crate::App;

    #[test]
    fn a_schemars_that_hides_type_identities_is_a_startup_problem() {
        let app = || App::new().without_discovery().openapi("t", "1");
        assert_eq!(app().assemble().problems(), Vec::<String>::new());
        super::UNREADABLE.set(true);
        assert_eq!(
            app().assemble().problems(),
            [
                "App::openapi cannot tell types apart with this version of schemars: use schemars 1.2"
            ]
        );
    }

    // The identities were read from these releases of schemars and no others.
    #[test]
    fn schemars_is_held_to_the_releases_that_were_tested() {
        let workspace = concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.toml");
        let manifest = std::fs::read_to_string(workspace).unwrap();
        assert!(manifest.contains(r#"schemars = { version = ">=1.1, <1.3","#));
    }
}
