mod raw;
mod reader;

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fmt;

use axum::body::Bytes;
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::{self, Deserialize, Deserializer, Visitor};
use serde::ser::{Serialize, SerializeStruct, Serializer};

use crate::binding::{FieldKind, SpecialField};
use crate::errors::ApiError;
use crate::validation::{Checker, Validate};

pub use raw::RawBody;
pub(crate) use raw::{Accepts, Memory, accepted, install, is_raw};
pub(crate) use reader::{Reader, check_field};
use reader::{Reading, Shared, next_piece};

// A file of a form, held in memory.
#[derive(Clone)]
pub struct UploadedFile {
    file_name: Option<String>,
    content_type: Option<String>,
    bytes: Bytes,
}

impl UploadedFile {
    pub fn new(
        file_name: impl AsRef<str>,
        content_type: impl Into<String>,
        bytes: impl Into<Bytes>,
    ) -> Self {
        let content_type = Some(content_type.into());
        Self::received(file_name.as_ref(), content_type, bytes.into())
    }

    pub(crate) fn received(sent_name: &str, content_type: Option<String>, bytes: Bytes) -> Self {
        Self {
            file_name: base_name(sent_name),
            content_type,
            bytes,
        }
    }

    // Without any directories, so that joining it to a directory stays inside that directory.
    pub fn file_name(&self) -> Option<&str> {
        self.file_name.as_deref()
    }

    // As the client sent it: nothing vouches for it.
    pub fn content_type(&self) -> Option<&str> {
        self.content_type.as_deref()
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub fn bytes(&self) -> &Bytes {
        &self.bytes
    }
}

impl fmt::Debug for UploadedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UploadedFile")
            .field("file_name", &self.file_name)
            .field("content_type", &self.content_type)
            .field("len", &self.len())
            .finish()
    }
}

// The parts of a multipart body, handed over one at a time without being held.
pub struct UploadStream(Source);

enum Source {
    Received(Box<Reader>),
    Held(VecDeque<UploadedFile>),
}

impl UploadStream {
    // A stream of files already in memory, for tests.
    pub fn from_files(files: impl IntoIterator<Item = UploadedFile>) -> Self {
        Self(Source::Held(files.into_iter().collect()))
    }

    pub(crate) fn received(reader: Reader) -> Self {
        Self(Source::Received(Box::new(reader)))
    }

    // What is left unread of the part before is skipped.
    pub async fn next_part(&mut self) -> Result<Option<UploadPart<'_>>, ApiError> {
        Ok(match &mut self.0 {
            Source::Received(reader) => reader.next().await?.map(|head| UploadPart {
                file_name: head.file_name.as_deref().and_then(base_name),
                content_type: head.content_type,
                data: Data::Received(reader),
            }),
            Source::Held(files) => files.pop_front().map(|file| UploadPart {
                file_name: file.file_name,
                content_type: file.content_type,
                data: Data::Held(Some(file.bytes)),
            }),
        })
    }
}

impl fmt::Debug for UploadStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("UploadStream(..)")
    }
}

pub struct UploadPart<'a> {
    file_name: Option<String>,
    content_type: Option<String>,
    data: Data<'a>,
}

enum Data<'a> {
    Received(&'a mut Reader),
    Held(Option<Bytes>),
}

impl UploadPart<'_> {
    // As `UploadedFile::file_name`. `None` too for a part that is not a file.
    pub fn file_name(&self) -> Option<&str> {
        self.file_name.as_deref()
    }

    pub fn content_type(&self) -> Option<&str> {
        self.content_type.as_deref()
    }

    pub async fn chunk(&mut self) -> Result<Option<Bytes>, ApiError> {
        match &mut self.data {
            Data::Received(reader) => reader.chunk().await,
            Data::Held(bytes) => Ok(bytes.take().filter(|b| !b.is_empty())),
        }
    }
}

impl fmt::Debug for UploadPart<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UploadPart")
            .field("file_name", &self.file_name)
            .field("content_type", &self.content_type)
            .finish_non_exhaustive()
    }
}

fn base_name(sent: &str) -> Option<String> {
    let clean: String = sent.chars().filter(|c| !c.is_control()).collect();
    let mut name = clean.rsplit(['/', '\\']).next().unwrap_or_default();
    // On Windows `C:name` is relative to a drive, and `.. ` is read as `..`.
    while let [drive, b':', ..] = name.as_bytes()
        && drive.is_ascii_alphabetic()
    {
        name = &name[2..];
    }
    // And `name:stream` is a part of the file `name`.
    let name = name.split(':').next().unwrap_or_default();
    let name = (!name.trim_end_matches(['.', ' ']).is_empty()).then(|| name.to_owned())?;
    Some(if is_device(&name) {
        format!("_{name}")
    } else {
        name
    })
}

