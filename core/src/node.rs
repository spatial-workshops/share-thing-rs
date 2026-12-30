use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::Duration,
};

use socket2::{Domain, Protocol, SockRef, Socket, Type};
use tokio::{net::TcpListener, runtime::Handle, sync::mpsc, sync::watch};
use tokio_util::sync::CancellationToken;

use crate::{
    PeerAddress,
    filter::MessageFilter,
    link::{self, Delegate, Link, LinkError, OpenLink, Profile, RemotePeer, SendFileError},
    models::*,
    store::{SavedState, Store},
    wire::{Access, Frame, Identity, Role, WireMessage},
};

#[derive(Clone)]
pub struct Timing {
    pub tick: Duration,
    /// In ticks.
    pub ping_every: u64,
    pub idle_limit: Duration,
    pub connect_timeout: Duration,
    /// How many ticks to wait before dialing again, by number of failures.
    pub retry_ticks: Vec<u64>,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            tick: Duration::from_secs(1),
            ping_every: 5,
            idle_limit: Duration::from_secs(20),
            connect_timeout: Duration::from_secs(8),
            retry_ticks: vec![2, 3, 5, 10, 15],
        }
    }
}

/// What the user interface should know about.
#[derive(Clone, Debug)]
pub enum Event {
    /// Something that can be read from the node is different.
    Changed,
    /// A new message from a collaborator. Its file, if it has one, has arrived.
    Received(Arc<ChatMessage>, Contact),
    /// A collaborator deleted messages.
    Deleted(HashSet<Id>),
}

type Messages = Arc<Vec<Arc<ChatMessage>>>;

/// The app's model. Listens for collaborators, stays connected to them, and keeps both sides' history the same.
/// Copies are the same node.
#[derive(Clone)]
pub struct Node(Arc<Mutex<Core>>);

struct ActiveLink {
    link: Link,
    access: Access,
    accepts_changes: bool,
    /// Messages already sent on this connection, so they aren't sent twice, and which revision was sent.
    /// An edit waits until the revision before it is acknowledged, so an acknowledgment is always for this one.
    offered: HashMap<Id, i64>,
    /// Deletions already sent on this connection.
    offered_deletions: HashSet<Id>,
    /// Files they are ready to receive.
    files: VecDeque<Id>,
    /// The file that is being sent, and a way to stop it.
    sending: Option<(Id, CancellationToken)>,
}

#[derive(Default)]
struct Dialing {
    /// Closes the attempt that is being made. Only the attempt that has this token counts.
    attempt: Option<(u64, CancellationToken)>,
    failures: usize,
    next_tick: u64,
}

struct Core {
    me: Weak<Mutex<Core>>,
    runtime: Handle,
    store: Store,
    identity: Arc<Identity>,
    peer_id: String,
    timing: Timing,
    events: mpsc::UnboundedSender<Event>,

    display_name: String,
    port: u16,
    host_name: Option<String>,
    listening_port: watch::Sender<Option<u16>>,
    listener_problem: Option<String>,
    notice: Option<String>,
    contacts: Vec<Contact>,
    requests: Vec<ConnectionRequest>,
    nearby: Vec<NearbyComputer>,
    blocked: BTreeSet<String>,

    conversations: HashMap<Id, Messages>,
    statuses: HashMap<Id, ContactStatus>,
    progress: HashMap<Id, f64>,
    /// Counts everything that changes which messages there are or what they say, but not their state.
    versions: HashMap<Id, u64>,
    /// By contact ID: messages deleted here that the collaborator may still have.
    deletions: HashMap<Id, HashSet<Id>>,
    /// By `ChatMessage::message_id`. Files that were still being copied when their message was deleted don't join it.
    deleted_messages: HashSet<Id>,

    /// Set while the node is running.
    running: Option<CancellationToken>,
    listener: Option<Listening>,
    ticks: u64,
    attempts: u64,
    handshakes: usize,
    /// By peer ID.
    links: HashMap<String, ActiveLink>,
    /// By contact ID.
    dialing: HashMap<Id, Dialing>,
    /// The receiving end of our connection to ourselves, when the user added this computer as a collaborator.
    /// It answers like another computer would, so that everything sent comes back as a received copy.
    echo: Option<Link>,
}

// MARK: For the user interface

impl Node {
    pub const MAXIMUM_TEXT_BYTES: usize = 256 * 1024;

    /// `port` overrides the saved port. 0 picks any free one. `runtime` runs everything that takes time.
    pub fn open(
        folder: &Path,
        default_name: &str,
        port: Option<u16>,
        timing: Timing,
        runtime: Handle,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Event>), ShareError> {
        let store = Store::open(folder)?;
        let identity = Arc::new(store.load_identity()?);
        let saved = store.load_state()?.unwrap_or_else(|| SavedState {
            display_name: default_name.to_owned(),
            port: PeerAddress::DEFAULT_PORT,
            contacts: Vec::new(),
            blocked: BTreeSet::new(),
        });
        let (mut conversations, mut deletions) = (HashMap::new(), HashMap::new());
        for contact in saved.contacts.iter().map(|contact| contact.id) {
            let messages = store.load_conversation(contact)?;
            let deleted = store.load_deletions(contact)?;
            let count = messages.len();
            let kept: Vec<_> = messages.into_iter().filter(|message| !deleted.contains(&message.id)).collect();
            // The app stopped in the middle of deleting. Finish it.
            if kept.len() != count {
                store.rewrite_conversation(contact, &kept)?;
            }
            for id in &deleted {
                let _ = store.delete_file(contact, *id);
            }
            conversations.insert(contact, Arc::new(kept));
            deletions.insert(contact, deleted);
        }
        let (events, receiver) = mpsc::unbounded_channel();
        let core = Arc::new_cyclic(|me| {
            Mutex::new(Core {
                me: me.clone(),
                runtime,
                store,
                peer_id: identity.peer_id(),
                identity,
                timing,
                events,
                display_name: saved.display_name,
                port: port.unwrap_or(saved.port),
                host_name: None,
                listening_port: watch::Sender::new(None),
                listener_problem: None,
                notice: None,
                contacts: saved.contacts,
                requests: Vec::new(),
                nearby: Vec::new(),
                blocked: saved.blocked,
                conversations,
                statuses: HashMap::new(),
                progress: HashMap::new(),
                versions: HashMap::new(),
                deletions,
                deleted_messages: HashSet::new(),
                running: None,
                listener: None,
                ticks: 0,
                attempts: 0,
                handshakes: 0,
                links: HashMap::new(),
                dialing: HashMap::new(),
                echo: None,
            })
        });
        Ok((Self(core), receiver))
    }

