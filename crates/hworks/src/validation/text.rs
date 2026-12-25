use std::net::Ipv6Addr;

use validator::ValidationError;

// The longest name DNS holds.
pub(super) const MAX_HOST_BYTES: usize = 253;

// Every character is one that RFC 3986 lets a URI hold, and `%` only begins an escape.
fn is_uri(text: &str) -> bool {
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        let allowed = if byte == b'%' {
            (0..2).all(|_| bytes.next().is_some_and(|b| b.is_ascii_hexdigit()))
        } else {
            byte.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&'()*+,;=".contains(&byte)
        };
        if !allowed {
            return false;
        }
    }
    true
}

// The host of a URL that a rule accepts, empty where its scheme has none; `None` if the rule
// refuses it. A URL goes into links, redirects and requests the server makes, and what two
// parsers read differently passes one address off as another. So only one reading is let
// through, and it is a web address unless the rule names other schemes.
pub(super) fn link_host<'a>(url: &'a str, schemes: &[&str]) -> Option<&'a str> {
    let (scheme, rest) = url.split_once(':').filter(|_| is_uri(url))?;
    let among = |list: &[&str]| list.iter().any(|name| scheme.eq_ignore_ascii_case(name));
    if !among(&["http", "https"]) && !among(schemes) {
        return None;
    }
    let (authority, tail) = match rest.strip_prefix("//") {
        Some(rest) => rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len())),
        None => ("", rest),
    };
    // What stands before an `@` reads as the host: `https://bank.com@evil.com`.
    if authority.contains('@') {
        return None;
    }
    let (host, port) = match authority.strip_prefix('[') {
        Some(address) => {
            let (host, port) = address.split_once(']')?;
            host.parse::<Ipv6Addr>().ok()?;
            (host, port)
        }
        None => {
            let (host, port) = authority.split_at(authority.find(':').unwrap_or(authority.len()));
            // A stray bracket, or an escape that would spell another host.
            if host.contains(['[', ']', '%']) {
                return None;
            }
            (host, port)
        }
    };
    let port = port.is_empty()
        || port
            .strip_prefix(':')
            .is_some_and(|number| number.bytes().all(|b| b.is_ascii_digit()));
    // A query and a fragment hold brackets, as in `?ids[]=1`; a path does not.
    let path = tail.split(['?', '#']).next().unwrap_or_default();
    // A parser finds a host in `https:name` too, where the URL names none.
    let missing = host.is_empty() && among(&["http", "https", "ws", "wss", "ftp"]);
    (port && !path.contains(['[', ']']) && !missing).then_some(host)
}

// The longest address mail carries, and the longest part of one before its `@`.
const MAX_EMAIL_BYTES: usize = 254;
const MAX_LOCAL_BYTES: usize = 64;

// A valid e-mail address as the HTML standard defines it for `<input type="email">`, and no
// longer than mail carries: ASCII, a local part of the characters listed, and a domain of
// dot-separated labels. An address literal, a quoted part and a comment are not in it. Nor, as
// `format: email` has it, is a dot at an end of the local part or beside another. A mail library
// reads `=?` as the start of an encoded word, which can spell another address.
pub(super) fn is_email(text: &str) -> bool {
    if text.len() > MAX_EMAIL_BYTES || text.contains("=?") {
        return false;
    }
    let Some((local, domain)) = text.split_once('@') else {
        return false;
    };
    let listed = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+/=?^_`{|}~-".contains(&b);
    let label = |label: &str| {
        (1..=63).contains(&label.len())
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    };
    (1..=MAX_LOCAL_BYTES).contains(&local.len())
        && local
            .split('.')
            .all(|atom| !atom.is_empty() && atom.bytes().all(listed))
        && domain.split('.').all(label)
}

pub fn length_message(bound: &str, count: u64, items: bool) -> String {
    let unit = match (items, count) {
        (true, 1) => "item",
        (true, _) => "items",
        (false, 1) => "character",
        (false, _) => "characters",
    };
    if items {
        format!("must have {bound} {count} {unit}")
    } else {
        format!("must be {bound} {count} {unit} long")
    }
}

pub fn custom_message(error: ValidationError) -> String {
    error
        .message
        .map_or_else(|| "is invalid".to_owned(), |message| message.into_owned())
}
