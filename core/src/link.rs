use std::{
    collections::HashMap,
    future::Future,
    io::ErrorKind,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::mpsc,
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use x25519_dalek::{PublicKey, StaticSecret};

use crate::{
    PeerAddress,
    incoming::IncomingFile,
    models::{Data, Id, MessageBody, ShareError},
    wire::{Frame, Hello, Identity, Introduction, Opener, Packet, Role, Sealer, SecureChannel, peer_id, random_key},
};

/// What the other side told us about itself. `id` is proven by the handshake; the rest is only claimed.
pub(crate) struct RemotePeer {
    pub id: String,
    pub name: String,
    pub host_name: Option<String>,
    pub port: u16,
    /// The IP address the connection really came from or went to.
    pub ip_address: Option<String>,
    /// Whether it can edit and delete messages that it already has.
    pub accepts_changes: bool,
}

/// What we tell the other side about ourselves.
#[derive(Clone)]
pub(crate) struct Profile {
    pub identity: Arc<Identity>,
    pub name: String,
    pub host_name: Option<String>,
    pub port: u16,
}

pub(crate) enum LinkError {
    /// They can't be reached right now.
    Unreachable,
    /// Something that the user should know about.
    Problem(ShareError),
}

impl From<ShareError> for LinkError {
    fn from(error: ShareError) -> Self {
        Self::Problem(error)
    }
}

impl From<std::io::Error> for LinkError {
    fn from(_: std::io::Error) -> Self {
        Self::Unreachable
    }
}

/// Learns what arrives on a link. Nothing here may wait.
pub(crate) trait Delegate: Send + Sync {
    /// Returns where to store the file when `frame` announces one that should be received.
    fn received(&self, link: &Link, frame: Frame) -> Option<PathBuf>;
    fn file_progress(&self, link: &Link, id: Id, progress: f64);
    fn file_finished(&self, link: &Link, id: Id);
    fn file_failed(&self, link: &Link, id: Id, reason: &str);
}

const CHUNK_SIZE: usize = 256 * 1024;
const MAXIMUM_PACKET: usize = 4 * 1024 * 1024;
const MAXIMUM_HANDSHAKE_PACKET: usize = 4096;
const MAXIMUM_INCOMING_FILES: usize = 64;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// The sending side of one encrypted TCP connection to another computer. Copies are the same connection.
#[derive(Clone)]
pub(crate) struct Link {
    id: u64,
    pub role: Role,
    frames: mpsc::UnboundedSender<Frame>,
    /// Holds little, which is what keeps a large file from being read into memory at once.
    files: mpsc::Sender<Packet>,
    closed: CancellationToken,
    last_heard: Arc<Mutex<Instant>>,
}

impl PartialEq for Link {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Link {
    pub fn close(&self) {
        self.closed.cancel();
    }

    pub fn idle_time(&self) -> Duration {
        self.last_heard.lock().unwrap().elapsed()
    }

    /// Queues a frame without waiting for it to leave. Frames go out in the order they are posted.
    pub fn post(&self, frame: Frame) {
        let _ = self.frames.send(frame);
    }

    /// Sends a file's contents. Other frames can go out between its chunks.
    pub async fn send_file(
        &self,
        id: Id,
        path: &Path,
        cancelled: &CancellationToken,
        progress: impl Fn(f64),
    ) -> Result<(), SendFileError> {
        let unreadable = |_| SendFileError::Unreadable;
        let mut file = tokio::fs::File::open(path).await.map_err(unreadable)?;
        let size = file.metadata().await.map_err(unreadable)?.len().max(1);
        let mut hash = Sha256::new();
        let mut sent = 0;
        let mut reported = Instant::now();
        loop {
            let mut bytes = Vec::with_capacity(CHUNK_SIZE);
            (&mut file).take(CHUNK_SIZE as u64).read_to_end(&mut bytes).await.map_err(unreadable)?;
            let is_end = bytes.is_empty();
            sent += bytes.len();
            let packet = if is_end {
                Packet::Frame(Frame::FileEnd { id, sha256: Data(hash.finalize_reset().to_vec()) })
            } else {
                hash.update(&bytes);
                Packet::Chunk(id, bytes)
            };
            tokio::select! {
                result = self.files.send(packet) => result.map_err(|_| SendFileError::Interrupted)?,
                _ = cancelled.cancelled() => return Err(SendFileError::Interrupted),
            }
            if is_end {
                return Ok(());
            }
            if reported.elapsed() > PROGRESS_INTERVAL {
                reported = Instant::now();
                progress(sent as f64 / size as f64);
            }
        }
    }
}

pub(crate) enum SendFileError {
    Unreadable,
    /// The connection ended, or the message was deleted.
    Interrupted,
}

/// A connection that has been agreed on, before anything is received on it.
pub(crate) struct OpenLink {
    pub link: Link,
    pub remote: RemotePeer,
    receiver: Receiver,
}

/// Connects to an address and agrees on encryption.
pub(crate) async fn dial(
    address: &PeerAddress,
    profile: Profile,
    closed: CancellationToken,
    limit: Duration,
) -> Result<OpenLink, LinkError> {
    let dialed = async {
        let stream = connect(address).await?;
        handshake(stream, Role::Dialer, profile, closed.clone()).await
    };
    tokio::select! {
        result = timeout(limit, dialed) => result.unwrap_or(Err(LinkError::Unreachable)),
        _ = closed.cancelled() => Err(LinkError::Unreachable),
    }
}

/// Agrees on encryption with someone who connected to us.
pub(crate) async fn answer(
    stream: TcpStream,
    profile: Profile,
    closed: CancellationToken,
    limit: Duration,
) -> Result<OpenLink, LinkError> {
    tokio::select! {
        result = timeout(limit, handshake(stream, Role::Listener, profile, closed.clone())) =>
            result.unwrap_or(Err(LinkError::Unreachable)),
        _ = closed.cancelled() => Err(LinkError::Unreachable),
    }
}

/// Bonjour names are looked up with Avahi. The system can often do that too, depending on how it is set up,
/// so it gets a chance if Avahi doesn't answer quickly.
async fn connect(address: &PeerAddress) -> std::io::Result<TcpStream> {
    let (host, port) = (address.host.as_str(), address.port);
    let system = TcpStream::connect((host, port));
    #[cfg(target_os = "linux")]
    if host.to_lowercase().ends_with(".local") {
        use crate::avahi::{Family, resolve};
        type Attempt<'a> = Pin<Box<dyn Future<Output = std::io::Result<TcpStream>> + Send + 'a>>;
        let through_avahi = |family, delay| async move {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            let ip = resolve(host, family).await.map_err(std::io::Error::other)?;
            TcpStream::connect((ip.as_str(), port)).await
        };
        let attempts: [Attempt; 3] = [
            Box::pin(through_avahi(Family::V4, 0)),
            Box::pin(through_avahi(Family::V6, 500)),
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(1000)).await;
                system.await
            }),
        ];
        return futures_util::future::select_ok(attempts).await.map(|(stream, _)| stream);
    }
    system.await
}

