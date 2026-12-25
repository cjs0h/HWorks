//! Names that come from the command line, and the forms generated code needs of them.

/// What `syn` takes for an identifier, without the word edition 2024 added.
pub(super) fn is_identifier(text: &str) -> bool {
    text.is_ascii() && text != "gen" && syn::parse_str::<syn::Ident>(text).is_ok()
}

/// Snake case as the compiler wants it: no `__` and no `_` at the end.
pub(super) fn is_snake_case(text: &str) -> bool {
    !text.contains("__")
        && !text.ends_with('_')
        && text.starts_with(|c: char| c.is_ascii_lowercase())
        && text
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && is_identifier(text)
}

/// Modules that would hide a crate or a module the generated code names.
pub(super) const HIDING: &[&str] = &["alloc", "core", "hworks", "std", "tokio"];

// Type names the generated files use themselves.
const TAKEN_TYPES: &[&str] = &[
    "App",
    "Box",
    "Config",
    "CookieAuth",
    "Db",
    "Endpoint",
    "Err",
    "Jwt",
    "None",
    "Ok",
    "Option",
    "Principal",
    "Result",
    "Self",
    "Set",
    "Some",
    "String",
    "TestApp",
    "Vec",
];

/// The `<Name>` of a `make` command: a type and the module that holds it.
pub(super) struct Name {
    pub pascal: String,
    pub snake: String,
}

/// Takes `BlogPost` or `blog_post`, and refuses what cannot be both a type and a module.
pub(super) fn name(text: &str) -> Result<Name, String> {
    let written = text.len() <= 64
        && text.starts_with(|c: char| c.is_ascii_alphabetic())
        && (text.chars().all(|c| c.is_ascii_alphanumeric()) || is_snake_case(text));
    let snake = snake(text);
    let pascal = pascal(&snake);
    let free = is_snake_case(&snake)
        && is_identifier(&pascal)
        && !HIDING.contains(&snake.as_str())
        && !["sea_orm", "tests"].contains(&snake.as_str())
        && !TAKEN_TYPES.contains(&pascal.as_str());
    if written && free {
        Ok(Name { pascal, snake })
    } else {
        Err(format!(
            "{text:?} cannot be used as a name: give an identifier in PascalCase or snake_case, \
             at most 64 characters, that is not a keyword or a name the generated code uses"
        ))
    }
}

pub(super) fn pascal(word: &str) -> String {
    word.split('_')
        .flat_map(|part| {
            let mut letters = part.chars();
            let first = letters.next().map(|c| c.to_ascii_uppercase());
            first.into_iter().chain(letters)
        })
        .collect()
}

/// `HTTPServer`, `httpServer` and `http_server` all give `http_server`.
pub(super) fn snake(word: &str) -> String {
    let letters: Vec<char> = word.chars().collect();
    let mut out = String::new();
    for (number, &letter) in letters.iter().enumerate() {
        if letter.is_ascii_uppercase() && number > 0 {
            let before = letters[number - 1];
            let starts = before.is_ascii_lowercase()
                || before.is_ascii_digit()
                || (before.is_ascii_uppercase()
                    && letters
                        .get(number + 1)
                        .is_some_and(char::is_ascii_lowercase));
            if starts {
                out.push('_');
            }
        }
        out.push(letter.to_ascii_lowercase());
    }
    out
}

/// The form of a snake_case word in a route.
pub(super) fn kebab(word: &str) -> String {
    word.replace('_', "-")
}

// The last part of a snake_case word, where the number is.
const IRREGULAR: &[(&str, &str)] = &[("child", "children"), ("person", "people")];

fn irregular(word: &str, plural: bool) -> Option<String> {
    let (head, last) = word.split_at(word.rfind('_').map_or(0, |at| at + 1));
    IRREGULAR.iter().find_map(|&(one, many)| {
        let (from, to) = if plural { (one, many) } else { (many, one) };
        (last == from).then(|| format!("{head}{to}"))
    })
}

pub(super) fn singular(word: &str) -> String {
    if let Some(one) = irregular(word, false) {
        return one;
    }
    if let Some(stem) = word.strip_suffix("ies") {
        return format!("{stem}y");
    }
    for ending in ["sses", "xes", "ches", "shes", "atuses"] {
        if word.ends_with(ending) {
            return word[..word.len() - 2].to_owned();
        }
    }
    match word.strip_suffix('s') {
        Some(stem) if !["s", "u", "i"].iter().any(|end| stem.ends_with(end)) => stem.to_owned(),
        _ => word.to_owned(),
    }
}

fn add_ending(word: &str) -> String {
    if let Some(one) = irregular(word, true) {
        return one;
    }
    let consonant_y = word
        .strip_suffix('y')
        .filter(|stem| !stem.ends_with(['a', 'e', 'i', 'o', 'u']));
    if let Some(stem) = consonant_y {
        format!("{stem}ies")
    } else if ["s", "x", "z", "ch", "sh"]
        .iter()
        .any(|end| word.ends_with(end))
    {
        format!("{word}es")
    } else {
        format!("{word}s")
    }
}

/// The plural of a snake_case word. One that is a plural already stays.
pub(super) fn plural(word: &str) -> String {
    let one = singular(word);
    if one != word && add_ending(&one) == word {
        word.to_owned()
    } else {
        add_ending(word)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_gives_a_type_and_a_module() {
        for (given, pascal, snake) in [
            ("Post", "Post", "post"),
            ("BlogPost", "BlogPost", "blog_post"),
            ("blog_post", "BlogPost", "blog_post"),
            ("sendWelcomeEmail", "SendWelcomeEmail", "send_welcome_email"),
            ("HTTPServer", "HttpServer", "http_server"),
            ("Oauth2Client", "Oauth2Client", "oauth2_client"),
        ] {
            let name = name(given).unwrap();
            assert_eq!((name.pascal.as_str(), name.snake.as_str()), (pascal, snake));
        }
    }

    #[test]
    fn a_name_that_cannot_be_used_is_refused() {
        let long = "a".repeat(65);
        for given in [
            "",
            "1Post",
            "_post",
            "post_",
            "blog__post",
            "blog-post",
            "Blog_Post",
            "a b",
            "a/b",
            "a::b",
            "..",
            "Pöst",
            "type",
            "Type",
            "Self",
            "gen",
            "std",
            "Hworks",
            "tests",
            "sea_orm",
            "Result",
            "String",
            long.as_str(),
        ] {
            assert!(name(given).is_err(), "{given:?} was accepted");
        }
    }

    #[test]
    fn words_have_a_number() {
        for (one, many) in [
            ("post", "posts"),
            ("category", "categories"),
            ("day", "days"),
            ("box", "boxes"),
            ("address", "addresses"),
            ("status", "statuses"),
            ("batch", "batches"),
            ("order_line", "order_lines"),
            ("person", "people"),
            ("sales_person", "sales_people"),
        ] {
            assert_eq!(plural(one), many);
            assert_eq!(plural(many), many);
            assert_eq!(singular(many), one);
        }
        assert_eq!(kebab("order_lines"), "order-lines");
    }
}
