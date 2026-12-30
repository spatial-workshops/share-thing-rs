use chacha20poly1305::{ChaCha20Poly1305, Key, KeyInit, Nonce, aead::Aead};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::models::{Data, Id, MessageBody, MessagePart, ShareError, Timestamp};

pub(crate) fn random_key() -> [u8; 32] {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).expect("Linux always has random numbers");
    bytes
}

/// The first thing each side sends, in the clear.
#[derive(Serialize, Deserialize)]
pub(crate) struct Hello {
    pub version: i64,
    pub identity: Data,
    pub ephemeral: Data,
}

impl Hello {
    pub const CURRENT_VERSION: i64 = 1;
}

/// The first encrypted thing each side sends. Proves ownership of `Hello::identity`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Introduction {
    pub signature: Data,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_name: Option<String>,
    pub port: u16,
    /// None from versions that can't change messages after they were sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features: Option<Vec<String>>,
}

impl Introduction {
    /// Understands `Frame::Delete`, and messages that come again with a higher revision.
    pub const CHANGES: &str = "changes";
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WireMessage {
    pub id: Id,
    pub order: i64,
    pub sent_at: Timestamp,
    pub body: MessageBody,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<MessagePart>,
    /// An edited message is sent again with a higher revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Access {
    Granted,
    Pending,
    Declined,
}

/// Everything sent after the handshake, apart from file contents.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Frame {
    Access {
        #[serde(rename = "_0")]
        access: Access,
    },
    Message {
        #[serde(rename = "_0")]
        message: WireMessage,
    },
    /// The message (and its file, if any) is safely stored.
    Ack {
        #[serde(rename = "_0")]
        id: Id,
    },
    /// Ready to receive this file's contents.
    Want {
        #[serde(rename = "_0")]
        id: Id,
    },
    Reject {
        #[serde(rename = "_0")]
        id: Id,
        reason: String,
    },
    FileEnd {
        #[serde(rename = "_0")]
        id: Id,
        sha256: Data,
    },
    /// Remove these messages of mine. Only for those who understand `Introduction::CHANGES`.
    Delete {
        #[serde(rename = "_0")]
        ids: Vec<Id>,
    },
    /// They are gone, or were never here.
    Deleted {
        #[serde(rename = "_0")]
        ids: Vec<Id>,
    },
    Ping {},
}

pub(crate) enum Packet {
    Frame(Frame),
    Chunk(Id, Vec<u8>),
}

impl Packet {
    pub fn encoded(&self) -> Vec<u8> {
        match self {
            Packet::Frame(frame) => {
                let mut data = vec![0];
                serde_json::to_writer(&mut data, frame).expect("frames can always be written");
                data
            }
            Packet::Chunk(id, bytes) => {
                let mut data = Vec::with_capacity(17 + bytes.len());
                data.push(1);
                data.extend(id.bytes());
                data.extend(bytes);
                data
            }
        }
    }

    pub fn decode(data: &[u8]) -> Result<Self, ShareError> {
        let packet = match data {
            [0, json @ ..] => serde_json::from_slice(json).ok().map(Packet::Frame),
            [1, rest @ ..] => {
                rest.split_first_chunk::<16>().map(|(id, bytes)| Packet::Chunk(Id::from_bytes(*id), bytes.to_vec()))
            }
            _ => None,
        };
        packet.ok_or_else(|| ShareError::new("Received data this version doesn't understand."))
    }
}

/// This computer's long-term key pair. The public half is its peer ID.
pub(crate) struct Identity(SigningKey);

impl Identity {
    pub fn generate() -> Self {
        Self::from_bytes(&random_key())
    }

    pub fn from_bytes(bytes: &[u8; 32]) -> Self {
        Self(SigningKey::from_bytes(bytes))
    }

    pub fn private_bytes(&self) -> [u8; 32] {
        self.0.to_bytes()
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.0.verifying_key().to_bytes()
    }

    pub fn peer_id(&self) -> String {
        peer_id(&self.public_key())
    }
}

pub(crate) fn peer_id(public_key: &[u8]) -> String {
    public_key.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    Dialer,
    Listener,
}

impl Role {
    pub fn other(self) -> Self {
        match self {
            Role::Dialer => Role::Listener,
            Role::Listener => Role::Dialer,
        }
    }

    fn name(self) -> &'static [u8] {
        match self {
            Role::Dialer => b"dialer",
            Role::Listener => b"listener",
        }
    }
}

/// What two `Hello`s agree on.
///
/// Both sides exchange one-time X25519 keys, derive one ChaCha20-Poly1305 key per direction,
/// and then sign a hash of both hellos with their identity key. Someone in the middle can't
/// produce that signature, and past traffic stays private if an identity key leaks later.
pub(crate) struct SecureChannel {
    transcript: [u8; 32],
    role: Role,
    pub sender: Sealer,
    pub receiver: Opener,
}

