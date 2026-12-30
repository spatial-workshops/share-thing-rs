use std::fmt;

use base64::{Engine, prelude::BASE64_STANDARD};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};

use crate::PeerAddress;

/// A UUID, written in capitals as Swift does.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Id(uuid::Uuid);

impl Id {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4())
    }

    pub fn parse(text: &str) -> Option<Self> {
        uuid::Uuid::try_parse(text).ok().map(Self)
    }

    pub(crate) fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(uuid::Uuid::from_bytes(bytes))
    }

    pub(crate) fn bytes(&self) -> [u8; 16] {
        *self.0.as_bytes()
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:X}", self.0.hyphenated())
    }
}

impl fmt::Debug for Id {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Serialize for Id {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Id {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| D::Error::custom("not a UUID"))
    }
}

/// Bytes, written as Base64 as Swift does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Data(pub Vec<u8>);

impl Serialize for Data {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&BASE64_STANDARD.encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for Data {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        BASE64_STANDARD.decode(text).map(Self).map_err(D::Error::custom)
    }
}

/// Seconds since the start of 2001, as Swift counts them.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct Timestamp(f64);

impl Timestamp {
    const UNIX_OFFSET: f64 = 978_307_200.0;

    pub fn now() -> Self {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        Self(now.as_secs_f64() - Self::UNIX_OFFSET)
    }

    pub fn unix_seconds(&self) -> f64 {
        self.0 + Self::UNIX_OFFSET
    }

    pub fn seconds_since(&self, other: Timestamp) -> f64 {
        self.0 - other.0
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Contact {
    pub id: Id,
    pub name: String,
    pub address: PeerAddress,
    /// The collaborator's public key. None until the first successful connection, then never changes.
    #[serde(rename = "peerID", default, skip_serializing_if = "Option::is_none")]
    pub peer_id: Option<String>,
    /// The address they last connected from. A fallback for when `address` stops working.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<PeerAddress>,
    #[serde(default)]
    pub has_unread: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInfo {
    pub name: String,
    pub size: i64,
}

// Swift writes the unnamed values of an enum case as `_0`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MessageBody {
    Text {
        #[serde(rename = "_0")]
        text: String,
    },
    File {
        #[serde(rename = "_0")]
        info: FileInfo,
    },
}

impl MessageBody {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }
}

/// Says which entries were sent together, and in which order. Text and files are stored and delivered one by one,
/// but people see what was sent together as one message, and edit and delete it as one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagePart {
    pub(crate) message: Id,
    /// The text comes before the files. Can be negative, because text can be added to a file later.
    pub(crate) index: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MessageState {
    /// Mine: not delivered yet. Theirs: the file has not fully arrived.
    Waiting {},
    Complete {},
    Failed {
        #[serde(rename = "_0")]
        reason: String,
    },
}

impl MessageState {
    pub const WAITING: Self = Self::Waiting {};
    pub const COMPLETE: Self = Self::Complete {};
}

/// One text or file in a conversation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessage {
    pub id: Id,
    /// A logical clock. Sorting by it gives both sides the same order, even if their clocks disagree.
    pub order: i64,
    pub sent_at: Timestamp,
    pub is_mine: bool,
    pub body: MessageBody,
    pub state: MessageState,
    /// None if nothing else was sent with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) part: Option<MessagePart>,
    /// How often it was edited. None if never.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) revision: Option<i64>,
    /// Mine: whether they have an earlier revision, so that only an edit is waiting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_earlier_delivery: Option<bool>,
}

impl ChatMessage {
    pub fn is_edited(&self) -> bool {
        self.revision.unwrap_or(0) > 0
    }

    /// The same for everything that was sent together.
    pub fn message_id(&self) -> Id {
        self.part.map_or(self.id, |part| part.message)
    }

    pub(crate) fn sort_key(&self) -> (i64, Id, i64, Id) {
        (self.order, self.message_id(), self.part.map_or(0, |part| part.index), self.id)
    }
}

/// Someone who connected to us and is not a collaborator yet.
#[derive(Clone, Debug, PartialEq)]
pub struct ConnectionRequest {
    pub peer_id: String,
    pub name: String,
    pub address: PeerAddress,
    pub(crate) last_seen: Option<PeerAddress>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub enum ContactStatus {
    #[default]
    Offline,
    Online,
    /// Connected, but they have not accepted us yet.
    AwaitingApproval,
    Declined,
    Problem(String),
}

/// Another computer on the network that runs ShareThing and says so.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct NearbyComputer {
    pub name: String,
    pub address: PeerAddress,
}

/// Something that went wrong, in words for the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareError(pub String);

impl ShareError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for ShareError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ShareError {}

impl From<std::io::Error> for ShareError {
    fn from(error: std::io::Error) -> Self {
        Self(error.to_string())
    }
}