    fn read(&self) -> MutexGuard<'_, Core> {
        self.0.lock().unwrap()
    }

    /// Does something that can change what the user interface shows.
    fn change<R>(&self, change: impl FnOnce(&mut Core) -> R) -> R {
        let mut core = self.read();
        let result = change(&mut core);
        core.changed();
        result
    }

    pub fn peer_id(&self) -> String {
        self.read().peer_id.clone()
    }

    pub fn contacts(&self) -> Vec<Contact> {
        self.read().contacts.clone()
    }

    pub fn requests(&self) -> Vec<ConnectionRequest> {
        self.read().requests.clone()
    }

    /// Computers that announce themselves and are not collaborators yet.
    pub fn nearby(&self) -> Vec<NearbyComputer> {
        let core = self.read();
        let is_known = |computer: &&NearbyComputer| core.contacts.iter().any(|c| c.address == computer.address);
        core.nearby.iter().filter(|computer| !is_known(computer)).cloned().collect()
    }

    pub fn display_name(&self) -> String {
        self.read().display_name.clone()
    }

    pub fn port(&self) -> u16 {
        self.read().port
    }

    /// The port actually in use. None while not listening.
    pub fn listening_port(&self) -> Option<u16> {
        *self.read().listening_port.borrow()
    }

    pub fn listener_problem(&self) -> Option<String> {
        self.read().listener_problem.clone()
    }

    /// This computer's name on the network, such as `mycomputer.local`. None if Avahi isn't running.
    pub fn host_name(&self) -> Option<String> {
        self.read().host_name.clone()
    }

    /// Something went wrong that the user should know about.
    pub fn notice(&self) -> Option<String> {
        self.read().notice.clone()
    }

    pub fn dismiss_notice(&self) {
        self.change(|core| core.notice = None);
    }

    pub fn messages(&self, contact: Id) -> Messages {
        self.read().messages(contact)
    }

    /// Changes whenever a message is added, edited, or deleted.
    pub fn version(&self, contact: Id) -> u64 {
        self.read().versions.get(&contact).copied().unwrap_or(0)
    }

    pub fn status(&self, contact: Id) -> ContactStatus {
        self.read().statuses.get(&contact).cloned().unwrap_or_default()
    }

    /// Whether their version of the app can edit and delete messages. None while they are not connected.
    pub fn accepts_changes(&self, contact: Id) -> Option<bool> {
        self.read().link_to(contact).map(|active| active.accepts_changes)
    }

    pub fn progress(&self, message: Id) -> Option<f64> {
        self.read().progress.get(&message).copied()
    }

    /// Where a message's file is stored. None if there is no file or it has not arrived yet.
    pub fn file(&self, message: &ChatMessage, contact: Id) -> Option<PathBuf> {
        self.read().store.file_of(message, contact)
    }

    /// The positions in `messages` of those that match a filter. Searches in the background, until the token
    /// is cancelled.
    pub async fn search(
        &self,
        filter: MessageFilter,
        messages: Messages,
        contact: Id,
        cancelled: CancellationToken,
    ) -> Option<Vec<usize>> {
        let (store, runtime) = {
            let core = self.read();
            (core.store.clone(), core.runtime.clone())
        };
        let search =
            move || filter.matches(&messages, |message| store.file_of(message, contact), || cancelled.is_cancelled());
        runtime.spawn_blocking(search).await.ok()?
    }

    pub fn start(&self) {
        let (running, tick, runtime) = {
            let mut core = self.read();
            if core.running.is_some() {
                return;
            }
            let running = CancellationToken::new();
            core.running = Some(running.clone());
            core.start_listening();
            (running, core.timing.tick, core.runtime.clone())
        };
        #[cfg(target_os = "linux")]
        {
            use crate::avahi::{Update, announce_and_browse};
            let port = self.read().listening_port.subscribe();
            let me = Arc::downgrade(&self.0);
            let updates = announce_and_browse(port, move |update| {
                let Some(node) = me.upgrade().map(Node) else { return };
                node.change(|core| match update {
                    Update::HostName(name) => core.host_name = name,
                    Update::Nearby(nearby) => core.nearby = nearby,
                });
            });
            runtime.spawn(running.clone().run_until_cancelled_owned(updates));
        }
        let me = Arc::downgrade(&self.0);
        runtime.spawn(running.run_until_cancelled_owned(async move {
            while let Some(node) = me.upgrade().map(Node) {
                node.read().tick();
                drop(node);
                tokio::time::sleep(tick).await;
            }
        }));
    }

    pub fn stop(&self) {
        self.change(|core| {
            core.listener = None;
            if let Some(running) = core.running.take() {
                running.cancel();
            }
            core.listening_port.send_replace(None);
            for (_, attempt) in core.dialing.values().filter_map(|dialing| dialing.attempt.as_ref()) {
                attempt.cancel();
            }
            for link in core.links.values().map(|active| &active.link).chain(&core.echo) {
                link.close();
            }
        });
    }

    pub fn add_contact(&self, name: &str, address: PeerAddress) -> Id {
        self.change(|core| {
            let id = Id::new();
            core.contacts.push(Contact {
                id,
                name: name.to_owned(),
                address,
                peer_id: None,
                last_seen: None,
                has_unread: false,
            });
            core.save_state();
            if core.running.is_some() {
                core.dial(id);
            }
            id
        })
    }

    pub fn update_contact(&self, id: Id, name: &str, address: PeerAddress) {
        self.change(|core| {
            let Some(contact) = core.contacts.iter_mut().find(|contact| contact.id == id) else { return };
            contact.name = name.to_owned();
            if contact.address != address {
                contact.address = address;
                core.stop_dialing(id);
            }
            core.save_state();
        });
    }

    /// Removes a collaborator, their messages, and their files from this computer.
    pub fn remove_contact(&self, id: Id) {
        self.change(|core| {
            let Some(index) = core.contacts.iter().position(|contact| contact.id == id) else { return };
            if let Some(peer_id) = core.contacts[index].peer_id.clone()
                && let Some(link) = core.drop_link(&peer_id)
            {
                link.close();
            }
            core.stop_dialing(id);
            core.contacts.remove(index);
            core.conversations.remove(&id);
            core.versions.remove(&id);
            core.deletions.remove(&id);
            core.statuses.remove(&id);
            core.store.delete_conversation(id);
            core.save_state();
        });
    }

    pub fn accept_request(&self, peer_id: &str) -> Option<Id> {
        self.change(|core| {
            let index = core.requests.iter().position(|request| request.peer_id == peer_id)?;
            let request = core.requests.remove(index);
            let id = Id::new();
            core.contacts.push(Contact {
                id,
                name: request.name,
                address: request.address,
                peer_id: Some(request.peer_id),
                last_seen: request.last_seen,
                has_unread: false,
            });
            core.save_state();
            core.welcome(id);
            Some(id)
        })
    }

    pub fn decline_request(&self, peer_id: &str) {
        self.change(|core| {
            core.requests.retain(|request| request.peer_id != peer_id);
            core.blocked.insert(peer_id.to_owned());
            core.save_state();
            if let Some(link) = core.drop_link(peer_id) {
                core.runtime.spawn(decline(link));
            }
        });
    }

    pub fn mark_read(&self, id: Id) {
        self.change(|core| {
            if let Some(contact) = core.contacts.iter_mut().find(|contact| contact.id == id && contact.has_unread) {
                contact.has_unread = false;
                core.save_state();
            }
        });
    }

    pub fn update_settings(&self, display_name: &str, port: u16) {
        self.change(|core| {
            core.display_name = display_name.to_owned();
            let port_changed = port != core.port;
            core.port = port;
            core.save_state();
            if port_changed && core.running.is_some() {
                core.start_listening();
            }
        });
    }

    /// `message` is the same new ID for everything that is sent together. None for a message of its own.
    pub fn send_text(&self, text: &str, contact: Id, message: Option<Id>) -> Result<(), ShareError> {
        check_length(text)?;
        self.change(|core| core.send(MessageBody::text(text), Id::new(), contact, message));
        Ok(())
    }

    pub async fn send_file(&self, source: &Path, contact: Id, message: Option<Id>) -> Result<(), ShareError> {
        let (id, info) = self.import_file(source, contact).await?;
        self.change(|core| {
            if message.is_some_and(|message| core.deleted_messages.contains(&message))
                || core.contact(contact).is_none()
            {
                let _ = core.store.delete_file(contact, id);
            } else {
                core.send(MessageBody::File { info }, id, contact, message);
            }
        });
        Ok(())
    }

    async fn import_file(&self, source: &Path, contact: Id) -> Result<(Id, FileInfo), ShareError> {
        let id = Id::new();
        let (store, runtime) = {
            let core = self.read();
            (core.store.clone(), core.runtime.clone())
        };
        let source = source.to_owned();
        let info = runtime
            .spawn_blocking(move || store.import_file(&source, contact, id))
            .await
            .map_err(|_| ShareError::new("The file could not be copied."))??;
        Ok((id, info))
    }

    pub fn retry(&self, message: Id, contact: Id) {
        self.change(|core| {
            core.set_state(MessageState::WAITING, message, contact);
            if let Some(active) = core.link_to_mut(contact) {
                active.offered.remove(&message);
            }
            core.flush(contact);
        });
    }

    /// Everything of mine that was sent together, in order. Empty if it was deleted.
    /// `message` is a `ChatMessage::message_id`.
    pub fn parts(&self, message: Id, contact: Id) -> Vec<Arc<ChatMessage>> {
        self.read().parts(message, contact)
    }

    /// Changes a message that I sent, here and, as soon as they are connected, on their computer.
    ///
    /// The text can be empty if there are files. `removed` has the IDs of files to delete from the message, and
    /// `added` the files to add to it. Changes nothing if it fails.
    pub async fn edit_message(
        &self,
        message: Id,
        contact: Id,
        text: &str,
        removed: &HashSet<Id>,
        added: &[PathBuf],
    ) -> Result<(), ShareError> {
        let text = text.trim();
        check_length(text)?;
        let mut files = Vec::new();
        let mut result = Ok(());
        for source in added {
            match self.import_file(source, contact).await {
                Ok(file) => files.push(file),
                Err(error) => {
                    result = Err(error);
                    break;
                }
            }
        }
        self.change(|core| {
            let result = result.and_then(|()| core.edit(message, contact, text, removed, &files));
            if result.is_err() {
                for (id, _) in &files {
                    let _ = core.store.delete_file(contact, *id);
                }
            }
            result
        })
    }

    /// Deletes a message that I sent and its files, here and, as soon as they are connected, on their computer.
    /// `message` is a `ChatMessage::message_id`.
    pub fn delete_message(&self, message: Id, contact: Id) {
        self.change(|core| {
            let ids: HashSet<Id> = core.parts(message, contact).iter().map(|part| part.id).collect();
            if ids.is_empty() || !core.replace(&ids, Vec::new(), contact, true) {
                return;
            }
            core.deleted_messages.insert(message);
            core.flush(contact);
        });
    }
}