impl SecureChannel {
    /// `mine` and `theirs` are the encoded hellos, exactly as they went over the wire.
    pub fn new(
        role: Role,
        ephemeral: StaticSecret,
        their_ephemeral: &[u8],
        mine: &[u8],
        theirs: &[u8],
    ) -> Result<Self, ShareError> {
        let damaged = || ShareError::new("Their identity could not be verified.");
        let mut hash = Sha256::new();
        hash.update(b"ShareThing handshake 1");
        for hello in if role == Role::Dialer { [mine, theirs] } else { [theirs, mine] } {
            hash.update((hello.len() as u32).to_be_bytes());
            hash.update(hello);
        }
        let transcript: [u8; 32] = hash.finalize().into();
        let their_ephemeral: [u8; 32] = their_ephemeral.try_into().map_err(|_| damaged())?;
        let secret = ephemeral.diffie_hellman(&PublicKey::from(their_ephemeral));
        if !secret.was_contributory() {
            return Err(damaged());
        }
        let hkdf = Hkdf::<Sha256>::new(Some(&transcript), secret.as_bytes());
        let cipher = |sender: Role| {
            let mut key = [0; 32];
            hkdf.expand(sender.name(), &mut key).expect("32 bytes is a valid length");
            ChaCha20Poly1305::new(&Key::from(key))
        };
        Ok(Self {
            transcript,
            role,
            sender: Sealer { cipher: cipher(role), count: 0 },
            receiver: Opener { cipher: cipher(role.other()), count: 0 },
        })
    }

    fn signed(&self, role: Role) -> Vec<u8> {
        [&self.transcript, role.name()].concat()
    }

    pub fn signature(&self, identity: &Identity) -> Vec<u8> {
        identity.0.sign(&self.signed(self.role)).to_bytes().to_vec()
    }

    pub fn is_valid(&self, signature: &[u8], public_key: &[u8]) -> bool {
        let Ok(public_key) = public_key.try_into() else { return false };
        let Ok(key) = VerifyingKey::from_bytes(public_key) else { return false };
        let Ok(signature) = Signature::from_slice(signature) else { return false };
        key.verify_strict(&self.signed(self.role.other()), &signature).is_ok()
    }
}

/// The sending half of a channel.
pub(crate) struct Sealer {
    cipher: ChaCha20Poly1305,
    count: u64,
}

impl Sealer {
    pub fn seal(&mut self, plain: &[u8]) -> Vec<u8> {
        let sealed = self.cipher.encrypt(&nonce(self.count), plain).expect("packets are far below the limit");
        self.count += 1;
        sealed
    }
}

/// The receiving half of a channel.
pub(crate) struct Opener {
    cipher: ChaCha20Poly1305,
    count: u64,
}

impl Opener {
    pub fn open(&mut self, sealed: &[u8]) -> Result<Vec<u8>, ShareError> {
        let plain = self
            .cipher
            .decrypt(&nonce(self.count), sealed)
            .map_err(|_| ShareError::new("Received a damaged message."))?;
        self.count += 1;
        Ok(plain)
    }
}

