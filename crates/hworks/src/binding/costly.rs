// Types whose text costs far more to read, or to keep, than its length says, or that hold less than
// it does.

use std::any::type_name;
use std::borrow::Cow;
use std::num::{IntErrorKind, ParseIntError};

use serde::de::{Error, Unexpected};

use super::budget::{Budget, LEAST_ALLOCATION};

// The most digits a `BigDecimal` may have when it is written out in full, zeros included. Reading
// digits takes time that grows with their square, and `1e9000000000` is short to send, but adding
// one to it, or putting it into a set, writes all of its zeros.
const MOST_DIGITS: usize = 16 * 1024;
// 253 characters, the longest name DNS holds, of at most four bytes each. The parser's work on a
// host grows much faster than the host does.
const MOST_HOST_BYTES: usize = 4 * 253;

fn is_decimal<V>() -> bool {
    cfg!(feature = "bigdecimal") && type_name::<V>() == "bigdecimal::BigDecimal"
}

fn is_too_large(error: &ParseIntError) -> bool {
    matches!(
        error.kind(),
        IntErrorKind::PosOverflow | IntErrorKind::NegOverflow
    )
}

// Called with each text that a value of `V` is made of, before it is.
pub(super) fn text<V, E: Error>(budget: &Budget, text: &str) -> Result<(), E> {
    if is_decimal::<V>() {
        let (digits, exponent) = text.split_once(['e', 'E']).unwrap_or((text, ""));
        let zeros = match exponent.parse::<i32>() {
            Ok(exponent) => exponent.unsigned_abs() as usize,
            // The type reads exponents that no number here holds.
            Err(error) if is_too_large(&error) => return Err(out_of_range()),
            // It reads none that is no whole number at all.
            Err(_) => 0,
        };
        if digits.len().saturating_add(zeros) > MOST_DIGITS {
            return Err(out_of_range());
        }
        budget.work(zeros)?;
        budget.charge(LEAST_ALLOCATION / 2, false)?;
    } else if type_name::<V>() == "url::Url" {
        let host = host(text);
        if host.len() > MOST_HOST_BYTES {
            return Err(E::custom("the host is too long"));
        }
        // An escape can spell any letter.
        let plain = host.is_ascii() && !host.contains('%');
        if !plain || host.to_ascii_lowercase().contains("xn--") {
            budget.international(host.len())?;
        }
    }
    Ok(())
}

// The same for a value of any other kind, of which none has many digits.
pub(super) fn whole<V, E: Error>(budget: &Budget, _: impl Sized) -> Result<(), E> {
    if is_decimal::<V>() {
        budget.charge(LEAST_ALLOCATION / 2, false)?;
    }
    Ok(())
}

// A `BigDecimal` holds exactly what a float does, which can take hundreds of digits: `1e-300` has
// about 750, and takes a byte for each while it is made.
pub(super) fn float<V, E: Error>(budget: &Budget, value: impl Into<f64>) -> Result<(), E> {
    let value = value.into();
    if is_decimal::<V>() {
        let digits = digits(value);
        budget.work(digits)?;
        budget.charge(digits.max(LEAST_ALLOCATION / 2), false)?;
    } else if type_name::<V>() == "f32" && (value as f32).is_infinite() {
        // serde takes it for infinity, which no JSON number is.
        return Err(out_of_range());
    }
    Ok(())
}

// What `de.rs` tells the client as "is out of range".
fn out_of_range<E: Error>() -> E {
    E::invalid_value(Unexpected::Unsigned(0), &"a number of fewer digits")
}

// About how many digits the exact value has, and not fewer. It is a whole number of at most 17
// digits times a power of two, and each halving adds seven tenths of a digit.
fn digits(value: f64) -> usize {
    const FRACTION: u32 = f64::MANTISSA_DIGITS - 1;
    let bits = value.to_bits();
    let power = (bits >> FRACTION) as i64 & 0x7ff;
    let whole = bits & ((1 << FRACTION) - 1) | u64::from(power > 0) << FRACTION;
    if whole == 0 {
        return 1;
    }
    let power = power.max(1) - 1075 + i64::from(whole.trailing_zeros());
    let tenths = if power < 0 { 7 } else { 4 };
    17 + (power.unsigned_abs() as usize * tenths).div_ceil(10)
}

// The host that the parser finds in a URL of the schemes whose hosts it looks up letter by letter,
// or more than that. It passes over tabs and line breaks, and takes any number of slashes.
fn host(url: &str) -> Cow<'_, str> {
    let mut url = Cow::Borrowed(url.trim_start_matches(|c| c <= ' '));
    if url.contains(['\t', '\n', '\r']) {
        url = Cow::Owned(url.replace(['\t', '\n', '\r'], ""));
    }
    let (from, to) = host_at(&url);
    match url {
        Cow::Borrowed(url) => Cow::Borrowed(&url[from..to]),
        Cow::Owned(url) => Cow::Owned(url[from..to].to_owned()),
    }
}

fn host_at(url: &str) -> (usize, usize) {
    let slash = ['/', '\\'];
    let Some((scheme, rest)) = url.split_once(':') else {
        return (0, 0);
    };
    let is = |names: &[&str]| names.iter().any(|name| scheme.eq_ignore_ascii_case(name));
    let rest = if is(&["http", "https", "ws", "wss", "ftp"]) {
        rest.trim_start_matches(slash)
    } else if is(&["file"]) && rest.starts_with(slash) && rest[1..].starts_with(slash) {
        &rest[2..]
    } else {
        return (0, 0);
    };
    let start = url.len() - rest.len();
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or_default();
    let end = start + authority.len();
    let start = authority.rfind('@').map_or(start, |at| start + at + 1);
    (start, end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_is_found_where_the_parser_finds_it() {
        for (url, expected) in [
            ("http://a.test/path?query#part", "a.test"),
            ("HTTPS:\\\\a.test\\path", "a.test"),
            (" ht\ttp:a.\ntest?query", "a.test"),
            ("wss:////user:word@x@a.test:80", "a.test:80"),
            ("ftp://a.test#part@b", "a.test"),
            ("file://a.test/path", "a.test"),
            ("file:///a/long/path", ""),
            ("file:name", ""),
            ("data:text/plain,http://a.test", ""),
            ("a.test", ""),
        ] {
            assert_eq!(host(url), expected, "{url}");
            let parsed = url::Url::parse(url).ok();
            if let Some(name) = parsed.as_ref().and_then(url::Url::host_str) {
                assert_eq!(host(url).split(':').next(), Some(name), "{url}");
            }
        }
    }

    #[cfg(feature = "bigdecimal")]
    #[test]
    fn the_digits_of_a_float_are_never_counted_short() {
        let mut values = vec![0.0, 0.1, 0.5, 1.0, 1.5e10, 1e-300, 1e300];
        values.extend([f64::MAX, f64::MIN_POSITIVE, 5e-324, f64::EPSILON, 1.0 / 3.0]);
        for value in values {
            let exact = bigdecimal::BigDecimal::try_from(value).unwrap().digits() as usize;
            let counted = digits(value);
            assert!(counted >= exact, "{value:e}: {counted} of {exact}");
            assert!(counted <= exact * 2 + 20, "{value:e}: {counted} of {exact}");
        }
    }
}