fn check_length(text: &str) -> Result<(), ShareError> {
    if text.len() > Node::MAXIMUM_TEXT_BYTES {
        return Err(ShareError::new("This message is too long. Share it as a file instead."));
    }
    Ok(())
}

async fn decline(link: Link) {
    link.post(Frame::Access { access: Access::Declined });
    // Give the answer time to arrive.
    tokio::time::sleep(Duration::from_secs(1)).await;
    link.close();
}

// MARK: Connecting

impl Core {
    fn node(&self) -> Node {
        Node(self.me.upgrade().expect("the node is in use"))
    }

    fn changed(&self) {
        let _ = self.events.send(Event::Changed);
    }

    fn contact(&self, id: Id) -> Option<&Contact> {
        self.contacts.iter().find(|contact| contact.id == id)
    }

    fn contact_of(&self, peer_id: &str) -> Option<Id> {
        self.contacts.iter().find(|contact| contact.peer_id.as_deref() == Some(peer_id)).map(|contact| contact.id)
    }

    fn link_to(&self, contact: Id) -> Option<&ActiveLink> {
        self.links.get(self.contact(contact)?.peer_id.as_deref()?)
    }

    fn link_to_mut(&mut self, contact: Id) -> Option<&mut ActiveLink> {
        let peer_id = self.contact(contact)?.peer_id.clone()?;
        self.links.get_mut(&peer_id)
    }

