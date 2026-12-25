// What a store holds tells nothing without the client's key, which no store is given: a request
// is known by an HMAC keyed with it, and an outcome is sealed with a key made from it.

use aws_lc_rs::aead::{AES_256_GCM, Aad, NONCE_LEN, RandomizedNonceKey};
use aws_lc_rs::error::Unspecified;
use aws_lc_rs::{hkdf, hmac};
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};

use super::compare::Digest;
use crate::response::{read_headers, write_headers};

// One key of the client, two uses.
const REQUEST: &[u8] = b"hworks idempotency request";
const OUTCOME: &[u8] = b"hworks idempotency outcome";

#[derive(Debug, PartialEq)]
pub(super) enum Outcome {
    Response {
        status: StatusCode,
        headers: HeaderMap,
        body: Bytes,
    },
    // The request was completed, but its response was not kept: too large, or not read in time.
    NotKept,
}

// What a store holds in place of the request.
pub(super) fn fingerprint(key: &str, request: &Digest, caller: &Digest) -> Digest {
    let hmac = hmac::Key::new(hmac::HMAC_SHA256, key.as_bytes());
    // Every part has one length, so they cannot run into one another.
    let tag = hmac::sign(&hmac, &[REQUEST, request, caller].concat());
    let mut fingerprint = Digest::default();
    fingerprint.copy_from_slice(tag.as_ref());
    fingerprint
}

// Seals and opens the outcome of one request in one record, and of no other.
pub(super) struct Seal {
    key: RandomizedNonceKey,
    bound: Vec<u8>,
}

impl Seal {
    // Bound to the record, to what was sent and to who sent it: the record of a key that is used
    // again has the same id.
    pub(super) fn new(
        key: &str,
        id: Digest,
        request: Digest,
        caller: Digest,
    ) -> Result<Self, Unspecified> {
        let secret = hkdf::Salt::new(hkdf::HKDF_SHA256, &[]).extract(key.as_bytes());
        let mut derived = [0; 32];
        secret
            .expand(&[OUTCOME], &AES_256_GCM)?
            .fill(&mut derived)?;
        let key = RandomizedNonceKey::new(&AES_256_GCM, &derived)?;
        let bound = [id, request, caller].concat();
        Ok(Self { key, bound })
    }

    // The ciphertext, its tag, and the nonce made for it.
    pub(super) fn seal(&self, outcome: &Outcome) -> Result<Bytes, Unspecified> {
        let mut sealed = encode(outcome);
        let record = Aad::from(self.bound.as_slice());
        let nonce = self.key.seal_in_place_append_tag(record, &mut sealed)?;
        sealed.extend_from_slice(nonce.as_ref());
        Ok(sealed.into())
    }

    // `None`: this was not sealed for this request and record, or has been changed since.
    pub(super) fn open(&self, sealed: &[u8]) -> Option<Outcome> {
        let (sealed, nonce) = sealed.split_last_chunk::<NONCE_LEN>()?;
        let mut sealed = sealed.to_vec();
        let record = Aad::from(self.bound.as_slice());
        decode(
            self.key
                .open_in_place(nonce.into(), record, &mut sealed)
                .ok()?,
        )
    }
}

// Nothing for a response that was not kept. Otherwise the status, the length of the headers, the
// headers and the body.
fn encode(outcome: &Outcome) -> Vec<u8> {
    let Outcome::Response {
        status,
        headers,
        body,
    } = outcome
    else {
        return Vec::new();
    };
    let headers = write_headers(headers);
    let length = (headers.len() as u32).to_be_bytes();
    [&status.as_u16().to_be_bytes()[..], &length, &headers, body].concat()
}

fn decode(plain: &[u8]) -> Option<Outcome> {
    if plain.is_empty() {
        return Some(Outcome::NotKept);
    }
    let (status, rest) = plain.split_first_chunk()?;
    let (length, rest) = rest.split_first_chunk()?;
    let (headers, body) = rest.split_at_checked(u32::from_be_bytes(*length) as usize)?;
    Some(Outcome::Response {
        status: StatusCode::from_u16(u16::from_be_bytes(*status)).ok()?,
        headers: read_headers(headers)?,
        body: Bytes::copy_from_slice(body),
    })
}
