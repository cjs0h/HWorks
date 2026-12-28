use std::error::Error;

use serde_json::Value;

const HEADINGS: [&str; 6] = ["METHOD", "PATH", "ENDPOINT", "ACCESS", "VERSION", "ON"];

// The list the application wrote, as a table sorted by path and then method.
pub fn table(json: &str) -> Result<String, Box<dyn Error>> {
    let endpoints: Vec<Value> = serde_json::from_str(json)
        .map_err(|error| format!("the application's list is not readable: {error}"))?;
    let mut rows = endpoints.iter().map(row).collect::<Result<Vec<_>, _>>()?;
    rows.sort_by(|a, b| (&a[1], &a[0]).cmp(&(&b[1], &b[0])));
    rows.insert(0, HEADINGS.map(str::to_owned));

    let mut widths = [0; HEADINGS.len()];
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut table = String::new();
    for row in &rows {
        let cells = row.iter().zip(widths);
        let line: String = cells
            .map(|(cell, width)| format!("{cell:width$}  "))
            .collect();
        table.push_str(line.trim_end());
        table.push('\n');
    }
    Ok(table)
}

fn row(endpoint: &Value) -> Result<[String; HEADINGS.len()], String> {
    let text = |name: &str| {
        let value = endpoint[name].as_str();
        value
            .map(printable)
            .ok_or_else(|| format!("the application's list has an entry without `{name}`"))
    };
    Ok([
        text("method")?,
        text("path")?,
        text("endpoint")?,
        printable(&access(&endpoint["access"])),
        version(endpoint),
        switched_on(endpoint),
    ])
}

fn access(access: &Value) -> String {
    if access["anonymous"] == true {
        return "anonymous".to_owned();
    }
    let mut rules = Vec::new();
    // Missing from the list of an application on an older hworks.
    if let Some(ways) = access["sign_in_by"].as_array() {
        let ways: Vec<&str> = ways.iter().filter_map(Value::as_str).collect();
        rules.push(format!("signed in by {}", ways.join(" or ")));
    }
    for kind in ["roles", "permissions"] {
        for any_of in access[kind].as_array().into_iter().flatten() {
            let names = any_of.as_array().into_iter().flatten();
            let names: Vec<&str> = names.filter_map(Value::as_str).collect();
            rules.push(format!("{kind}: {}", names.join(", ")));
        }
    }
    if access["policy"] == true {
        rules.push("policy".to_owned());
    }
    if rules.is_empty() {
        "signed in".to_owned()
    } else {
        rules.join("; ")
    }
}

fn version(endpoint: &Value) -> String {
    let version = match endpoint["version"].as_u64() {
        Some(version) => version.to_string(),
        None => "-".to_owned(),
    };
    match endpoint["deprecated_at"].as_u64() {
        Some(at) => format!("{version}, deprecated at {at}"),
        None => version,
    }
}

fn switched_on(endpoint: &Value) -> String {
    let on = |name: &str| endpoint[name] == true;
    let switches = [
        ("cache", "cache"),
        ("output_cache", "output cache"),
        ("throttle", "throttle"),
        ("idempotent", "idempotent"),
    ];
    let mut all: Vec<String> = switches
        .into_iter()
        .filter(|(name, _)| on(name))
        .map(|(_, shown)| shown.to_owned())
        .collect();
    if let Some(bytes) = endpoint["max_body"].as_u64() {
        all.push(format!("max body {bytes}"));
    }
    if on("upload") {
        all.push("upload".to_owned());
    } else if on("form") {
        all.push("form".to_owned());
    }
    // Missing from the list of an application on an older hworks.
    if let Some(types) = endpoint["accepts"].as_array() {
        let types: Vec<&str> = types.iter().filter_map(Value::as_str).collect();
        all.push(printable(&format!("raw body {}", types.join(" "))));
    }
    if on("event_stream") {
        all.push("events".to_owned());
    }
    if all.is_empty() {
        "-".to_owned()
    } else {
        all.join(", ")
    }
}