    fn start_listening(&mut self) {
        self.listener = None;
        self.listener_problem = None;
        self.listening_port.send_replace(None);
        let _runtime = self.runtime.enter();
        let opened = listen(self.port).and_then(|listener| {
            let (port, socket) = (listener.local_addr()?.port(), SockRef::from(&listener).try_clone()?);
            Ok((listener, port, socket))
        });
        let (listener, port, socket) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                self.listener_problem = Some(if error.kind() == std::io::ErrorKind::AddrInUse {
                    format!("Port {} is already used by another app. Choose another port in Settings.", self.port)
                } else {
                    format!("ShareThing can't receive connections on port {}: {error}", self.port)
                });
                return;
            }
        };
        self.listening_port.send_replace(Some(port));
        let stopped = CancellationToken::new();
        self.listener = Some(Listening { stopped: stopped.clone(), socket });
        let me = self.me.clone();
        self.runtime.spawn(stopped.run_until_cancelled_owned(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    // Such as too many open files.
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                };
                let Some(node) = me.upgrade().map(Node) else { return };
                let mut core = node.read();
                if core.handshakes >= 32 {
                    continue;
                }
                core.handshakes += 1;
                let (profile, limit) = (core.profile(), core.timing.connect_timeout);
                core.runtime.spawn(node.clone().accept(stream, profile, limit));
            }
        }));
    }

    fn tick(&mut self) {
        self.ticks += 1;
        // Another app may have released the port.
        if self.listener.is_none() && self.ticks.is_multiple_of(10) {
            self.start_listening();
            self.changed();
        }
        for id in self.contacts.iter().map(|contact| contact.id).collect::<Vec<_>>() {
            let is_due = match self.dialing.get(&id) {
                Some(dialing) => dialing.attempt.is_none() && self.ticks >= dialing.next_tick,
                None => true,
            };
            if is_due && self.link_to(id).is_none() {
                self.dial(id);
            }
        }
        let is_ping_due = self.ticks.is_multiple_of(self.timing.ping_every);
        for link in self.links.values().map(|active| &active.link).chain(&self.echo) {
            if link.idle_time() > self.timing.idle_limit {
                link.close();
            } else if is_ping_due {
                link.post(Frame::Ping {});
            }
        }
    }

    fn profile(&self) -> Profile {
        Profile {
            identity: self.identity.clone(),
            name: self.display_name.clone(),
            host_name: self.host_name.clone(),
            port: self.listening_port.borrow().unwrap_or(self.port),
        }
    }

    fn dial(&mut self, id: Id) {
        let Some(contact) = self.contact(id) else { return };
        let failures = self.dialing.get(&id).map_or(0, |dialing| dialing.failures);
        // If the address keeps failing, every other attempt uses the one they last connected from.
        let address = if failures % 2 == 1 { contact.last_seen.as_ref() } else { None };
        let address = address.unwrap_or(&contact.address).clone();
        self.attempts += 1;
        let (attempt, closed) = (self.attempts, CancellationToken::new());
        self.dialing.entry(id).or_default().attempt = Some((attempt, closed.clone()));
        let (node, profile, limit) = (self.node(), self.profile(), self.timing.connect_timeout);
        self.runtime.spawn(async move {
            let result = link::dial(&address, profile, closed.clone(), limit).await;
            let open = node.change(|core| {
                // Someone may have changed the address, or removed the contact.
                let dialing = core.dialing.get_mut(&id)?;
                if dialing.attempt.as_ref().map(|(attempt, _)| *attempt) != Some(attempt) {
                    return None;
                }
                dialing.attempt = None;
                let result = result.and_then(|open| {
                    core.dialed(id, &open)?;
                    Ok(open)
                });
                match result {
                    Ok(open) => {
                        core.dialing.entry(id).or_default().failures = 0;
                        Some(open)
                    }
                    Err(error) => {
                        core.dial_failed(id, error);
                        None
                    }
                }
            });
            match open {
                Some(open) => node.serve(open).await,
                None => closed.cancel(),
            }
        });
    }

    fn stop_dialing(&mut self, id: Id) {
        if let Some((_, attempt)) = self.dialing.remove(&id).and_then(|dialing| dialing.attempt) {
            attempt.cancel();
        }
    }

    fn dial_failed(&mut self, id: Id, error: LinkError) {
        let ticks = self.ticks;
        let retry_ticks = &self.timing.retry_ticks;
        let dialing = self.dialing.entry(id).or_default();
        dialing.next_tick = ticks + retry_ticks[dialing.failures.min(retry_ticks.len() - 1)];
        dialing.failures += 1;
        // They may have connected to us in the meantime.
        if self.link_to(id).is_some() {
            return;
        }
        let status = match error {
            LinkError::Problem(error) => ContactStatus::Problem(error.0),
            LinkError::Unreachable => ContactStatus::Offline,
        };
        self.statuses.insert(id, status);
    }

    /// Checks that a computer we dialed is the collaborator we meant to reach.
    fn dialed(&mut self, id: Id, open: &OpenLink) -> Result<(), ShareError> {
        let remote = &open.remote;
        let Some(contact) = self.contact(id) else { return Err(ShareError::new("They were removed.")) };
        match &contact.peer_id {
            Some(expected) if *expected != remote.id => {
                return Err(ShareError(format!(
                    "A different computer answered at {}. Nothing was sent to it.",
                    contact.address
                )));
            }
            Some(_) => {}
            None => {
                if let Some(other) = self.contact_of(&remote.id).and_then(|other| self.contact(other)) {
                    return Err(ShareError(format!("This is the same computer as {}.", other.name)));
                }
                self.blocked.remove(&remote.id);
                self.requests.retain(|request| request.peer_id != remote.id);
                for contact in self.contacts.iter_mut().filter(|contact| contact.id == id) {
                    contact.peer_id = Some(remote.id.clone());
                }
            }
        }
        self.adopt(open);
        Ok(())
    }

    /// Makes `open` the connection to this peer.
    fn adopt(&mut self, open: &OpenLink) {
        let (link, remote) = (&open.link, &open.remote);
        let contact = self.contact_of(&remote.id);
        if let Some(existing) = self.links.get(&remote.id).map(|active| active.link.clone()) {
            // Both sides may dial at once. Both keep the connection dialed by the lower ID,
            // so they agree. If the same side dialed twice, its first connection is dead.
            let preferred = if self.peer_id < remote.id { Role::Dialer } else { Role::Listener };
            if existing.role != link.role && existing.role == preferred {
                link.close();
                // They connected before we knew them as this collaborator, so they still wait for an answer.
                if let Some(contact) = contact {
                    self.welcome(contact);
                }
                return;
            }
            self.drop_link(&remote.id);
            existing.close();
        }
        self.links.insert(
            remote.id.clone(),
            ActiveLink {
                link: link.clone(),
                access: Access::Pending,
                accepts_changes: remote.accepts_changes,
                offered: HashMap::new(),
                offered_deletions: HashSet::new(),
                files: VecDeque::new(),
                sending: None,
            },
        );
        let access = if let Some(id) = contact {
            let last_seen = last_seen(remote);
            for contact in self.contacts.iter_mut().filter(|contact| contact.id == id && last_seen.is_some()) {
                contact.last_seen = last_seen.clone();
            }
            self.statuses.insert(id, ContactStatus::AwaitingApproval);
            self.save_state();
            Access::Granted
        } else {
            Access::Pending
        };
        link.post(Frame::Access { access });
    }

    /// Forgets a connection and everything in progress on it.
    fn drop_link(&mut self, peer_id: &str) -> Option<Link> {
        let active = self.links.remove(peer_id)?;
        if let Some((_, cancelled)) = active.sending {
            cancelled.cancel();
        }
        if let Some(contact) = self.contact_of(peer_id) {
            for message in self.messages(contact).iter() {
                self.progress.remove(&message.id);
            }
        }
        Some(active.link)
    }

    /// Lets someone who is already connected exchange messages with us.
    fn welcome(&mut self, id: Id) {
        let Some(active) = self.link_to(id) else { return };
        active.link.post(Frame::Access { access: Access::Granted });
        let status =
            if active.access == Access::Granted { ContactStatus::Online } else { ContactStatus::AwaitingApproval };
        self.statuses.insert(id, status);
        self.flush(id);
    }

    fn save_state(&mut self) {
        let state = SavedState {
            display_name: self.display_name.clone(),
            port: self.port,
            contacts: self.contacts.clone(),
            blocked: self.blocked.clone(),
        };
        let result = self.store.save_state(&state);
        self.check_saved(result);
    }

    /// Tells the user if saving failed. Returns whether it worked.
    fn check_saved(&mut self, result: std::io::Result<()>) -> bool {
        if let Err(error) = &result {
            self.notice = Some(format!("ShareThing couldn't save to disk: {error}"));
        }
        result.is_ok()
    }
}