async fn handshake(
    stream: TcpStream,
    role: Role,
    profile: Profile,
    closed: CancellationToken,
) -> Result<OpenLink, LinkError> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    let _ = stream.set_nodelay(true);
    let ip_address = stream.peer_addr().ok().map(|address| match address {
        // A listener for both kinds of addresses sees IPv4 as a part of IPv6.
        std::net::SocketAddr::V6(v6) if v6.ip().to_ipv4_mapped().is_none() && v6.scope_id() != 0 => {
            let scope = v6.scope_id();
            format!("{}%{}", v6.ip(), interface_name(scope).unwrap_or_else(|| scope.to_string()))
        }
        _ => address.ip().to_canonical().to_string(),
    });
    let (mut reader, mut writer) = stream.into_split();

    let ephemeral = StaticSecret::from(random_key());
    let mine = serde_json::to_vec(&Hello {
        version: Hello::CURRENT_VERSION,
        identity: Data(profile.identity.public_key().to_vec()),
        ephemeral: Data(PublicKey::from(&ephemeral).as_bytes().to_vec()),
    })
    .expect("a hello can always be written");
    write_packet(&mut writer, &mine).await?;
    let theirs = read_packet(&mut reader, MAXIMUM_HANDSHAKE_PACKET).await?;
    let not_us = |_| ShareError::new("Something other than ShareThing answered.");
    let hello: Hello = serde_json::from_slice(&theirs).map_err(not_us)?;
    if hello.version != Hello::CURRENT_VERSION {
        return Err(ShareError::new("They have a different version of ShareThing.").into());
    }

    let mut channel = SecureChannel::new(role, ephemeral, &hello.ephemeral.0, &mine, &theirs)?;
    let introduction = Introduction {
        signature: Data(channel.signature(&profile.identity)),
        name: profile.name.chars().take(100).collect(),
        host_name: profile.host_name,
        port: profile.port,
        features: Some(vec![Introduction::CHANGES.to_owned()]),
    };
    let introduction = serde_json::to_vec(&introduction).expect("an introduction can always be written");
    write_packet(&mut writer, &channel.sender.seal(&introduction)).await?;
    let reply = channel.receiver.open(&read_packet(&mut reader, MAXIMUM_HANDSHAKE_PACKET).await?)?;
    let theirs: Introduction = serde_json::from_slice(&reply).map_err(not_us)?;
    if !channel.is_valid(&theirs.signature.0, &hello.identity.0) {
        return Err(ShareError::new("Their identity could not be verified.").into());
    }

    let (frames, frame_queue) = mpsc::unbounded_channel();
    let (files, file_queue) = mpsc::channel(1);
    let last_heard = Arc::new(Mutex::new(Instant::now()));
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let link = Link { id, role, frames, files, closed: closed.clone(), last_heard };
    tokio::spawn(send(writer, channel.sender, frame_queue, file_queue, closed));
    Ok(OpenLink {
        link,
        remote: RemotePeer {
            id: peer_id(&hello.identity.0),
            name: theirs.name,
            host_name: theirs.host_name,
            port: theirs.port,
            ip_address,
            accepts_changes: theirs.features.is_some_and(|f| f.iter().any(|f| f == Introduction::CHANGES)),
        },
        receiver: Receiver { reader, opener: channel.receiver, incoming: HashMap::new(), reported: Instant::now() },
    })
}

