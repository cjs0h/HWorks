// How often it is logged that something failed. A handler that fails for every event does so
// as often as events come, from this application or another: ten lines a second are written
// for one of them, and after a second that had more, one a second with how many there were.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

// The most lines a second for one of them.
const LINES: u32 = 10;

// Since when the second runs, the lines written in it, and what was left out.
struct Second {
    since: Instant,
    lines: u32,
    left_out: u64,
}

// By handler type or event name, so it holds no more than the application has of those.
pub(super) struct Lines(Mutex<BTreeMap<&'static str, Second>>);

pub(super) static FAILED: Lines = Lines(Mutex::new(BTreeMap::new()));
pub(super) static PANICS: Lines = Lines(Mutex::new(BTreeMap::new()));

impl Lines {
    // None when the line about `of` is not to be written now, else what to end it with.
    pub(super) fn due(&self, of: &'static str) -> Option<String> {
        let now = Instant::now();
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let one = all.entry(of).or_insert(Second {
            since: now,
            lines: 0,
            left_out: 0,
        });
        let mut left_out = 0;
        if now.duration_since(one.since) >= Duration::from_secs(1) {
            one.since = now;
            left_out = std::mem::take(&mut one.left_out);
            one.lines = match left_out {
                0 => 0,
                _ => LINES - 1,
            };
        }
        if one.lines >= LINES {
            one.left_out += 1;
            return None;
        }
        one.lines += 1;
        Some(match left_out {
            0 => String::new(),
            count => format!(" ({count} more since the last such line)"),
        })
    }
}
