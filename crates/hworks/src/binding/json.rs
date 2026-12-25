// The request body read as raw JSON text, so that nothing is built that the request does not keep.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::body::Bytes;
use serde::de::{DeserializeOwned, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

use super::budget::{Budget, Counted, SCANNED_PER_UNIT, current};
use super::de::{BindError, Node, Segment, key};

// As deep as serde_json reads.
const MAX_DEPTH: usize = 127;
pub(super) const TOO_DEEP: &str = "is nested too deeply";

pub(super) fn too_deep(json: &[u8]) -> bool {
    depth(json).0 > MAX_DEPTH
}

// How deep it goes, and how much of it is white space between values. Found out in one pass,
// before anything descends into the value level by level.
pub(super) fn depth(json: &[u8]) -> (usize, usize) {
    let (mut depth, mut deepest) = (0usize, 0);
    let spaces = brackets(json, 0, |bracket, _| {
        if matches!(bracket, b'[' | b'{') {
            depth += 1;
            deepest = deepest.max(depth);
        } else {
            depth = depth.saturating_sub(1);
        }
        true
    });
    (deepest, spaces)
}

// Almost every value is right, and serde_json reads it in one pass. `None` when it is refused.
pub(super) fn read<T: DeserializeOwned>(raw: &[u8], budget: &Budget) -> Option<T> {
    let mut json = serde_json::Deserializer::from_slice(raw);
    // The budget sees to the stack at each level.
    let counted = Counted::new(&mut json, budget);
    let value = budget
        .read(size_of::<T>(), || T::deserialize(counted))
        .ok()?;
    json.end().ok()?;
    Some(value)
}

// For text, numbers, booleans and null.
pub(super) fn scalar(raw: &[u8]) -> Result<Value, BindError> {
    serde_json::from_slice(raw).map_err(|_| BindError::new("is out of range"))
}

pub(super) enum Refused {
    NotAnObject,
    NotJson,
    Field(BindError),
}

// Whether the text is one JSON value and nothing more.
pub(super) fn valid(text: &[u8]) -> bool {
    serde_json::from_slice::<IgnoredAny>(text).is_ok()
}

// The position after any space at `at`.
fn space(text: &[u8], mut at: usize) -> usize {
    while matches!(text.get(at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        at += 1;
    }
    at
}

// Where the value that starts at `at` ends, how deep it goes and how much white space is between
// its parts. Whether it is JSON is for whoever reads it to say.
fn extent(text: &[u8], at: usize) -> Option<(usize, usize, usize)> {
    match text.get(at)? {
        b'"' => Some((after_string(text, at), 0, 0)),
        b'{' | b'[' => {
            let (mut depth, mut deepest, mut end) = (0usize, 0, None);
            let spaces = brackets(text, at, |bracket, at| {
                if matches!(bracket, b'{' | b'[') {
                    depth += 1;
                    deepest = deepest.max(depth);
                } else {
                    depth -= 1;
                    end = (depth == 0).then_some(at + 1);
                }
                depth > 0
            });
            Some((end?, deepest, spaces))
        }
        _ => {
            let ends = |b: &u8| matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r');
            let end = text[at..].iter().position(ends);
            Some((end.map_or(text.len(), |length| at + length), 0, 0))
        }
    }
}

// What `pick` finds in a body.
pub(super) struct Picked {
    // The values of the keys that fields take, as slices of the body, each with the field's index.
    pub(super) values: Vec<(usize, Bytes)>,
    pub(super) depth: usize,
    // The white space between values, which is not part of what was sent.
    pub(super) spaces: usize,
}

// `names` holds every name the request has; those of fields filled from elsewhere have no index.
//
// Only the object itself is read here. A value that a field takes is read once, by that field,
// which refuses what is not JSON; the others are read here to see that they are.
pub(super) fn pick(
    body: &Bytes,
    names: &HashMap<&str, Option<usize>>,
    deny_unknown: bool,
) -> Result<Picked, Refused> {
    let text = &body[..];
    let mut spaces = 0;
    let mut over = |at: usize| {
        let to = space(text, at);
        spaces += to - at;
        to
    };
    let mut at = over(0);
    if text.get(at) != Some(&b'{') {
        return Err(if valid(text) {
            Refused::NotAnObject
        } else {
            Refused::NotJson
        });
    }
    let (mut found, mut deepest) = (Vec::<(usize, Bytes)>::new(), 0);
    let mut within = 0;
    at = over(at + 1);
    while text.get(at) != Some(&b'}') {
        if text.get(at) != Some(&b'"') {
            return Err(Refused::NotJson);
        }
        let end = after_string(text, at);
        let name: String = serde_json::from_slice(&text[at..end]).map_err(|_| Refused::NotJson)?;
        at = over(end);
        if text.get(at) != Some(&b':') {
            return Err(Refused::NotJson);
        }
        at = over(at + 1);
        let (end, depth, inside) = extent(text, at).ok_or(Refused::NotJson)?;
        deepest = deepest.max(depth);
        within += inside;
        let message = match names.get(name.as_str()) {
            Some(Some(index)) if found.iter().any(|(taken, _)| taken == index) => {
                Some("must be given only once")
            }
            Some(Some(_)) if depth > MAX_DEPTH => Some(TOO_DEEP),
            Some(Some(index)) => {
                found.push((*index, body.slice(at..end)));
                None
            }
            None if deny_unknown => Some("is not expected"),
            _ if valid(&text[at..end]) => None,
            _ => return Err(Refused::NotJson),
        };
        if let Some(message) = message {
            return Err(Refused::Field(BindError::at(&name, message)));
        }
        at = over(end);
        match text.get(at) {
            Some(b',') => at = over(at + 1),
            Some(b'}') => break,
            _ => return Err(Refused::NotJson),
        }
        if text.get(at) == Some(&b'}') {
            return Err(Refused::NotJson);
        }
    }
    if over(at + 1) != text.len() {
        return Err(Refused::NotJson);
    }
    Ok(Picked {
        values: found,
        depth: deepest + 1,
        spaces: spaces + within,
    })
}

// An object or a list this long has its end in the index. A shorter one is gone through again by
// each level that passes over it, and there cannot be many of those.
const INDEXED: usize = 16;

// Where each long object and list of a document starts and ends, in the order they start.
type Ends = Vec<(u32, u32)>;

// JSON text that serde_json takes: one value, and the index of the document it is cut from.
pub struct Raw {
    pub(super) text: Bytes,
    // With where in that document the text starts. Made when first needed.
    ends: Option<(Arc<Ends>, usize)>,
}

impl From<Bytes> for Raw {
    fn from(text: Bytes) -> Self {
        Self { text, ends: None }
    }
}

#[cfg(test)]
thread_local! {
    // The bytes gone through to find where values end.
    static SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// Going over the text is work too, as often as it is done.
fn scanned(bytes: usize) {
    if let Some(budget) = current() {
        budget.touch(bytes.div_ceil(SCANNED_PER_UNIT));
    }
    #[cfg(test)]
    SCANNED.set(SCANNED.get() + bytes);
}

// The position after the string that opens at `at`.
fn after_string(text: &[u8], at: usize) -> usize {
    let mut at = at + 1;
    // Long text is passed over many bytes at a time.
    while let Some(found) = text.get(at..).and_then(|t| memchr::memchr2(b'"', b'\\', t)) {
        at += found;
        if text[at] == b'"' {
            return at + 1;
        }
        at += 2;
    }
    text.len()
}

// Calls `bracket` with each bracket outside strings, from `at` on, until it says to stop. Gives how
// much white space it passed outside strings.
fn brackets(text: &[u8], mut at: usize, mut bracket: impl FnMut(u8, usize) -> bool) -> usize {
    // White space is counted from one string to the next, many bytes at a time.
    let white = |from: usize, to: usize| {
        // Summed in bytes, which no more than 255 of them can overflow, as that is many times
        // faster.
        let between = text.get(from..to).unwrap_or_default().chunks(255);
        let spaces = between.map(|chunk| {
            let ones = chunk
                .iter()
                .map(|b| u8::from(matches!(b, b' ' | b'\t' | b'\n' | b'\r')));
            usize::from(ones.sum::<u8>())
        });
        spaces.sum::<usize>()
    };
    let (mut spaces, mut from) = (0, at);
    while let Some(&byte) = text.get(at) {
        match byte {
            b'"' => {
                spaces += white(from, at);
                at = after_string(text, at);
                from = at;
                continue;
            }
            b'{' | b'[' | b'}' | b']' if !bracket(byte, at) => break,
            _ => {}
        }
        at += 1;
    }
    spaces + white(from, at.min(text.len()))
}

fn index(text: &[u8]) -> Ends {
    let mut ends = Ends::new();
    // A longer one than positions can say is read without an index.
    if u32::try_from(text.len()).is_err() {
        return ends;
    }
    scanned(text.len());
    let (mut open, mut depth) = (Vec::new(), 0usize);
    brackets(text, 0, |bracket, at| {
        // Nothing deeper than a body may go is ever read, so it is left out.
        let kept = |depth: usize| depth <= MAX_DEPTH + 1;
        if matches!(bracket, b'{' | b'[') {
            depth += 1;
            if kept(depth) {
                open.push(ends.len());
                ends.push((at as u32, 0));
            }
            return true;
        }
        let entry = if kept(depth) { open.pop() } else { None };
        depth = depth.saturating_sub(1);
        if let Some(entry) = entry {
            // What is short holds only what is short, which is already gone.
            match at + 1 - ends[entry].0 as usize > INDEXED {
                true => ends[entry].1 = at as u32 + 1,
                false => ends.truncate(entry),
            }
        }
        true
    });
    ends
}

impl Raw {
    // The position after the value that starts at `at`.
    fn after(&self, at: usize) -> usize {
        let text = &self.text;
        let end = match text.get(at) {
            Some(b'{' | b'[') => {
                let found = self.ends.as_ref().and_then(|(ends, start)| {
                    let from = u32::try_from(start + at).ok()?;
                    let entry = ends.binary_search_by_key(&from, |entry| entry.0).ok()?;
                    Some(ends[entry].1 as usize - start)
                });
                if let Some(end) = found {
                    return end;
                }
                let (mut depth, mut end) = (0usize, text.len());
                brackets(text, at, |bracket, at| {
                    if matches!(bracket, b'{' | b'[') {
                        depth += 1;
                        return true;
                    }
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        end = at + 1;
                    }
                    depth > 0
                });
                end
            }
            Some(b'"') => after_string(text, at),
            _ => {
                let ends =
                    |byte: &u8| matches!(byte, b',' | b']' | b'}') || byte.is_ascii_whitespace();
                let rest = &text[at..];
                at + rest.iter().position(ends).unwrap_or(rest.len())
            }
        };
        scanned(end - at);
        end
    }
}

// The items of a list, or the keys and values of an object by turns.
struct Parts {
    of: Raw,
    at: usize,
}

impl Parts {
    fn new(mut of: Raw) -> Self {
        if of.ends.is_none() {
            of.ends = Some((Arc::new(index(&of.text)), 0));
        }
        let open = of.text.iter().position(|b| matches!(b, b'{' | b'['));
        let at = open.map_or(of.text.len(), |open| open + 1);
        Self { of, at }
    }
}

impl Iterator for Parts {
    type Item = Raw;

    fn next(&mut self) -> Option<Raw> {
        let text = &self.of.text;
        let between = |b: &u8| matches!(b, b',' | b':') || b.is_ascii_whitespace();
        while text.get(self.at).is_some_and(between) {
            self.at += 1;
        }
        if matches!(text.get(self.at), None | Some(b'}' | b']')) {
            return None;
        }
        let (from, to) = (self.at, self.of.after(self.at));
        self.at = to;
        let ends = self.of.ends.as_ref();
        Some(Raw {
            text: self.of.text.slice(from..to),
            ends: ends.map(|(ends, start)| (ends.clone(), start + from)),
        })
    }
}

fn name(key: &Raw) -> Result<String, BindError> {
    serde_json::from_slice(&key.text).map_err(|_| BindError::new("is invalid"))
}

// Hands an object to a visitor one entry at a time, leaving out the keys in `skip`.
pub(super) fn object<'de, V: Visitor<'de>>(
    raw: Raw,
    skip: Option<&HashSet<String>>,
    visitor: V,
) -> Result<V::Value, BindError> {
    struct Entries<'a> {
        parts: Parts,
        skip: Option<&'a HashSet<String>>,
        current: Option<(String, Raw)>,
    }

    impl<'de> MapAccess<'de> for Entries<'_> {
        type Error = BindError;

        fn next_key_seed<K: DeserializeSeed<'de>>(
            &mut self,
            seed: K,
        ) -> Result<Option<K::Value>, BindError> {
            while let (Some(sent), Some(value)) = (self.parts.next(), self.parts.next()) {
                let name = name(&sent)?;
                if self.skip.is_some_and(|skip| skip.contains(&name)) {
                    continue;
                }
                let (read, written) = key(seed, &name, Some(&sent.text))?;
                self.current = Some((written, value));
                return Ok(Some(read));
            }
            Ok(None)
        }

        fn next_value_seed<S: DeserializeSeed<'de>>(
            &mut self,
            seed: S,
        ) -> Result<S::Value, BindError> {
            let Some((name, value)) = self.current.take() else {
                return Err(BindError::new("is invalid"));
            };
            // What is left of a body has not been looked at yet.
            let read = match self.skip.is_some() && too_deep(&value.text) {
                true => Err(BindError::new(TOO_DEEP)),
                false => seed.deserialize(Node::Json(value)),
            };
            read.map_err(|e| e.under(Segment::Key(name)))
        }
    }

    visitor.visit_map(Entries {
        parts: Parts::new(raw),
        skip,
        current: None,
    })
}

