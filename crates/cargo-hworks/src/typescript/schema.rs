use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use serde_json::{Map, Value};

use super::names::{Names, PROTOTYPE_MEMBERS, RESERVED_TYPES, literal, pascal, property};

const PREFIX: &str = "#/components/schemas/";
const MAX_NESTING: usize = 64;
// TypeScript resolves aliases, unions and intersections recursively and overflows on long chains.
const MAX_CHAIN: usize = 100;
const INEXPRESSIBLE: &[&str] = &[
    "not",
    "if",
    "$dynamicRef",
    "$recursiveRef",
    "dependentSchemas",
    "contains",
    "unevaluatedItems",
    "unevaluatedProperties",
];

#[derive(Clone)]
pub enum Ts {
    Atom(String),
    Union(Vec<Ts>),
    Intersection(Vec<Ts>),
}

impl Ts {
    pub fn atom(text: impl Into<String>) -> Self {
        Self::Atom(text.into())
    }

    pub fn unknown() -> Self {
        Self::atom("unknown")
    }

    pub fn is(&self, name: &str) -> bool {
        matches!(self, Self::Atom(text) if text == name)
    }

    pub fn union(parts: Vec<Ts>) -> Self {
        let mut flat = Vec::new();
        for part in parts {
            match part {
                Self::Union(inner) => flat.extend(inner),
                other => flat.push(other),
            }
        }
        if flat.iter().any(|part| part.is("unknown")) {
            return Self::unknown();
        }
        flat.retain(|part| !part.is("never"));
        dedupe(&mut flat);
        match flat.len() {
            0 => Self::atom("never"),
            1 => flat.remove(0),
            _ => Self::Union(flat),
        }
    }

    pub fn intersection(parts: Vec<Ts>) -> Self {
        let mut flat = Vec::new();
        for part in parts {
            match part {
                Self::Intersection(inner) => flat.extend(inner),
                other => flat.push(other),
            }
        }
        if flat.iter().any(|part| part.is("never")) {
            return Self::atom("never");
        }
        flat.retain(|part| !part.is("unknown"));
        dedupe(&mut flat);
        match flat.len() {
            0 => Self::unknown(),
            1 => flat.remove(0),
            _ => Self::Intersection(flat),
        }
    }

    fn grouped(&self) -> String {
        match self {
            Self::Atom(text) => text.clone(),
            _ => format!("({self})"),
        }
    }
}

fn dedupe(parts: &mut Vec<Ts>) {
    let mut seen = HashSet::new();
    parts.retain(|part| seen.insert(part.to_string()));
}

impl fmt::Display for Ts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (parts, separator): (Vec<String>, &str) = match self {
            Self::Atom(text) => return f.write_str(text),
            Self::Union(parts) => (parts.iter().map(ToString::to_string).collect(), " | "),
            Self::Intersection(parts) => (parts.iter().map(Ts::grouped).collect(), " & "),
        };
        f.write_str(&parts.join(separator))
    }
}

#[derive(Clone)]
pub struct Field {
    pub name: String,
    pub required: bool,
    pub ty: Ts,
}

impl Field {
    pub fn member(&self) -> String {
        let optional = if self.required { "" } else { "?" };
        let name = property(&self.name);
        if !self.required && PROTOTYPE_MEMBERS.contains(&self.name.as_str()) {
            let inherited = Ts::atom(format!("Object[{}]", literal(&self.name)));
            let ty = Ts::Union(vec![self.ty.clone(), inherited]);
            return format!("{name}{optional}: {ty}");
        }
        format!("{name}{optional}: {}", self.ty)
    }
}

pub struct Object {
    pub fields: Vec<Field>,
    index: Option<Ts>,
}

impl Object {
    pub fn members(&self) -> Vec<String> {
        let mut members: Vec<String> = self.fields.iter().map(Field::member).collect();
        if let Some(index) = &self.index {
            members.push(format!("[key: string]: {index}"));
        }
        members
    }