#[cfg(target_os = "linux")]
pub(crate) fn interface_name(index: u32) -> Option<String> {
    let entries = std::fs::read_dir("/sys/class/net").ok()?;
    entries.flatten().find_map(|entry| {
        let found = std::fs::read_to_string(entry.path().join("ifindex")).ok()?;
        (found.trim() == index.to_string()).then(|| entry.file_name().to_string_lossy().into_owned())
    })
}

#[cfg(not(target_os = "linux"))]
fn interface_name(_: u32) -> Option<String> {
    None
}

/// Sends what is queued until the link closes. Frames go before chunks of files.
async fn send(
    mut writer: OwnedWriteHalf,
    mut sealer: Sealer,
    mut frames: mpsc::UnboundedReceiver<Frame>,
    mut files: mpsc::Receiver<Packet>,
    closed: CancellationToken,
) {
    let sending = async {
        loop {
            let packet = tokio::select! {
                biased;
                Some(frame) = frames.recv() => Packet::Frame(frame),
                Some(packet) = files.recv() => packet,
                else => return,
            };
            if write_packet(&mut writer, &sealer.seal(&packet.encoded())).await.is_err() {
                return;
            }
        }
    };
    tokio::select! {
        _ = sending => closed.cancel(),
        _ = closed.cancelled() => {}
    }
}