// Hands a list to a visitor one item at a time.
pub(super) fn array<'de, V: Visitor<'de>>(raw: Raw, visitor: V) -> Result<V::Value, BindError> {
    struct Items {
        parts: Parts,
        next: usize,
    }

    impl<'de> SeqAccess<'de> for Items {
        type Error = BindError;

        fn next_element_seed<T: DeserializeSeed<'de>>(
            &mut self,
            seed: T,
        ) -> Result<Option<T::Value>, BindError> {
            let Some(value) = self.parts.next() else {
                return Ok(None);
            };
            let index = self.next;
            self.next += 1;
            seed.deserialize(Node::Json(value))
                .map(Some)
                .map_err(|e| e.under(Segment::Index(index)))
        }
    }

    let mut items = Items {
        parts: Parts::new(raw),
        next: 0,
    };
    let value = visitor.visit_seq(&mut items)?;
    if items.parts.next().is_some() {
        return Err(BindError::new("has the wrong number of items"));
    }
    Ok(value)
}

// The entry of an object that has exactly one.
pub(super) fn only_entry(raw: Raw) -> Option<(String, Raw)> {
    let mut parts = Parts::new(raw);
    let (key, value) = (parts.next()?, parts.next()?);
    match parts.next() {
        None => Some((name(&key).ok()?, value)),
        Some(_) => None,
    }
}