/// Accepts connections until this is dropped.
struct Listening {
    stopped: CancellationToken,
    socket: Socket,
}

impl Drop for Listening {
    fn drop(&mut self) {
        self.stopped.cancel();
        // The task takes a moment to end. This lets go of the port at once, so that it can be opened again.
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
    }
}

/// Listens for both IPv4 and IPv6, or only IPv4 if this computer has no IPv6.
fn listen(port: u16) -> std::io::Result<TcpListener> {
    let bind = |domain, address: SocketAddr| {
        let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
        if domain == Domain::IPV6 {
            socket.set_only_v6(false)?;
        }
        socket.set_reuse_address(true)?;
        socket.set_nonblocking(true)?;
        socket.bind(&address.into())?;
        socket.listen(128)?;
        TcpListener::from_std(socket.into())
    };
    bind(Domain::IPV6, (Ipv6Addr::UNSPECIFIED, port).into()).or_else(|error| match error.kind() {
        std::io::ErrorKind::AddrInUse => Err(error),
        _ => bind(Domain::IPV4, (Ipv4Addr::UNSPECIFIED, port).into()),
    })
}

fn last_seen(remote: &RemotePeer) -> Option<PeerAddress> {
    remote.ip_address.as_ref().filter(|_| remote.port > 0).map(|ip| PeerAddress::new(ip, remote.port))
}

fn request_from(remote: &RemotePeer) -> ConnectionRequest {
    let port = if remote.port > 0 { remote.port } else { PeerAddress::DEFAULT_PORT };
    let named = remote.host_name.as_deref().and_then(PeerAddress::parse).map(|a| PeerAddress::new(a.host, port));
    let seen = last_seen(remote);
    let name = remote.name.trim();
    ConnectionRequest {
        peer_id: remote.id.clone(),
        name: if name.is_empty() { "Unknown" } else { name }.to_owned(),
        address: named.or_else(|| seen.clone()).unwrap_or_else(|| PeerAddress::new("unknown", port)),
        last_seen: seen,
    }
}

impl Node {
    async fn accept(self, stream: tokio::net::TcpStream, profile: Profile, limit: Duration) {
        enum Answer {
            Serve(OpenLink),
            Echo(OpenLink),
            Decline(Link),
            Close,
        }
        let closed = CancellationToken::new();
        let result = link::answer(stream, profile, closed.clone(), limit).await;
        let answer = self.change(|core| {
            core.handshakes -= 1;
            let Ok(open) = result else { return Answer::Close };
            if core.running.is_none() {
                return Answer::Close;
            }
            // Only this computer has the key behind its ID, so this is our own call.
            if open.remote.id == core.peer_id {
                if let Some(old) = core.echo.replace(open.link.clone()) {
                    old.close();
                }
                open.link.post(Frame::Access { access: Access::Granted });
                return Answer::Echo(open);
            }
            if core.contact_of(&open.remote.id).is_none() {
                if core.blocked.contains(&open.remote.id) {
                    return Answer::Decline(open.link);
                }
                let is_known = core.requests.iter().any(|request| request.peer_id == open.remote.id);
                if !is_known && core.requests.len() >= 20 {
                    return Answer::Close;
                }
                core.requests.retain(|request| request.peer_id != open.remote.id);
                core.requests.push(request_from(&open.remote));
            }
            core.adopt(&open);
            Answer::Serve(open)
        });
        match answer {
            Answer::Serve(open) => self.serve(open).await,
            Answer::Echo(open) => {
                let link = open.link.clone();
                open.run(&self).await;
                self.change(|core| core.echo.take_if(|echo| *echo == link));
            }
            Answer::Decline(link) => decline(link).await,
            Answer::Close => closed.cancel(),
        }
    }