    pub fn inline(&self) -> Ts {
        Ts::atom(format!("{{ {} }}", self.members().join("; ")))
    }
}

pub fn interface(name: &str, members: &[String]) -> String {
    let mut out = format!("export interface {name} {{\n");
    for member in members {
        out.push_str(&format!("  {member};\n"));
    }
    out.push_str("}\n");
    out
}

pub fn ref_key(reference: &str) -> Option<String> {
    let rest = reference.strip_prefix(PREFIX)?;
    if rest.contains('/') {
        return None;
    }
    let mut bytes = Vec::with_capacity(rest.len());
    let mut input = rest.bytes();
    while let Some(byte) = input.next() {
        if byte != b'%' {
            bytes.push(byte);
            continue;
        }
        let high = char::from(input.next()?).to_digit(16)?;
        let low = char::from(input.next()?).to_digit(16)?;
        bytes.push(u8::try_from(high * 16 + low).ok()?);
    }
    let decoded = String::from_utf8(bytes).ok()?;
    Some(decoded.replace("~1", "/").replace("~0", "~"))
}

fn types_of(schema: &Map<String, Value>) -> Vec<&str> {
    let mut types: Vec<&str> = match schema.get("type") {
        Some(Value::String(one)) => vec![one],
        Some(Value::Array(many)) => many.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    let mut seen = HashSet::new();
    types.retain(|name| seen.insert(*name));
    types
}

fn list<'a>(schema: &'a Map<String, Value>, key: &str) -> &'a [Value] {
    schema
        .get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn has_any(schema: &Map<String, Value>, keys: &[&str]) -> bool {
    keys.iter().any(|key| schema.contains_key(*key))
}

fn only_constrains(schema: &Value) -> bool {
    schema.as_object().is_some_and(|object| {
        !has_any(
            object,
            &[
                "$ref",
                "type",
                "const",
                "enum",
                "format",
                "properties",
                "additionalProperties",
                "patternProperties",
                "required",
                "items",
                "prefixItems",
                "allOf",
                "oneOf",
                "anyOf",
            ],
        )
    })
}

pub fn is_plain_object(schema: &Map<String, Value>) -> bool {
    !has_any(
        schema,
        &["$ref", "allOf", "oneOf", "anyOf", "const", "enum"],
    ) && match types_of(schema).as_slice() {
        ["object"] => true,
        [] => has_any(
            schema,
            &["properties", "additionalProperties", "patternProperties"],
        ),
        _ => false,
    }
}

fn is_binary(schema: &Map<String, Value>) -> bool {
    let types = types_of(schema);
    schema.get("format") == Some(&Value::from("binary"))
        && (types.is_empty() || types.contains(&"string"))
}

// The components a schema refers to without going through a property or an item.
fn direct_refs(schema: &Value) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![schema];
    while let Some(schema) = pending.pop() {
        let Some(object) = schema.as_object() else {
            continue;
        };
        found.extend(object.get("$ref").and_then(Value::as_str).and_then(ref_key));
        for key in ["allOf", "oneOf", "anyOf"] {
            pending.extend(list(object, key));
        }
    }
    found
}

// Components that must be `unknown`: one in every direct cycle, and one in every chain too long.
fn cuts(components: &Map<String, Value>) -> HashMap<String, String> {
    let edges: HashMap<&str, Vec<String>> = components
        .iter()
        .map(|(key, schema)| {
            let mut targets = direct_refs(schema);
            targets.retain(|target| components.contains_key(target));
            (key.as_str(), targets)
        })
        .collect();
    let mut cut = HashMap::new();
    let mut heights: HashMap<&str, usize> = HashMap::new();
    let mut open = HashSet::new();
    for start in components.keys() {
        let mut stack = vec![start.as_str()];
        while let Some(&key) = stack.last() {
            if heights.contains_key(key) {
                stack.pop();
                continue;
            }
            let children = &edges[key];
            if open.insert(key) {
                stack.extend(
                    children
                        .iter()
                        .map(String::as_str)
                        .filter(|child| !heights.contains_key(child) && !open.contains(child)),
                );
                continue;
            }
            stack.pop();
            let tallest = children.iter().try_fold(0, |tallest, child| {
                heights
                    .get(child.as_str())
                    .map(|&height| height.max(tallest))
            });
            let height = match tallest {
                None => {
                    cut.insert(key.to_owned(), "refers to itself directly".to_owned());
                    0
                }
                Some(tallest) if tallest >= MAX_CHAIN => {
                    let reason = format!("is more than {MAX_CHAIN} references deep");
                    cut.insert(key.to_owned(), reason);
                    0
                }
                Some(tallest) => tallest + 1,
            };
            heights.insert(key, height);
        }
    }
    cut
}