// Windows reads these as devices wherever they are, whatever extension follows.
fn is_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default();
    let stem = stem.trim_end_matches(' ').to_ascii_uppercase();
    if ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str()) {
        return true;
    }
    let number = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"));
    let mut number = number.unwrap_or_default().chars();
    matches!(
        (number.next(), number.next()),
        (Some('0'..='9' | '¹' | '²' | '³'), None)
    )
}

impl SpecialField for UploadedFile {
    const KIND: FieldKind = FieldKind::File;
}

impl SpecialField for UploadStream {
    const KIND: FieldKind = FieldKind::Upload;
}

impl SpecialField for RawBody {
    const KIND: FieldKind = FieldKind::Raw;
}

impl Validate for UploadedFile {
    fn validate(&self, _: &mut Checker<'_>) {}
}

impl Validate for UploadStream {
    fn validate(&self, _: &mut Checker<'_>) {}
}

impl Validate for RawBody {
    fn validate(&self, _: &mut Checker<'_>) {}
}

fn binary() -> Schema {
    json_schema!({ "type": "string", "format": "binary" })
}

macro_rules! binary_schema {
    ($($name:ident),*) => {$(
        impl JsonSchema for $name {
            fn inline_schema() -> bool {
                true
            }

            fn schema_name() -> Cow<'static, str> {
                stringify!($name).into()
            }

            fn json_schema(_: &mut SchemaGenerator) -> Schema {
                binary()
            }
        }
    )*};
}

binary_schema!(UploadedFile, UploadStream, RawBody);

// serde carries only plain data, so binding hands these over beside it, and takes them back
// from a serialized request the same way in the test helper.
pub(crate) const HANDOVER: &str = "$hworks::upload";

pub(crate) enum Attachment {
    File(UploadedFile),
    Stream(UploadStream),
    Raw(RawBody),
}

thread_local! {
    static HANDED: Cell<Option<Attachment>> = const { Cell::new(None) };
    static WRITTEN: RefCell<Option<Vec<UploadedFile>>> = const { RefCell::new(None) };
}

pub(crate) fn hand_over<'de, V: Visitor<'de>, E: de::Error>(
    attachment: Attachment,
    visitor: V,
) -> Result<V::Value, E> {
    HANDED.set(Some(attachment));
    let value = visitor.visit_unit();
    HANDED.take();
    value
}

fn receive<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Attachment, D::Error> {
    struct Receive;

    impl Visitor<'_> for Receive {
        type Value = Attachment;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a file of a form")
        }

        fn visit_unit<E: de::Error>(self) -> Result<Attachment, E> {
            HANDED.take().ok_or_else(|| E::custom("not a file"))
        }
    }

    deserializer.deserialize_newtype_struct(HANDOVER, Receive)
}

impl<'de> Deserialize<'de> for UploadedFile {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match receive(deserializer)? {
            Attachment::File(file) => Ok(file),
            _ => Err(de::Error::custom("not a file")),
        }
    }
}

impl<'de> Deserialize<'de> for UploadStream {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match receive(deserializer)? {
            Attachment::Stream(stream) => Ok(stream),
            _ => Err(de::Error::custom("not an upload stream")),
        }
    }
}

impl<'de> Deserialize<'de> for RawBody {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match receive(deserializer)? {
            Attachment::Raw(body) => Ok(body),
            _ => Err(de::Error::custom("not a raw body")),
        }
    }
}

// The files met while `write` runs are kept aside, and a number stands for each in its output.
pub(crate) fn set_aside<T>(write: impl FnOnce() -> T) -> (T, Vec<UploadedFile>) {
    WRITTEN.set(Some(Vec::new()));
    let value = write();
    (value, WRITTEN.take().unwrap_or_default())
}

impl Serialize for UploadedFile {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let number = WRITTEN.with_borrow_mut(|files| {
            files.as_mut().map(|files| {
                files.push(self.clone());
                files.len() - 1
            })
        });
        if let Some(number) = number {
            return serializer.serialize_u64(number as u64);
        }
        let mut out = serializer.serialize_struct("UploadedFile", 3)?;
        out.serialize_field("file_name", &self.file_name)?;
        out.serialize_field("content_type", &self.content_type)?;
        out.serialize_field("len", &self.len())?;
        out.end()
    }
}

impl Serialize for UploadStream {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.0 {
            Source::Held(files) => serializer.collect_seq(files),
            Source::Received(_) => serializer.serialize_unit(),
        }
    }
}

// Set aside as a file without a name.
impl Serialize for RawBody {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.held() {
            Some(bytes) => UploadedFile::new("", self.content_type(), bytes).serialize(serializer),
            None => serializer.serialize_unit(),
        }
    }
}