    async fn serve(&self, open: OpenLink) {
        let (link, peer_id) = (open.link.clone(), open.remote.id.clone());
        open.run(self).await;
        self.change(|core| {
            if core.links.get(&peer_id).is_none_or(|active| active.link != link) {
                return;
            }
            core.drop_link(&peer_id);
            let Some(id) = core.contact_of(&peer_id) else { return };
            let is_declined = core.statuses.get(&id) == Some(&ContactStatus::Declined);
            if !is_declined {
                core.statuses.insert(id, ContactStatus::Offline);
            }
            core.stop_dialing(id);
            let next_tick = core.ticks + if is_declined { 60 } else { 1 };
            core.dialing.insert(id, Dialing { next_tick, ..Dialing::default() });
        });
    }
}

// MARK: Conversations

impl Core {
    fn messages(&self, contact: Id) -> Messages {
        self.conversations.get(&contact).cloned().unwrap_or_default()
    }

    fn parts(&self, message: Id, contact: Id) -> Vec<Arc<ChatMessage>> {
        let messages = self.messages(contact);
        messages.iter().filter(|part| part.is_mine && part.message_id() == message).cloned().collect()
    }

    fn send(&mut self, body: MessageBody, id: Id, contact: Id, message: Option<Id>) {
        if self.contact(contact).is_none() {
            return;
        }
        // What is sent together stays together, even if something arrives while a file is being copied.
        let others = message.map(|message| self.parts(message, contact)).unwrap_or_default();
        let next = || self.messages(contact).last().map_or(0, |last| last.order) + 1;
        let order = others.first().map_or_else(next, |first| first.order);
        let index = others.last().map_or(0, |last| last.part.map_or(0, |part| part.index) + 1);
        let recorded = self.record(
            ChatMessage {
                id,
                order,
                sent_at: Timestamp::now(),
                is_mine: true,
                body,
                state: MessageState::WAITING,
                part: message.map(|message| MessagePart { message, index }),
                revision: None,
                has_earlier_delivery: None,
            },
            contact,
        );
        if recorded.is_some() {
            self.flush(contact);
        }
    }

    fn edit(
        &mut self,
        message: Id,
        contact: Id,
        text: &str,
        removed: &HashSet<Id>,
        files: &[(Id, FileInfo)],
    ) -> Result<(), ShareError> {
        let old = self.parts(message, contact);
        let (Some(first), Some(last)) = (old.first(), old.last()) else {
            return Err(ShareError::new("This message was deleted."));
        };
        let part = |body, id, index| ChatMessage {
            id,
            order: first.order,
            sent_at: first.sent_at,
            is_mine: true,
            body,
            state: MessageState::WAITING,
            part: Some(MessagePart { message, index }),
            revision: None,
            has_earlier_delivery: None,
        };
        let is_text = |part: &ChatMessage| matches!(part.body, MessageBody::Text { .. });
        let mut new: Vec<ChatMessage> = old
            .iter()
            .filter(|part| if is_text(part) { !text.is_empty() } else { !removed.contains(&part.id) })
            .map(|part| (**part).clone())
            .collect();
        if !text.is_empty() {
            if let Some(part) = new.iter_mut().find(|part| is_text(part)) {
                part.body = MessageBody::text(text);
            } else {
                let index = first.part.map_or(0, |part| part.index) - 1;
                new.insert(0, part(MessageBody::text(text), Id::new(), index));
            }
        }
        let next = last.part.map_or(0, |part| part.index) + 1;
        for ((id, info), index) in files.iter().zip(next..) {
            new.push(part(MessageBody::File { info: info.clone() }, *id, index));
        }
        if new.is_empty() {
            return Err(ShareError::new("A message can't be empty."));
        }
        if new.iter().eq(old.iter().map(|part| &**part)) {
            return Ok(());
        }

        // The first part carries the mark that the message was edited.
        let marked = &mut new[0];
        if marked.state == MessageState::COMPLETE {
            marked.has_earlier_delivery = Some(true);
        }
        // If it is on its way, `offered` keeps the edit back until it has arrived.
        let is_on_its_way = marked.state == MessageState::WAITING;
        marked.state = MessageState::WAITING;
        marked.revision = Some(marked.revision.unwrap_or(0) + 1);

        let marked = marked.id;
        let gone = old.iter().map(|part| part.id).filter(|id| new.iter().all(|part| part.id != *id)).collect();
        if !self.replace(&gone, new, contact, true) {
            return Err(ShareError::new("The change couldn't be saved."));
        }
        if !is_on_its_way && let Some(active) = self.link_to_mut(contact) {
            active.offered.remove(&marked);
        }
        self.flush(contact);
        Ok(())
    }

    /// Deletes some messages and their files, and adds or changes others, all at once.
    /// `telling_them` says whether the collaborator has to delete them too.
    fn replace(&mut self, removed: &HashSet<Id>, changed: Vec<ChatMessage>, contact: Id, telling_them: bool) -> bool {
        if self.contact(contact).is_none() {
            return false;
        }
        let known = self.deletions.get(&contact).cloned().unwrap_or_default();
        let deletions: HashSet<Id> = known.union(removed).copied().collect();
        let tells = telling_them && !removed.is_empty();
        // First, so that nothing is forgotten if the app stops halfway.
        if tells {
            let result = self.store.save_deletions(&deletions, contact);
            if !self.check_saved(result) {
                return false;
            }
        }
        let is_replaced = |id| removed.contains(&id) || changed.iter().any(|message| message.id == id);
        let mut messages: Vec<_> =
            self.messages(contact).iter().filter(|message| !is_replaced(message.id)).cloned().collect();
        messages.extend(changed.into_iter().map(Arc::new));
        messages.sort_by_key(|message| message.sort_key());
        let result = self.store.rewrite_conversation(contact, &messages);
        if !self.check_saved(result) {
            if tells {
                let _ = self.store.save_deletions(&known, contact);
            }
            return false;
        }
        self.conversations.insert(contact, Arc::new(messages));
        *self.versions.entry(contact).or_default() += 1;
        if tells {
            self.deletions.insert(contact, deletions);
        }

        if let Some(active) = self.link_to_mut(contact) {
            active.files.retain(|id| !removed.contains(id));
            if let Some((id, cancelled)) = &active.sending
                && removed.contains(id)
            {
                cancelled.cancel();
            }
        }
        for id in removed {
            self.progress.remove(id);
            let result = self.store.delete_file(contact, *id);
            self.check_saved(result);
        }
        true
    }