// The first entry whose key is one of `variants` and not in `skip`.
pub(super) fn first_entry(
    raw: Raw,
    skip: &HashSet<String>,
    variants: &[&str],
) -> Option<(String, Raw)> {
    let mut parts = Parts::new(raw);
    while let (Some(key), Some(value)) = (parts.next(), parts.next()) {
        let name = name(&key).ok()?;
        if variants.contains(&name.as_str()) && !skip.contains(&name) {
            return Some((name, value));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::Value;

    use super::super::de::Node;
    use super::*;

    // Reads `text` as binding does when it goes value by value, checks the result against
    // serde_json's, and gives the bytes gone through to find where values end.
    fn work(text: &str) -> usize {
        SCANNED.set(0);
        let node = Node::Json(Bytes::copy_from_slice(text.as_bytes()).into());
        let read = Value::deserialize(node).map_err(|_| "refused");
        let expected = serde_json::from_str::<Value>(text).map_err(|_| "refused");
        assert_eq!(read, expected, "{text}");
        SCANNED.get()
    }

    fn nested(levels: usize, open: &str, inner: &str, close: &str) -> String {
        format!("{}{inner}{}", open.repeat(levels), close.repeat(levels))
    }

    #[test]
    fn nesting_does_not_have_the_body_read_over_and_over() {
        let long = format!("[{}]", vec!["1"; 5_000].join(","));
        let text = format!(r#""{}""#, "x".repeat(10_000));
        let tiny = vec![nested(8, "[", "", "]"); 1_000].join(",");
        let objects = vec![nested(3, r#"{"":"#, "{}", "}"); 1_000].join(",");
        for document in [
            nested(120, "[", &long, "]"),
            nested(120, r#"{"a":"#, &long, "}"),
            nested(120, "[", &text, "]"),
            nested(60, r#"[{"k":"#, "1", r#"},"]}"]"#),
            nested(120, "[", &long, ",2]"),
            format!("[{tiny}]"),
            format!("[{objects}]"),
        ] {
            let work = work(&document);
            let length = document.len();
            assert!(work <= 6 * length, "{work} for {length} bytes");
        }
    }

    // Any document, from a counter that stands for chance.
    fn document(seed: &mut u64, depth: usize, out: &mut String) {
        let mut next = |below: u64| {
            *seed ^= *seed << 13;
            *seed ^= *seed >> 7;
            *seed ^= *seed << 17;
            *seed % below
        };
        const SCALARS: [&str; 8] = [
            "0",
            "-12.5e3",
            "true",
            "null",
            r#""""#,
            r#""}]\"[{\\""#,
            "\"é, :\"",
            r#""a long text that is longer than what is indexed""#,
        ];
        const KEYS: [&str; 4] = [r#""a""#, r#""b""#, r#""}\"""#, r#""\u0061""#];
        const SPACES: [&str; 3] = ["", " ", "\n\t "];
        let kind = if depth > 6 { 0 } else { next(3) };
        if kind == 0 {
            out.push_str(SCALARS[next(8) as usize]);
            return;
        }
        let (open, close) = if kind == 1 { ('[', ']') } else { ('{', '}') };
        let (items, space) = (next(5), SPACES[next(3) as usize]);
        let keys: Vec<usize> = (0..items).map(|_| next(4) as usize).collect();
        out.push(open);
        for (at, key) in keys.into_iter().enumerate() {
            if at > 0 {
                out.push(',');
            }
            out.push_str(space);
            if kind == 2 {
                out.push_str(KEYS[key]);
                out.push_str(space);
                out.push(':');
            }
            document(seed, depth + 1, out);
            out.push_str(space);
        }
        out.push(close);
    }

    #[test]
    fn values_are_cut_out_where_serde_json_finds_them() {
        let mut seed = 0x2545_f491_4f6c_dd1d;
        for _ in 0..20_000 {
            let mut text = String::new();
            document(&mut seed, 0, &mut text);
            work(&text);
        }
    }
}