// Where a multipart form carries files: nowhere, in the body's fields, or in this value.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Level {
    Plain,
    Body,
    Field,
}

impl Level {
    pub fn of_property(self) -> Self {
        match self {
            Self::Body => Self::Field,
            Self::Plain | Self::Field => Self::Plain,
        }
    }
}

pub struct Types<'a> {
    components: Option<&'a Map<String, Value>>,
    pub names: BTreeMap<String, String>,
    pub pool: Names,
    uploads: BTreeMap<(String, Level), String>,
    referenced: HashSet<(String, Level)>,
    pub pending: Vec<(String, Level)>,
    cut: HashMap<String, String>,
    depth: usize,
    pub warnings: Vec<String>,
}

impl<'a> Types<'a> {
    pub fn new(components: Option<&'a Map<String, Value>>) -> Self {
        Self {
            components,
            names: BTreeMap::new(),
            pool: Names::reserving(RESERVED_TYPES),
            uploads: BTreeMap::new(),
            referenced: HashSet::new(),
            pending: Vec::new(),
            cut: components.map(cuts).unwrap_or_default(),
            depth: 0,
            warnings: Vec::new(),
        }
    }

    pub fn warn(&mut self, message: String) {
        if !self.warnings.contains(&message) {
            self.warnings.push(message);
        }
    }