    /// Sends every message, edit, and deletion that they don't have yet.
    fn flush(&mut self, contact: Id) {
        let messages = self.messages(contact);
        let deletions = self.deletions.get(&contact).cloned().unwrap_or_default();
        let Some(active) = self.link_to_mut(contact).filter(|active| active.access == Access::Granted) else { return };
        if active.accepts_changes {
            let deleted: Vec<Id> = deletions.difference(&active.offered_deletions).copied().collect();
            if !deleted.is_empty() {
                active.offered_deletions.extend(&deleted);
                active.link.post(Frame::Delete { ids: deleted });
            }
        }
        for message in messages.iter().filter(|message| message.is_mine && message.state == MessageState::WAITING) {
            // An older version of the app would confirm an edit without making it. Wait until it is updated.
            if active.offered.contains_key(&message.id)
                || message.has_earlier_delivery == Some(true) && !active.accepts_changes
            {
                continue;
            }
            active.offered.insert(message.id, message.revision.unwrap_or(0));
            active.link.post(Frame::Message {
                message: WireMessage {
                    id: message.id,
                    order: message.order,
                    sent_at: message.sent_at,
                    body: message.body.clone(),
                    part: message.part,
                    revision: message.revision,
                },
            });
        }
    }

    /// Sends the requested files over one connection, one after the other.
    fn send_next_file(&mut self, contact: Id) {
        let messages = self.messages(contact);
        let (id, path) = loop {
            let Some(active) = self.link_to_mut(contact).filter(|active| active.sending.is_none()) else { return };
            let Some(id) = active.files.pop_front() else { return };
            let message = messages.iter().find(|message| message.id == id);
            if let Some(path) = message.and_then(|message| self.store.file_of(message, contact)) {
                break (id, path);
            }
        };
        let node = self.node();
        let cancelled = CancellationToken::new();
        let Some(active) = self.link_to_mut(contact) else { return };
        active.sending = Some((id, cancelled.clone()));
        let link = active.link.clone();
        self.progress.insert(id, 0.0);
        self.runtime.spawn(async move {
            // Only while this file is being sent on this connection.
            let is_current = |core: &Core| {
                core.link_to(contact)
                    .is_some_and(|active| active.link == link && active.sending.as_ref().is_some_and(|(s, _)| *s == id))
            };
            let result = link
                .send_file(id, &path, &cancelled, |value| {
                    node.change(|core| {
                        if is_current(core) && !cancelled.is_cancelled() {
                            core.progress.insert(id, value);
                        }
                    });
                })
                .await;
            node.change(|core| {
                if !is_current(core) {
                    return;
                }
                if let Some(active) = core.link_to_mut(contact) {
                    active.sending = None;
                }
                // If the connection ended, the file goes out again on the next one.
                if matches!(result, Err(SendFileError::Unreadable)) && !cancelled.is_cancelled() {
                    core.set_state(MessageState::Failed { reason: "The file could not be read.".into() }, id, contact);
                }
                core.send_next_file(contact);
            });
        });
    }

    fn record(&mut self, message: ChatMessage, contact: Id) -> Option<Arc<ChatMessage>> {
        let result = self.store.append(&message, contact);
        if !self.check_saved(result) {
            return None;
        }
        let message = Arc::new(message);
        let messages = Arc::make_mut(self.conversations.entry(contact).or_default());
        // Almost always the end.
        let key = message.sort_key();
        let index = messages.iter().rposition(|other| other.sort_key() < key).map_or(0, |index| index + 1);
        messages.insert(index, message.clone());
        *self.versions.entry(contact).or_default() += 1;
        Some(message)
    }

    fn set_state(&mut self, state: MessageState, id: Id, contact: Id) -> bool {
        let Some(messages) = self.conversations.get_mut(&contact) else { return false };
        let Some(index) = messages.iter().position(|message| message.id == id) else { return false };
        self.progress.remove(&id);
        if messages[index].state == state {
            return true;
        }
        let message = Arc::make_mut(&mut Arc::make_mut(messages)[index]);
        message.state = state;
        let result = self.store.append(message, contact);
        self.check_saved(result)
    }
}

// MARK: Receiving

impl Delegate for Node {
    fn received(&self, link: &Link, frame: Frame) -> Option<PathBuf> {
        if frame == (Frame::Ping {}) {
            return None;
        }
        self.change(|core| core.received(link, frame))
    }

    fn file_progress(&self, link: &Link, id: Id, progress: f64) {
        self.change(|core| {
            if core.contact_on(link).is_some() {
                core.progress.insert(core.stored_id(id, link), progress);
            }
        });
    }

    fn file_finished(&self, link: &Link, wire_id: Id) {
        self.change(|core| {
            let id = core.stored_id(wire_id, link);
            let Some(contact) = core.contact_on(link) else { return };
            if !core.set_state(MessageState::COMPLETE, id, contact) {
                return;
            }
            link.post(Frame::Ack { id: wire_id });
            if let Some(message) = core.messages(contact).iter().rfind(|message| message.id == id) {
                core.announce(message.clone(), contact);
            }
        });
    }

    fn file_failed(&self, link: &Link, id: Id, reason: &str) {
        self.change(|core| {
            let Some(contact) = core.contact_on(link) else { return };
            core.set_state(MessageState::Failed { reason: reason.to_owned() }, core.stored_id(id, link), contact);
        });
    }
}

impl Core {
    fn is_echo(&self, link: &Link) -> bool {
        self.echo.as_ref() == Some(link)
    }

    /// The collaborator on the other end of a link. None if the link was replaced or they are not accepted.
    fn contact_on(&self, link: &Link) -> Option<Id> {
        if self.is_echo(link) {
            return self.contact_of(&self.peer_id);
        }
        self.contact_of(self.links.iter().find(|(_, active)| active.link == *link)?.0)
    }

    /// The ID under which something received on `link` is stored. The echo of our own message needs one of
    /// its own, and always the same one, so that a repeated delivery is recognized.
    fn stored_id(&self, id: Id, link: &Link) -> Id {
        if !self.is_echo(link) {
            return id;
        }
        let mut bytes = id.bytes();
        bytes[0] ^= 0xFF;
        Id::from_bytes(bytes)
    }