fn nonce(count: u64) -> Nonce {
    let mut bytes = [0; 12];
    bytes[4..].copy_from_slice(&count.to_be_bytes());
    Nonce::from(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{ChatMessage, FileInfo, MessageState};

    fn pair(tamper: bool) -> (SecureChannel, SecureChannel) {
        let (a, b) = (StaticSecret::from(random_key()), StaticSecret::from(random_key()));
        let (public_a, public_b) = (PublicKey::from(&a), PublicKey::from(&b));
        (
            SecureChannel::new(Role::Dialer, a, public_b.as_bytes(), b"a", b"b").unwrap(),
            SecureChannel::new(Role::Listener, b, public_a.as_bytes(), b"b", if tamper { b"x" } else { b"a" }).unwrap(),
        )
    }

    #[test]
    fn carries_messages_both_ways() {
        let (mut a, mut b) = pair(false);
        for text in ["one", "two", ""] {
            assert_eq!(b.receiver.open(&a.sender.seal(text.as_bytes())).unwrap(), text.as_bytes());
            assert_eq!(a.receiver.open(&b.sender.seal(text.as_bytes())).unwrap(), text.as_bytes());
        }
    }

    #[test]
    fn rejects_changed_replayed_and_reflected_data() {
        let (mut a, mut b) = pair(false);
        let sealed = a.sender.seal(b"hello");
        let mut changed = sealed.clone();
        changed[0] ^= 1;
        assert!(b.receiver.open(&changed).is_err());
        assert!(a.receiver.open(&sealed).is_err());
        assert_eq!(b.receiver.open(&sealed).unwrap(), b"hello");
        assert!(b.receiver.open(&sealed).is_err());
        assert!(b.receiver.open(b"short").is_err());
    }

    #[test]
    fn signature_covers_the_handshake_and_role() {
        let identity = Identity::generate();
        let key = identity.public_key();
        let (a, b) = pair(false);
        let signature = a.signature(&identity);
        assert!(b.is_valid(&signature, &key));
        assert!(!b.is_valid(&signature, &Identity::generate().public_key()));
        assert!(!a.is_valid(&signature, &key));
        assert!(!pair(true).1.is_valid(&signature, &key));
    }

    #[test]
    fn refuses_a_key_that_gives_no_secret() {
        assert!(SecureChannel::new(Role::Dialer, StaticSecret::from(random_key()), &[0; 32], b"a", b"b").is_err());
    }

    const ID: &str = "99999999-2222-3333-4444-5555555555AB";

    /// The JSON that Swift writes for each frame.
    #[test]
    fn writes_what_swift_writes() {
        let id = Id::parse(ID).unwrap();
        let message = WireMessage {
            id,
            order: 3,
            sent_at: serde_json::from_str("788000000.5").unwrap(),
            body: MessageBody::text("Hi"),
            part: Some(MessagePart { message: id, index: -1 }),
            revision: Some(2),
        };
        let file = WireMessage {
            body: MessageBody::File { info: FileInfo { name: "a.txt".into(), size: 4 } },
            part: None,
            revision: None,
            ..message.clone()
        };
        for (frame, json) in [
            (Frame::Access { access: Access::Granted }, r#"{"access":{"_0":"granted"}}"#.to_owned()),
            (
                Frame::Message { message },
                format!(
                    r#"{{"message":{{"_0":{{"id":"{ID}","order":3,"sentAt":788000000.5,"body":{{"text":{{"_0":"Hi"}}}},"part":{{"message":"{ID}","index":-1}},"revision":2}}}}}}"#
                ),
            ),
            (
                Frame::Message { message: file },
                format!(
                    r#"{{"message":{{"_0":{{"id":"{ID}","order":3,"sentAt":788000000.5,"body":{{"file":{{"_0":{{"name":"a.txt","size":4}}}}}}}}}}}}"#
                ),
            ),
            (Frame::Ack { id }, format!(r#"{{"ack":{{"_0":"{ID}"}}}}"#)),
            (Frame::Want { id }, format!(r#"{{"want":{{"_0":"{ID}"}}}}"#)),
            (Frame::Reject { id, reason: "No".into() }, format!(r#"{{"reject":{{"_0":"{ID}","reason":"No"}}}}"#)),
            (
                Frame::FileEnd { id, sha256: Data(vec![255, 239]) },
                format!(r#"{{"fileEnd":{{"_0":"{ID}","sha256":"/+8="}}}}"#),
            ),
            (Frame::Delete { ids: vec![id] }, format!(r#"{{"delete":{{"_0":["{ID}"]}}}}"#)),
            (Frame::Deleted { ids: vec![id] }, format!(r#"{{"deleted":{{"_0":["{ID}"]}}}}"#)),
            (Frame::Ping {}, r#"{"ping":{}}"#.to_owned()),
        ] {
            assert_eq!(serde_json::to_string(&frame).unwrap(), json);
            // Swift escapes slashes.
            assert_eq!(serde_json::from_str::<Frame>(&json.replace('/', r"\/")).unwrap(), frame);
        }
    }

    /// What versions before editing saved and sent.
    #[test]
    fn reads_messages_from_earlier_versions() {
        let saved = format!(
            r#"{{"id":"{ID}","order":3,"sentAt":788000000,"isMine":true,"body":{{"text":{{"_0":"Hi"}}}},"state":{{"waiting":{{}}}}}}"#
        );
        let message: ChatMessage = serde_json::from_str(&saved).unwrap();
        assert!(message.body == MessageBody::text("Hi") && !message.is_edited() && message.message_id() == message.id);
        assert_eq!(message.state, MessageState::WAITING);
        let introduction: Introduction = serde_json::from_str(r#"{"signature":"","name":"Ben","port":9999}"#).unwrap();
        assert!(introduction.features.is_none());
    }

    #[test]
    fn chunks_survive_the_trip() {
        let id = Id::new();
        let Packet::Chunk(other, bytes) = Packet::decode(&Packet::Chunk(id, vec![1, 2]).encoded()).unwrap() else {
            panic!("not a chunk")
        };
        assert!(other == id && bytes == [1, 2]);
        assert!(
            Packet::decode(&[1, 2, 3]).is_err() && Packet::decode(&[]).is_err() && Packet::decode(b"\0{}").is_err()
        );
    }
}