async fn write_packet(writer: &mut OwnedWriteHalf, data: &[u8]) -> std::io::Result<()> {
    let mut packet = Vec::with_capacity(data.len() + 4);
    packet.extend((data.len() as u32).to_be_bytes());
    packet.extend(data);
    writer.write_all(&packet).await
}

async fn read_packet(reader: &mut OwnedReadHalf, limit: usize) -> std::io::Result<Vec<u8>> {
    let length = reader.read_u32().await? as usize;
    if length == 0 || length > limit {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; length];
    reader.read_exact(&mut data).await?;
    Ok(data)
}

struct Receiver {
    reader: OwnedReadHalf,
    opener: Opener,
    incoming: HashMap<Id, IncomingFile>,
    reported: Instant,
}

impl OpenLink {
    /// Handles everything the other side sends. Returns when the connection ends.
    pub async fn run(mut self, delegate: &dyn Delegate) {
        let link = self.link;
        let receiving = async {
            // Any error ends the connection. The node reconnects and resends what wasn't acknowledged.
            while let Ok(sealed) = read_packet(&mut self.receiver.reader, MAXIMUM_PACKET).await {
                let Ok(plain) = self.receiver.opener.open(&sealed) else { break };
                *link.last_heard.lock().unwrap() = Instant::now();
                let Ok(packet) = Packet::decode(&plain) else { break };
                self.receiver.handle(packet, &link, delegate);
            }
        };
        tokio::select! {
            _ = receiving => link.close(),
            _ = link.closed.cancelled() => {}
        }
    }
}

impl Receiver {
    fn handle(&mut self, packet: Packet, link: &Link, delegate: &dyn Delegate) {
        match packet {
            Packet::Chunk(id, bytes) => {
                let Some(file) = self.incoming.get_mut(&id) else { return };
                if let Err(error) = file.append(&bytes) {
                    return self.fail(id, error, link, delegate);
                }
                if self.reported.elapsed() > PROGRESS_INTERVAL {
                    self.reported = Instant::now();
                    delegate.file_progress(link, id, file.received as f64 / file.size.max(1) as f64);
                }
            }
            Packet::Frame(Frame::FileEnd { id, sha256 }) => {
                let Some(file) = self.incoming.get_mut(&id) else { return };
                if let Err(error) = file.finish(&sha256.0) {
                    return self.fail(id, error, link, delegate);
                }
                self.incoming.remove(&id);
                delegate.file_finished(link, id);
            }
            Packet::Frame(Frame::Delete { ids }) => {
                // What still arrives of these files is ignored.
                for id in &ids {
                    self.incoming.remove(id);
                }
                delegate.received(link, Frame::Delete { ids });
            }
            Packet::Frame(frame) => {
                let file = match &frame {
                    Frame::Message { message } => match &message.body {
                        MessageBody::File { info } => Some((message.id, info.size)),
                        MessageBody::Text { .. } => None,
                    },
                    _ => None,
                };
                let Some(destination) = delegate.received(link, frame) else { return };
                let Some((id, size)) = file else { return };
                self.incoming.remove(&id);
                let file = if self.incoming.len() < MAXIMUM_INCOMING_FILES {
                    IncomingFile::create(size, destination)
                } else {
                    Err(ShareError::new("Too many files at once."))
                };
                match file {
                    Ok(file) => {
                        self.incoming.insert(id, file);
                        link.post(Frame::Want { id });
                    }
                    Err(error) => self.fail(id, error, link, delegate),
                }
            }
        }
    }

    fn fail(&mut self, id: Id, error: ShareError, link: &Link, delegate: &dyn Delegate) {
        self.incoming.remove(&id);
        link.post(Frame::Reject { id, reason: error.0.clone() });
        delegate.file_failed(link, id, &error.0);
    }
}