    fn mine(&self, id: Id, contact: Id) -> Option<Arc<ChatMessage>> {
        self.messages(contact).iter().rfind(|message| message.id == id && message.is_mine).cloned()
    }

    fn announce(&self, message: Arc<ChatMessage>, contact: Id) {
        if let Some(contact) = self.contact(contact) {
            let _ = self.events.send(Event::Received(message, contact.clone()));
        }
    }

    fn received(&mut self, link: &Link, frame: Frame) -> Option<PathBuf> {
        if let Frame::Access { access } = frame {
            // Remember this even before we accept them.
            self.links.values_mut().find(|active| active.link == *link)?.access = access;
        }
        let contact = self.contact_on(link)?;
        match frame {
            Frame::Access { access } => {
                let status = match access {
                    Access::Granted => ContactStatus::Online,
                    Access::Pending => ContactStatus::AwaitingApproval,
                    Access::Declined => ContactStatus::Declined,
                };
                self.statuses.insert(contact, status);
                self.flush(contact);
            }
            Frame::Message { message } => return self.receive(message, contact, link),
            Frame::Ack { id } => {
                let message = self.mine(id, contact)?;
                let revision = *self.link_to(contact)?.offered.get(&id)?;
                if revision >= message.revision.unwrap_or(0) {
                    self.set_state(MessageState::COMPLETE, id, contact);
                } else {
                    // It was edited on its way. Now they can get the edit.
                    let message = ChatMessage { has_earlier_delivery: Some(true), ..(*message).clone() };
                    if self.replace(&HashSet::new(), vec![message], contact, false) {
                        self.progress.remove(&id);
                        self.link_to_mut(contact)?.offered.remove(&id);
                        self.flush(contact);
                    }
                }
            }
            Frame::Delete { ids } => {
                // Only their own messages. Files go even without a message, in case the app stopped halfway earlier.
                let messages = self.messages(contact);
                let is_mine = |id: &Id| messages.iter().any(|message| message.is_mine && message.id == *id);
                let stored: HashSet<Id> =
                    ids.iter().map(|id| self.stored_id(*id, link)).filter(|id| !is_mine(id)).collect();
                if self.replace(&stored, Vec::new(), contact, false) {
                    link.post(Frame::Deleted { ids });
                    let _ = self.events.send(Event::Deleted(stored));
                }
            }
            Frame::Deleted { ids } => {
                let mut left = self.deletions.get(&contact).cloned().unwrap_or_default();
                left.retain(|id| !ids.contains(id));
                let result = self.store.save_deletions(&left, contact);
                if self.check_saved(result) {
                    self.deletions.insert(contact, left);
                }
            }
            Frame::Reject { id, reason } => {
                self.mine(id, contact)?;
                let reason = reason.chars().take(200).collect();
                self.set_state(MessageState::Failed { reason }, id, contact);
            }
            Frame::Want { id } => {
                let message = self.mine(id, contact)?;
                let active = self.link_to_mut(contact)?;
                if message.state == MessageState::WAITING && !active.files.contains(&id) {
                    active.files.push_back(id);
                    self.send_next_file(contact);
                }
            }
            Frame::Ping {} | Frame::FileEnd { .. } => {}
        }
        None
    }

    fn receive(&mut self, message: WireMessage, contact: Id, link: &Link) -> Option<PathBuf> {
        let id = self.stored_id(message.id, link);
        let messages = self.messages(contact);
        let is_part_of = |other: &ChatMessage, part: Option<MessagePart>| {
            !other.is_mine && part.is_some_and(|part| other.message_id() == part.message)
        };
        let destination = |core: &Core, body: &MessageBody| match body {
            MessageBody::File { info } => Some(core.store.file_path(contact, id, &info.name)),
            MessageBody::Text { .. } => None,
        };

        if let Some(known) = messages.iter().rfind(|message| message.id == id) {
            if known.is_mine {
                return None;
            }
            let mut known = (**known).clone();
            if message.revision.is_some_and(|revision| revision > known.revision.unwrap_or(0)) {
                // Text can change. A file can only be deleted, but it can carry the mark that its message was edited.
                match (&known.body, &message.body) {
                    (MessageBody::Text { .. }, MessageBody::Text { .. }) => {}
                    (MessageBody::File { info: a }, MessageBody::File { info: b }) if a == b => {}
                    _ => return None,
                }
                known.body = message.body.clone();
                known.revision = message.revision;
                if !self.replace(&HashSet::new(), vec![known.clone()], contact, false) {
                    return None;
                }
            }
            if known.state == MessageState::COMPLETE {
                link.post(Frame::Ack { id: message.id });
                return None;
            }
            if known.body != message.body {
                return None;
            }
            let destination = destination(self, &known.body)?;
            self.set_state(MessageState::WAITING, id, contact);
            return Some(destination);
        }

        if !(0..1 << 53).contains(&message.order) {
            return None;
        }
        if let MessageBody::File { info } = &message.body
            && info.size < 0
        {
            return None;
        }
        let destination = destination(self, &message.body);
        let part =
            message.part.map(|part| MessagePart { message: self.stored_id(part.message, link), index: part.index });
        let mut order = message.order;
        if self.is_echo(link) {
            // An echo comes after the original, which has the order it was sent with, and stays with its other parts.
            let other = messages.iter().rfind(|other| is_part_of(other, part));
            order = other.map_or_else(|| messages.last().map_or(0, |last| last.order) + 1, |other| other.order);
        }
        // Text that was added to a message that is already here is an edit, not news.
        let is_edit = message.revision.is_some() && messages.iter().any(|other| is_part_of(other, part));
        // `record` changes the list in place if nothing else is using it.
        drop(messages);
        let received = ChatMessage {
            id,
            order,
            sent_at: message.sent_at,
            is_mine: false,
            body: message.body,
            state: if destination.is_none() { MessageState::COMPLETE } else { MessageState::WAITING },
            part,
            revision: message.revision,
            has_earlier_delivery: None,
        };
        // Without an acknowledgment they will send it again, so nothing is lost if saving fails.
        let received = self.record(received, contact)?;
        if !is_edit
            && let Some(contact) = self.contacts.iter_mut().find(|other| other.id == contact && !other.has_unread)
        {
            contact.has_unread = true;
            self.save_state();
        }
        if destination.is_none() {
            link.post(Frame::Ack { id: message.id });
            if !is_edit {
                self.announce(received, contact);
            }
        }
        destination
    }
}
