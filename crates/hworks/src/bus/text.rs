use serde::de::{DeserializeOwned, Error};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::{RawValue, to_raw_value};

use crate::binding::too_deep;

// A command, an event or a result on its way to or from another application or a queue, as JSON
// text. Whoever wrote it decides what is in it, and most of it may be nothing that its type has,
// so no value is built of it before it is read as that type: a `serde_json::Value` can take a
// hundred times the memory of its text.
#[derive(Clone, Serialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(transparent)]
pub(crate) struct JsonText(Box<RawValue>);

impl JsonText {
    pub(crate) fn of(value: &impl Serialize) -> serde_json::Result<Self> {
        to_raw_value(value).map(Self)
    }

    pub(crate) fn read<T: DeserializeOwned>(&self) -> serde_json::Result<T> {
        serde_json::from_str(self.text())
    }

    pub(crate) fn text(&self) -> &str {
        self.0.get()
    }
}

impl<'de> Deserialize<'de> for JsonText {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = Box::<RawValue>::deserialize(deserializer)?;
        // No type could read it, and it would be handed on until one tried.
        if too_deep(text.get().as_bytes()) {
            return Err(D::Error::custom("nested too deeply"));
        }
        Ok(Self(text))
    }
}

#[cfg(test)]
impl JsonText {
    pub(crate) fn value(&self) -> serde_json::Value {
        self.read().unwrap()
    }
}

#[cfg(test)]
impl From<serde_json::Value> for JsonText {
    fn from(value: serde_json::Value) -> Self {
        Self::of(&value).unwrap()
    }
}

#[cfg(test)]
impl PartialEq<serde_json::Value> for JsonText {
    fn eq(&self, other: &serde_json::Value) -> bool {
        self.value() == *other
    }
}