// Paths and names come from the application, and a control character could drive the terminal.
fn printable(text: &str) -> String {
    let mut printable = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() {
            printable.extend(c.escape_default());
        } else {
            printable.push(c);
        }
    }
    printable
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::table;

    fn entry(method: &str, path: &str, endpoint: &str, changes: Value) -> Value {
        let mut entry = json!({
            "method": method,
            "path": path,
            "endpoint": endpoint,
            "access": {"anonymous": false, "roles": [], "permissions": [], "policy": false},
            "version": null,
            "deprecated_at": null,
            "cache": false,
            "output_cache": false,
            "throttle": false,
            "idempotent": false,
            "max_body": null,
            "form": false,
            "upload": false,
            "accepts": null,
            "event_stream": false,
        });
        for (name, value) in changes.as_object().unwrap() {
            entry[name] = value.clone();
        }
        entry
    }

    #[test]
    fn the_table_is_aligned_and_sorted_by_path_and_then_method() {
        let list = json!([
            entry(
                "PUT",
                "/b",
                "Replace",
                json!({
                    "access": {
                        "anonymous": false,
                        "roles": [["admin", "owner"], ["staff"]],
                        "permissions": [["write"]],
                        "policy": true,
                    },
                    "version": 2,
                    "deprecated_at": 3,
                    "idempotent": true,
                    "max_body": 100,
                    "form": true,
                    "upload": true,
                })
            ),
            entry(
                "GET",
                "/b",
                "Read",
                json!({
                    "version": 1,
                    "cache": true,
                    "output_cache": true,
                    "throttle": true,
                    "event_stream": true,
                })
            ),
            entry(
                "POST",
                "/a",
                "Note",
                json!({"access": {"anonymous": true}, "form": true})
            ),
            entry(
                "DELETE",
                "/c",
                "Remove",
                json!({
                    "access": {
                        "anonymous": false,
                        "roles": [["admin"]],
                        "sign_in_by": ["ApiKeys", "Jwt"],
                    },
                })
            ),
            entry(
                "PUT",
                "/c",
                "Logo",
                json!({"max_body": 9, "accepts": ["image/png", "image/\u{1b}*"]})
            ),
        ]);
        let expected = "\
METHOD  PATH  ENDPOINT  ACCESS                                                         VERSION             ON
POST    /a    Note      anonymous                                                      -                   form
GET     /b    Read      signed in                                                      1                   cache, output cache, throttle, events
PUT     /b    Replace   roles: admin, owner; roles: staff; permissions: write; policy  2, deprecated at 3  idempotent, max body 100, upload
DELETE  /c    Remove    signed in by ApiKeys or Jwt; roles: admin                      -                   -
PUT     /c    Logo      signed in                                                      -                   max body 9, raw body image/png image/\\u{1b}*
";
        assert_eq!(table(&list.to_string()).unwrap(), expected);
    }

    #[test]
    fn control_characters_never_reach_the_terminal() {
        let list = json!([entry(
            "GET",
            "/a\u{1b}[2J\nb",
            "Na\u{9b}me",
            json!({"access": {"anonymous": false, "roles": [["r\rx"]]}})
        )]);
        let table = table(&list.to_string()).unwrap();
        assert!(
            !table.chars().any(|c| c.is_control() && c != '\n'),
            "{table:?}"
        );
        assert_eq!(table.lines().count(), 2, "{table:?}");
        assert!(table.contains("/a\\u{1b}[2J\\nb"), "{table:?}");
        assert!(table.contains("Na\\u{9b}me"), "{table:?}");
        assert!(table.contains("roles: r\\rx"), "{table:?}");
    }

    #[test]
    fn a_list_it_cannot_read_is_an_error() {
        for (list, why) in [("no", "not readable"), ("[{}]", "without `method`")] {
            let error = table(list).unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
        }
    }
}
