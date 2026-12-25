use schemars::Schema;
use schemars::transform::Transform;
use serde_json::{Value, json};

// What a rule asks of a list, a map or a text that schemars does not write.
#[derive(Clone)]
pub enum Keyword {
    MinEntries(u64),
    MaxEntries(u64),
    Holds(String),
    Lacks(String),
    // The schemes of a `url` rule, besides `http` and `https`.
    Schemes(&'static [&'static str]),
}

impl Transform for Keyword {
    fn transform(&mut self, schema: &mut Schema) {
        let Some(object) = schema.as_object_mut() else {
            return;
        };
        let is = |kind: &str| match object.get("type") {
            Some(Value::String(name)) => name == kind,
            Some(Value::Array(names)) => names.iter().any(|name| name == kind),
            _ => false,
        };
        let (map, text) = (is("object"), is("string"));
        let (key, value) = match self {
            // Under `allOf`, beside the pattern of another rule. It asks nothing of a `null`.
            Keyword::Schemes(named) => ("allOf", json!({ "pattern": scheme_pattern(named) })),
            Keyword::MinEntries(count) if map => ("minProperties", json!(count)),
            Keyword::MaxEntries(count) if map => ("maxProperties", json!(count)),
            Keyword::Holds(name) if map => ("required", json!(name)),
            // Under `allOf`, so that two such rules do not replace each other.
            Keyword::Lacks(name) if map => (
                "allOf",
                json!({"not": {"type": "object", "required": [name]}}),
            ),
            Keyword::Lacks(part) if text => (
                "allOf",
                json!({"not": {"type": "string", "pattern": literal(part)}}),
            ),
            _ => return,
        };
        if key == "required" || key == "allOf" {
            if let Value::Array(all) = object.entry(key).or_insert_with(|| json!([])) {
                all.push(value);
            }
        } else {
            object.insert(key.to_owned(), value);
        }
    }
}

// Text as a pattern that matches it, in the dialect JSON Schema uses.
fn literal(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if "^$\\.*+?()[]{}|/".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn scheme_pattern(named: &[&str]) -> String {
    let any_case = |scheme: &&str| -> String {
        scheme
            .chars()
            .map(|c| {
                if c.is_ascii_alphabetic() {
                    format!("[{}{}]", c.to_ascii_uppercase(), c.to_ascii_lowercase())
                } else {
                    literal(&c.to_string())
                }
            })
            .collect()
    };
    let schemes: Vec<String> = ["http", "https"]
        .iter()
        .chain(named)
        .map(any_case)
        .collect();
    format!("^(?:{}):", schemes.join("|"))
}
