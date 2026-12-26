use std::fmt;

use aws_lc_rs::{digest, rand};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
use sea_orm::DeriveValueType;

/// A new secret for a client to send back: a session token, an API key, or the token of a link in
/// an e-mail. It is 32 random bytes, as 43 characters that a URL and a header take as they are.
///
/// Give the client the token and store only its [`hash`](Self::hash).
// Not `Serialize`: a response with one in it could be stored, as by `c.output_cache`.
#[derive(Clone)]
pub struct RandomToken(String);

impl RandomToken {
    // No `Default`, which would promise the same value each time.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        let mut random = [0u8; 32];
        rand::fill(&mut random).expect("the system has no randomness");
        Self(URL_SAFE_NO_PAD.encode(random))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn hash(&self) -> TokenHash {
        TokenHash::of(&self.0)
    }
}

impl fmt::Debug for RandomToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RandomToken(..)")
    }
}

/// What is stored of a [`RandomToken`], in a column of an entity. The same token always has the
/// same hash, so a row is found by the hash of the token that was sent.
///
/// It is quick to make, on every request if need be. That is safe only for a secret nobody can
/// guess: hash what a person chose, such as a password or a PIN, with `Passwords`.
// SHA-256 as lower-case hexadecimal: MySQL compares text without regard to case.
#[derive(Clone, PartialEq, Eq, Hash)]
#[cfg_attr(
    any(feature = "sqlite", feature = "postgres", feature = "mysql"),
    derive(DeriveValueType)
)]
pub struct TokenHash(String);

impl TokenHash {
    /// Of a token as it was sent, or of any text around one, such as `key_live_` and a token.
    pub fn of(token: impl AsRef<[u8]>) -> Self {
        let hash = digest::digest(&digest::SHA256, token.as_ref());
        Self(hash.as_ref().iter().map(|b| format!("{b:02x}")).collect())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for TokenHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TokenHash(..)")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn each_token_is_new_and_goes_into_a_url_as_it_is() {
        let made: HashSet<String> = (0..1000)
            .map(|_| RandomToken::new().as_str().to_owned())
            .collect();

        assert_eq!(made.len(), 1000);
        for token in made {
            assert_eq!(token.len(), 43);
            let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
            assert!(token.chars().all(plain), "{token}");
        }
    }

    #[test]
    fn a_token_that_was_sent_has_the_hash_that_was_stored() {
        let token = RandomToken::new();
        let sent = token.as_str().to_owned();

        assert_eq!(TokenHash::of(&sent), token.hash());
        assert_eq!(TokenHash::of(sent.as_bytes()), token.hash());
        assert_ne!(TokenHash::of(sent.to_lowercase() + "x"), token.hash());
        assert_ne!(RandomToken::new().hash(), token.hash());
        // The example of FIPS 180-2.
        assert_eq!(
            TokenHash::of("abc").as_str(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn neither_shows_in_debug_text() {
        let token = RandomToken::new();

        assert_eq!(format!("{token:?}"), "RandomToken(..)");
        assert_eq!(format!("{:?}", Some(token.hash())), "Some(TokenHash(..))");
    }
}
