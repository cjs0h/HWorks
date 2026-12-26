// What tells two requests apart, for idempotency and the output cache.

use aws_lc_rs::digest::{Context, SHA256};
use axum::extract::OriginalUri;
use axum::http::Uri;

use crate::auth::{Principal, RequestHead};
use crate::binding::{FieldInfo, FieldSource};

// Claims that change with each token and say nothing about the caller.
const PER_TOKEN: [&str; 4] = ["exp", "iat", "nbf", "jti"];

// A SHA-256.
pub(crate) type Digest = [u8; 32];

// Each part goes in behind its length, so that different lists cannot hash alike.
#[derive(Clone)]
pub(crate) struct Parts(Context);

impl Parts {
    pub(crate) fn new<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> Self {
        let mut all = Self(Context::new(&SHA256));
        for part in parts {
            all.add(part);
        }
        all
    }

    pub(crate) fn add(&mut self, part: &[u8]) {
        self.0.update(&(part.len() as u64).to_be_bytes());
        self.0.update(part);
    }

    pub(crate) fn finish(self) -> Digest {
        let mut digest = Digest::default();
        digest.copy_from_slice(self.0.finish().as_ref());
        digest
    }
}

pub(crate) fn digest<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> Digest {
    Parts::new(parts).finish()
}

// The URI the client sent and the one the request is bound from. A nested router takes its
// prefix off the second, and a layer in front may rewrite it, so what tells requests apart
// looks at both.
pub(crate) fn uris(head: &RequestHead) -> [&Uri; 2] {
    let original = head.extensions.get::<OriginalUri>();
    [
        original.map_or(&head.uri, |original| &original.0),
        &head.uri,
    ]
}

// The named headers as they were sent.
pub(crate) fn header_digest<'a>(
    head: &RequestHead,
    names: impl IntoIterator<Item = &'a str>,
) -> Digest {
    digest(names.into_iter().flat_map(|name| {
        let values = head.headers.get_all(name).iter();
        values.flat_map(move |value| [name.as_bytes(), value.as_bytes()])
    }))
}

// What the caller may do, and what is known of them besides their id. `None` when that is
// nothing. `fields` are those of the request type: a claim that one of them takes always counts.
pub(crate) fn standing(principal: &Principal, fields: &[FieldInfo]) -> Option<Digest> {
    let read = |name: &str| {
        let mut fields = fields.iter();
        fields.any(|field| field.source == FieldSource::Claim && field.wire_name == name)
    };
    let mut claims: Vec<_> = principal
        .claims
        .iter()
        .filter(|(name, _)| !PER_TOKEN.contains(&name.as_str()) || read(name))
        .map(|(name, value)| {
            // An application can have serde_json keep the order in which keys were sent.
            let mut value = value.clone();
            value.sort_all_objects();
            [name.clone(), value.to_string()]
        })
        .collect();
    claims.sort_unstable();
    let (roles, permissions) = (&principal.roles, &principal.permissions);
    if roles.is_empty() && permissions.is_empty() && claims.is_empty() {
        return None;
    }
    Some(digest([
        &listed(roles)[..],
        &listed(permissions),
        &digest(claims.iter().flatten().map(String::as_bytes)),
    ]))
}

// The same whatever the order of the names.
fn listed(names: &[String]) -> Digest {
    let mut names: Vec<&[u8]> = names.iter().map(String::as_bytes).collect();
    names.sort_unstable();
    digest(names)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_claim_is_the_same_whatever_the_order_of_its_keys() {
        let of = |text: &str| {
            let org: serde_json::Value = serde_json::from_str(text).unwrap();
            standing(&Principal::new("ann").claim("org", org), &[])
        };
        let sent = of(r#"{"id": 1, "in": [{"a": 1, "b": 2}]}"#);
        assert_eq!(sent, of(r#"{"in": [{"b": 2, "a": 1}], "id": 1}"#));
        assert_ne!(sent, of(r#"{"id": 1, "in": [{"a": 2, "b": 1}]}"#));
    }

    #[test]
    fn roles_permissions_and_claims_do_not_stand_in_for_one_another() {
        let ann = || Principal::new("ann");
        let all = [
            ann(),
            ann().role("a"),
            ann().permission("a"),
            ann().claim("a", json!(null)),
            ann().claim("a", "null"),
            ann().role("a").role("b"),
            ann().role("ab"),
            ann().role("a").permission("b"),
        ];
        let all = all.map(|caller| standing(&caller, &[]));
        assert_eq!(all[0], None);
        for (at, one) in all.iter().enumerate() {
            assert!(!all[at + 1..].contains(one), "{at}");
        }
    }
}