    fn component(&self, key: &str) -> Option<&'a Value> {
        self.components?.get(key)
    }

    // A component holding files is declared a second time, with File and Blob in their place.
    pub fn reference(&mut self, key: &str, level: Level) -> Ts {
        let holds = level != Level::Plain
            && self
                .component(key)
                .is_some_and(|schema| self.holds_file(schema, level));
        let entry = (key.to_owned(), if holds { level } else { Level::Plain });
        let name = if holds {
            let base = format!("{}Upload", self.names[key]);
            let pool = &mut self.pool;
            self.uploads
                .entry(entry.clone())
                .or_insert_with(|| pool.claim(&base))
                .clone()
        } else {
            self.names[key].clone()
        };
        if self.referenced.insert(entry.clone()) {
            self.pending.push(entry);
        }
        Ts::atom(name)
    }

    fn holds_file(&self, schema: &'a Value, level: Level) -> bool {
        let mut pending = vec![(schema, level)];
        let mut seen = HashSet::new();
        while let Some((schema, level)) = pending.pop() {
            let Some(object) = schema.as_object() else {
                continue;
            };
            if level == Level::Field && is_binary(object) {
                return true;
            }
            if let Some(key) = object.get("$ref").and_then(Value::as_str).and_then(ref_key)
                && let Some(target) = self.component(&key)
                && seen.insert((key, level))
            {
                pending.push((target, level));
            }
            for key in ["allOf", "oneOf", "anyOf"] {
                pending.extend(list(object, key).iter().map(|member| (member, level)));
            }
            if level == Level::Field {
                let items = object.get("items").into_iter();
                let items = items.chain(list(object, "prefixItems"));
                pending.extend(items.map(|item| (item, level)));
            } else {
                let named = ["properties", "patternProperties"]
                    .into_iter()
                    .filter_map(|key| object.get(key).and_then(Value::as_object))
                    .flat_map(Map::values);
                let values = named.chain(object.get("additionalProperties"));
                pending.extend(values.map(|value| (value, level.of_property())));
            }
        }
        false
    }

    pub fn resolve(&self, mut schema: &'a Value) -> &'a Value {
        let mut seen = HashSet::new();
        while let Some(object) = schema.as_object() {
            if has_any(object, &["type", "properties", "allOf", "oneOf", "anyOf"]) {
                break;
            }
            let target = object.get("$ref").and_then(Value::as_str).and_then(ref_key);
            let Some(next) = target
                .filter(|key| seen.insert(key.clone()))
                .and_then(|key| self.component(&key))
            else {
                break;
            };
            schema = next;
        }
        schema
    }

    // A plain binary string, which is written out in place rather than named.
    fn is_file(&self, schema: &'a Value) -> bool {
        self.resolve(schema).as_object().is_some_and(|object| {
            is_binary(object)
                && !has_any(
                    object,
                    &[
                        "$ref",
                        "allOf",
                        "oneOf",
                        "anyOf",
                        "const",
                        "enum",
                        "items",
                        "prefixItems",
                        "properties",
                        "patternProperties",
                        "additionalProperties",
                    ],
                )
        })
    }

    // Whether every value the schema allows is an object.
    pub fn is_object(&self, schema: &'a Value) -> bool {
        let mut pending = vec![schema];
        let mut seen = HashSet::new();
        while let Some(schema) = pending.pop() {
            let object = match schema {
                Value::Bool(true) => continue,
                Value::Object(object) => object,
                _ => return false,
            };
            let types = types_of(object);
            let other_type = types.iter().any(|name| *name != "object");
            let array = types.is_empty() && has_any(object, &["items", "prefixItems"]);
            let scalar = object.get("const").is_some_and(|value| !value.is_object())
                || list(object, "enum").iter().any(|value| !value.is_object());
            if other_type || array || scalar {
                return false;
            }
            if let Some(key) = object.get("$ref").and_then(Value::as_str).and_then(ref_key)
                && let Some(target) = self.component(&key)
                && seen.insert(key)
            {
                pending.push(target);
            }
            for key in ["allOf", "oneOf", "anyOf"] {
                pending.extend(list(object, key));
            }
        }
        true
    }

    pub fn render(&mut self, schema: &'a Value, at: &str, level: Level) -> Ts {
        if self.depth == MAX_NESTING {
            return self.give_up(at, "is nested too deeply");
        }
        self.depth += 1;
        let ty = self.convert(schema, at, level);
        self.depth -= 1;
        ty
    }

    fn convert(&mut self, schema: &'a Value, at: &str, level: Level) -> Ts {
        let object = match schema {
            Value::Bool(true) => return Ts::unknown(),
            Value::Bool(false) => return Ts::atom("never"),
            Value::Object(object) => object,
            _ => return self.give_up(at, "is not a schema"),
        };
        let mut parts = Vec::new();
        if let Some(reference) = object.get("$ref") {
            let key = reference
                .as_str()
                .and_then(ref_key)
                .filter(|key| self.component(key).is_some());
            parts.push(match key {
                Some(key) => match self.component(&key) {
                    Some(target) if level == Level::Field && self.is_file(target) => {
                        self.render(self.resolve(target), at, level)
                    }
                    _ => self.reference(&key, level),
                },
                None => self.give_up(at, "has a $ref that does not name a component schema"),
            });
        }
        let composed = has_any(object, &["$ref", "allOf", "oneOf", "anyOf"]);
        if let Some(value) = object.get("const") {
            parts.push(self.constant(value, at));
        } else if object.contains_key("enum") {
            let values = list(object, "enum")
                .iter()
                .map(|value| self.constant(value, at))
                .collect();
            parts.push(Ts::union(values));
        } else {
            let mut types = types_of(object);
            if types.is_empty() {
                if has_any(
                    object,
                    &[
                        "properties",
                        "additionalProperties",
                        "patternProperties",
                        "required",
                    ],
                ) {
                    types.push("object");
                } else if has_any(object, &["items", "prefixItems"]) {
                    types.push("array");
                } else if level == Level::Field && is_binary(object) {
                    types.push("string");
                }
            }
            let bare_object = types == ["object"]
                && !has_any(
                    object,
                    &[
                        "properties",
                        "additionalProperties",
                        "patternProperties",
                        "required",
                    ],
                );
            if !types.is_empty() && !(composed && bare_object) {
                let variants = types
                    .iter()
                    .map(|name| self.typed(name, object, at, level))
                    .collect();
                parts.push(Ts::union(variants));
            }
        }
        // Constraints say nothing about the type when something else gives it.
        let typed = !parts.is_empty() || list(object, "allOf").iter().any(|m| !only_constrains(m));
        for key in ["oneOf", "anyOf"] {
            if object.contains_key(key) && !(typed && list(object, key).iter().all(only_constrains))
            {
                let variants = list(object, key)
                    .iter()
                    .map(|variant| self.render(variant, at, level))
                    .collect();
                parts.push(Ts::union(variants));
            }
        }
        for member in list(object, "allOf") {
            if !(typed && only_constrains(member)) {
                parts.push(self.render(member, at, level));
            }
        }
        if parts.is_empty() && has_any(object, INEXPRESSIBLE) {
            return self.give_up(at, "uses keywords that TypeScript cannot express");
        }
        Ts::intersection(parts)
    }

    fn give_up(&mut self, at: &str, reason: &str) -> Ts {
        self.warn(format!("{at} {reason}; generated as unknown"));
        Ts::unknown()
    }

    fn constant(&mut self, value: &Value, at: &str) -> Ts {
        match value {
            Value::Null => Ts::atom("null"),
            Value::Bool(value) => Ts::atom(value.to_string()),
            Value::Number(value) => Ts::atom(value.to_string()),
            Value::String(value) => Ts::atom(literal(value)),
            _ => self.give_up(at, "has an object or array constant"),
        }
    }

    fn typed(&mut self, name: &str, schema: &'a Map<String, Value>, at: &str, level: Level) -> Ts {
        match name {
            "null" => Ts::atom("null"),
            "boolean" => Ts::atom("boolean"),
            "integer" | "number" => Ts::atom("number"),
            "string" if level == Level::Field && is_binary(schema) => {
                Ts::union(vec![Ts::atom("File"), Ts::atom("Blob")])
            }
            "string" => Ts::atom("string"),
            "array" => self.array(schema, at, level),
            "object" => self.object(schema, at, level).inline(),
            _ => self.give_up(at, "has an unknown type"),
        }
    }

    fn array(&mut self, schema: &'a Map<String, Value>, at: &str, level: Level) -> Ts {
        let at = format!("{at}[]");
        let items = schema.get("items");
        let prefix = list(schema, "prefixItems");
        if prefix.is_empty() {
            let item = items.map_or_else(Ts::unknown, |items| self.render(items, &at, level));
            return Ts::atom(format!("{}[]", item.grouped()));
        }
        let mut members: Vec<String> = prefix
            .iter()
            .map(|item| self.render(item, &at, level).to_string())
            .collect();
        if let Some(rest) = items.filter(|rest| **rest != Value::Bool(false)) {
            let rest = self.render(rest, &at, level);
            members.push(format!("...{}[]", rest.grouped()));
        }
        Ts::atom(format!("[{}]", members.join(", ")))
    }

    pub fn object(&mut self, schema: &'a Map<String, Value>, at: &str, level: Level) -> Object {
        let required: Vec<&str> = list(schema, "required")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let properties = schema.get("properties").and_then(Value::as_object);
        let mut fields = Vec::new();
        for (name, value) in properties.into_iter().flatten() {
            let at = format!("{at}.{}", property(name));
            let ty = self.render(value, &at, level.of_property());
            fields.push(Field {
                name: name.clone(),
                required: required.contains(&name.as_str()),
                ty,
            });
        }
        let declared = !fields.is_empty();
        for name in required {
            if !properties.is_some_and(|properties| properties.contains_key(name)) {
                fields.push(Field {
                    name: name.to_owned(),
                    required: true,
                    ty: Ts::unknown(),
                });
            }
        }

        let additional = schema.get("additionalProperties");
        let mut extra: Vec<&Value> = schema
            .get("patternProperties")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(Map::values)
            .collect();
        extra.extend(additional.filter(|value| **value != Value::Bool(false)));
        let index = if !extra.is_empty() {
            // Named properties need not match the extra ones, which TypeScript would require.
            Some(if !declared {
                let types = extra
                    .into_iter()
                    .map(|value| self.render(value, at, level.of_property()))
                    .collect();
                let types = Ts::union(types);
                // A key that a map must hold, as `contains` asks, takes what the others do.
                for field in &mut fields {
                    field.ty = types.clone();
                }
                types
            } else {
                let typed = extra.iter().any(|value| {
                    value.as_object().is_some_and(|object| {
                        has_any(
                            object,
                            &["$ref", "type", "const", "enum", "allOf", "oneOf", "anyOf"],
                        )
                    })
                });
                if typed {
                    self.warn(format!(
                        "{at} has typed additional properties beside named ones; they are generated as unknown"
                    ));
                }
                Ts::unknown()
            })
        } else if fields.is_empty() {
            Some(match additional {
                Some(_) => Ts::atom("never"),
                None => Ts::unknown(),
            })
        } else {
            None
        };
        Object { fields, index }
    }

    pub fn declare(&mut self, key: &str, level: Level) -> (String, String) {
        let name = if level == Level::Plain {
            let name = self.names[key].clone();
            if name != pascal(key) {
                self.warn(format!(
                    "schema {key:?} is named {name} because {} is taken",
                    pascal(key)
                ));
            }
            name
        } else {
            self.uploads[&(key.to_owned(), level)].clone()
        };
        let at = format!("schema {key:?}");
        let Some(schema) = self.component(key) else {
            return (name, String::new());
        };
        if let Some(reason) = self.cut.get(key).cloned() {
            let ty = self.give_up(&at, &reason);
            let code = format!("export type {name} = {ty};\n");
            return (name, code);
        }
        let code = match schema.as_object() {
            Some(object) if is_plain_object(object) => {
                let members = self.object(object, &at, level).members();
                interface(&name, &members)
            }
            _ => {
                let ty = self.render(schema, &at, level);
                format!("export type {name} = {ty};\n")
            }
        };
        (name, code)
    }

    // The schemas of each property a body may carry, and whether it can carry no others.
    pub fn body_properties(&self, schema: &'a Value) -> (BTreeMap<&'a str, Vec<&'a Value>>, bool) {
        let mut names: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
        let mut closed = true;
        let mut pending = vec![schema];
        let mut seen = HashSet::new();
        while let Some(schema) = pending.pop() {
            let Some(object) = schema.as_object() else {
                closed = false;
                continue;
            };
            let additional = object.get("additionalProperties");
            if object.contains_key("patternProperties")
                || additional.is_some_and(|value| *value != Value::Bool(false))
            {
                closed = false;
            }
            let mut described = false;
            if let Some(properties) = object.get("properties").and_then(Value::as_object) {
                for (name, property) in properties {
                    names.entry(name).or_default().push(property);
                }
                described = true;
            }
            if let Some(reference) = object.get("$ref") {
                let key = reference.as_str().and_then(ref_key);
                match key.and_then(|key| Some((self.component(&key)?, key))) {
                    Some((target, key)) => {
                        if seen.insert(key) {
                            pending.push(target);
                        }
                    }
                    None => closed = false,
                }
                described = true;
            }
            for key in ["allOf", "oneOf", "anyOf"] {
                if object.contains_key(key) {
                    pending.extend(list(object, key));
                    described = true;
                }
            }
            let scalar = object.contains_key("const")
                || object.contains_key("enum")
                || matches!(types_of(object).as_slice(), [one] if *one != "object");
            if !described && additional != Some(&Value::Bool(false)) && !scalar {
                closed = false;
            }
        }
        (names, closed)
    }
}
