//! Real nodes, talking over real TCP connections on this machine. The same tests as for the macOS app.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use sharething_core::*;
use tempfile::TempDir;
use tokio::{runtime::Handle, sync::mpsc::UnboundedReceiver};

struct Peer {
    node: Node,
    events: UnboundedReceiver<Event>,
}

impl std::ops::Deref for Peer {
    type Target = Node;
    fn deref(&self) -> &Node {
        &self.node
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.node.stop();
    }
}

async fn eventually(what: &str, condition: impl Fn() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < Duration::from_secs(30), "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn open(folder: &Path, port: u16) -> Result<(Node, UnboundedReceiver<Event>), ShareError> {
    let timing = Timing {
        tick: Duration::from_millis(50),
        retry_ticks: vec![2],
        idle_limit: Duration::from_secs(2),
        ..Timing::default()
    };
    Node::open(folder, "Me", Some(port), timing, Handle::current())
}

fn peer(name: &str, folder: &Path, port: u16) -> Peer {
    let (node, events) = open(folder, port).unwrap();
    node.update_settings(name, port);
    node.start();
    assert_eq!(node.listener_problem(), None);
    Peer { node, events }
}

fn address(node: &Node) -> PeerAddress {
    PeerAddress::new("127.0.0.1", node.listening_port().unwrap())
}

struct Pair {
    ada: Peer,
    ben: Peer,
    to_ben: Id,
    to_ada: Id,
    folder: TempDir,
}

/// Ada adds Ben, and Ben accepts.
async fn pair() -> Pair {
    let folder = tempfile::tempdir().unwrap();
    let ada = peer("Ada", &folder.path().join("ada"), 0);
    let ben = peer("Ben", &folder.path().join("ben"), 0);
    let to_ben = ada.add_contact("Ben", address(&ben));
    eventually("a request", || !ben.requests().is_empty()).await;
    let to_ada = ben.accept_request(&ada.peer_id()).unwrap();
    eventually("both online", || {
        ada.status(to_ben) == ContactStatus::Online && ben.status(to_ada) == ContactStatus::Online
    })
    .await;
    Pair { ada, ben, to_ben, to_ada, folder }
}

impl Pair {
    fn file(&self, name: &str, contents: impl AsRef<[u8]>) -> PathBuf {
        let path = self.folder.path().join(name);
        fs::write(&path, contents).unwrap();
        path
    }

    fn is_settled(&self) -> bool {
        is_settled(&self.ada, self.to_ben) && is_settled(&self.ben, self.to_ada)
    }

    fn is_same(&self) -> bool {
        texts(&self.ada, self.to_ben) == texts(&self.ben, self.to_ada)
    }

    /// Ada sends a text with two files and then another text, and Ben has everything.
    async fn send_with_files(&self) -> Id {
        let message = Id::new();
        self.ada.send_text("look", self.to_ben, Some(message)).unwrap();
        for name in ["a.txt", "b.txt"] {
            self.ada.send_file(&self.file(name, name), self.to_ben, Some(message)).await.unwrap();
        }
        self.ada.send_text("after", self.to_ben, None).unwrap();
        eventually("delivery", || self.ben.messages(self.to_ada).len() == 4 && self.is_settled()).await;
        assert_eq!(self.ada.parts(message, self.to_ben).len(), 3);
        message
    }
}

fn describe(message: &ChatMessage) -> String {
    match &message.body {
        MessageBody::Text { text } => text.clone(),
        MessageBody::File { info } => format!("file:{}", info.name),
    }
}

fn texts(node: &Node, contact: Id) -> Vec<String> {
    node.messages(contact).iter().map(|message| describe(message)).collect()
}

fn is_settled(node: &Node, contact: Id) -> bool {
    node.messages(contact).iter().all(|message| message.state == MessageState::COMPLETE)
}

fn stored(name: &str, node: &Node, contact: Id) -> PathBuf {
    let messages = node.messages(contact);
    let message = messages.iter().find(|message| describe(message) == format!("file:{name}")).expect(name);
    node.file(message, contact).expect(name)
}

/// The new messages that were reported.
fn received(peer: &mut Peer) -> Vec<String> {
    let mut received = Vec::new();
    while let Ok(event) = peer.events.try_recv() {
        if let Event::Received(message, _) = event {
            assert!(!message.is_mine && message.state == MessageState::COMPLETE);
            received.push(describe(&message));
        }
    }
    received
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_arrives_before_the_request_is_accepted() {
    let folder = tempfile::tempdir().unwrap();
    let ada = peer("Ada", &folder.path().join("ada"), 0);
    let ben = peer("Ben", &folder.path().join("ben"), 0);
    let to_ben = ada.add_contact("Ben", address(&ben));
    ada.send_text("hello", to_ben, None).unwrap();
    eventually("a request", || !ben.requests().is_empty()).await;
    assert_eq!(ben.requests()[0].name, "Ada");
    eventually("Ada to wait", || ada.status(to_ben) == ContactStatus::AwaitingApproval).await;
    assert!(ben.contacts().is_empty());
    assert_eq!(ada.messages(to_ben)[0].state, MessageState::WAITING);

    let to_ada = ben.accept_request(&ada.peer_id()).unwrap();
    eventually("delivery", || is_settled(&ada, to_ben)).await;
    assert_eq!(texts(&ben, to_ada), ["hello"]);
    assert!(ben.contacts()[0].has_unread);
    ben.mark_read(to_ada);
    assert!(!ben.contacts()[0].has_unread);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_declined_request_stays_declined() {
    let folder = tempfile::tempdir().unwrap();
    let ada = peer("Ada", &folder.path().join("ada"), 0);
    let ben = peer("Ben", &folder.path().join("ben"), 0);
    let to_ben = ada.add_contact("Ben", address(&ben));
    eventually("a request", || !ben.requests().is_empty()).await;
    ben.decline_request(&ada.peer_id());
    eventually("Ada to hear", || ada.status(to_ben) == ContactStatus::Declined).await;
    // Trying again doesn't bother Ben.
    ada.remove_contact(to_ben);
    let again = ada.add_contact("Ben", address(&ben));
    eventually("Ada to hear again", || ada.status(again) == ContactStatus::Declined).await;
    assert!(ben.requests().is_empty());
    // Ben can still change his mind by adding Ada.
    let to_ada = ben.add_contact("Ada", address(&ada));
    eventually("both online", || {
        ada.status(again) == ContactStatus::Online && ben.status(to_ada) == ContactStatus::Online
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn reports_each_received_message_once() {
    let mut pair = pair().await;
    let file = pair.file("notes.txt", "some notes");
    pair.ada.send_text("hello", pair.to_ben, None).unwrap();
    pair.ada.send_file(&file, pair.to_ben, None).await.unwrap();
    eventually("delivery", || pair.ada.messages(pair.to_ben).len() == 2 && pair.is_settled()).await;
    assert_eq!(received(&mut pair.ben), ["hello", "file:notes.txt"]);
    assert!(received(&mut pair.ada).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn both_sides_see_the_same_conversation() {
    let pair = pair().await;
    // Sent at the same time, so they cross on the wire.
    for number in 1..=30 {
        pair.ada.send_text(&format!("a{number}"), pair.to_ben, None).unwrap();
        pair.ben.send_text(&format!("b{number}"), pair.to_ada, None).unwrap();
        if number % 7 == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    eventually("everything to arrive", || {
        pair.ada.messages(pair.to_ben).len() == 60 && pair.ben.messages(pair.to_ada).len() == 60 && pair.is_settled()
    })
    .await;
    assert!(pair.is_same());
    assert_eq!(pair.ada.messages(pair.to_ben).iter().filter(|message| message.is_mine).count(), 30);
}

#[tokio::test(flavor = "multi_thread")]
async fn works_when_both_add_each_other() {
    let folder = tempfile::tempdir().unwrap();
    let ada = peer("Ada", &folder.path().join("ada"), 0);
    let ben = peer("Ben", &folder.path().join("ben"), 0);
    let to_ben = ada.add_contact("Ben", address(&ben));
    let to_ada = ben.add_contact("Ada", address(&ada));
    ada.send_text("one", to_ben, None).unwrap();
    ben.send_text("two", to_ada, None).unwrap();
    eventually("everything to arrive", || ada.messages(to_ben).len() == 2 && ben.messages(to_ada).len() == 2).await;
    assert_eq!(texts(&ada, to_ben), texts(&ben, to_ada));
    assert!(ada.requests().is_empty() && ben.requests().is_empty());
    assert!(ada.contacts().len() == 1 && ben.contacts().len() == 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn sends_files_both_ways_at_once() {
    let pair = pair().await;
    // Large enough to fill the network buffers in both directions.
    let large: Vec<u8> = (0..20_000_000u32).map(|n| (n.wrapping_mul(31) >> 3) as u8).collect();
    let (big, empty) = (pair.file("big.bin", &large), pair.file("empty.txt", ""));
    pair.ada.send_file(&big, pair.to_ben, None).await.unwrap();
    pair.ada.send_file(&empty, pair.to_ben, None).await.unwrap();
    pair.ben.send_file(&big, pair.to_ada, None).await.unwrap();
    pair.ada.send_text("while sending", pair.to_ben, None).unwrap();
    eventually("everything to arrive", || {
        pair.ada.messages(pair.to_ben).len() == 4 && pair.ben.messages(pair.to_ada).len() == 4 && pair.is_settled()
    })
    .await;
    assert!(pair.is_same());
    for (node, contact) in [(&pair.ada, pair.to_ben), (&pair.ben, pair.to_ada)] {
        for message in node.messages(contact).iter() {
            let MessageBody::File { info } = &message.body else { continue };
            let contents = fs::read(node.file(message, contact).unwrap()).unwrap();
            assert!(contents == if info.name == "big.bin" { &large[..] } else { &[] });
            assert_eq!(node.progress(message.id), None);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn delivers_after_both_sides_restart() {
    let folder = tempfile::tempdir().unwrap();
    let (folder_a, folder_b) = (folder.path().join("ada"), folder.path().join("ben"));
    let ada = peer("Ada", &folder_a, 0);
    let ben = peer("Ben", &folder_b, 0);
    let port = ben.listening_port().unwrap();
    let to_ben = ada.add_contact("Ben", address(&ben));
    eventually("a request", || !ben.requests().is_empty()).await;
    let to_ada = ben.accept_request(&ada.peer_id()).unwrap();
    ada.send_text("first", to_ben, None).unwrap();
    eventually("delivery", || is_settled(&ada, to_ben)).await;

    drop(ben);
    eventually("Ben to go offline", || ada.status(to_ben) == ContactStatus::Offline).await;
    let file = folder.path().join("note.txt");
    fs::write(&file, "note").unwrap();
    ada.send_text("second", to_ben, None).unwrap();
    ada.send_file(&file, to_ben, None).await.unwrap();
    drop(ada);

    let ada = peer("Ada", &folder_a, 0);
    let ben = peer("Ben", &folder_b, port);
    eventually("the rest", || ben.messages(to_ada).len() == 3 && is_settled(&ben, to_ada) && is_settled(&ada, to_ben))
        .await;
    assert_eq!(texts(&ben, to_ada), ["first", "second", "file:note.txt"]);
    assert_eq!(texts(&ada, to_ben), texts(&ben, to_ada));
}

fn edited(node: &Node, contact: Id) -> Vec<bool> {
    node.messages(contact).iter().map(|message| message.is_edited()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn edits_a_message_on_both_sides() {
    let mut pair = pair().await;
    let message = pair.send_with_files().await;
    let (to_ben, to_ada) = (pair.to_ben, pair.to_ada);
    let removed = [stored("a.txt", &pair.ada, to_ben), stored("a.txt", &pair.ben, to_ada)];
    assert!(removed.iter().all(|path| path.exists()));
    received(&mut pair.ben);

    let nothing = HashSet::new();
    let gone = HashSet::from([pair.ada.parts(message, to_ben)[1].id]);
    let added = [pair.file("c.txt", "c")];
    pair.ada.edit_message(message, to_ben, " look again\n", &gone, &added).await.unwrap();
    assert_eq!(texts(&pair.ada, to_ben), ["look again", "file:b.txt", "file:c.txt", "after"]);
    eventually("the edit", || pair.is_same() && pair.is_settled()).await;
    assert_eq!(edited(&pair.ada, to_ben), [true, false, false, false]);
    assert_eq!(edited(&pair.ben, to_ada), [true, false, false, false]);
    assert!(!removed.iter().any(|path| path.exists()));
    assert_eq!(fs::read_to_string(stored("c.txt", &pair.ben, to_ada)).unwrap(), "c");
    // An edit is not a new message.
    assert_eq!(received(&mut pair.ben), ["file:c.txt"]);

    // Without its text, the first file carries the mark. Text can come back.
    pair.ada.edit_message(message, to_ben, "", &nothing, &[]).await.unwrap();
    eventually("no text", || texts(&pair.ben, to_ada) == ["file:b.txt", "file:c.txt", "after"]).await;
    eventually("the mark", || pair.ben.messages(to_ada)[0].is_edited()).await;
    pair.ada.edit_message(message, to_ben, "back", &nothing, &[]).await.unwrap();
    eventually("new text", || texts(&pair.ben, to_ada) == ["back", "file:b.txt", "file:c.txt", "after"]).await;
    assert!(pair.is_same());

    // Changing nothing leaves no trace, and nothing can't be sent.
    eventually("confirmation", || pair.is_settled()).await;
    let before = pair.ada.messages(to_ben);
    pair.ada.edit_message(message, to_ben, "back", &nothing, &[]).await.unwrap();
    let all = before.iter().map(|message| message.id).collect();
    assert!(pair.ada.edit_message(message, to_ben, " ", &all, &[]).await.is_err());
    let missing = [pair.folder.path().join("missing")];
    assert!(pair.ada.edit_message(message, to_ben, "other", &nothing, &missing).await.is_err());
    assert_eq!(pair.ada.messages(to_ben), before);
    // Ben can't change what Ada wrote.
    assert!(pair.ben.parts(message, to_ada).is_empty());
    pair.ben.delete_message(message, to_ada);
    assert_eq!(pair.ben.messages(to_ada).len(), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn deletes_a_message_and_its_files_on_both_sides() {
    let mut pair = pair().await;
    let message = pair.send_with_files().await;
    let (to_ben, to_ada) = (pair.to_ben, pair.to_ada);
    pair.ben.send_text("mine", to_ada, None).unwrap();
    eventually("a reply", || pair.ada.messages(to_ben).len() == 5).await;
    let files = ["a.txt", "b.txt"].map(|name| [stored(name, &pair.ada, to_ben), stored(name, &pair.ben, to_ada)]);
    let parts: HashSet<Id> = pair.ada.parts(message, to_ben).iter().map(|part| part.id).collect();
    pair.ada.delete_message(message, to_ben);
    assert_eq!(texts(&pair.ada, to_ben), ["after", "mine"]);
    eventually("deletion", || texts(&pair.ben, to_ada) == ["after", "mine"]).await;
    assert!(!files.iter().flatten().any(|path| path.exists()));
    let mut deleted = HashSet::new();
    while let Ok(event) = pair.ben.events.try_recv() {
        if let Event::Deleted(ids) = event {
            deleted.extend(ids);
        }
    }
    assert_eq!(deleted, parts);
}

#[tokio::test(flavor = "multi_thread")]
async fn edits_many_times_while_messages_are_on_their_way() {
    let pair = pair().await;
    let (to_ben, to_ada) = (pair.to_ben, pair.to_ada);
    let large = pair.file("big.bin", vec![0; 20_000_000]);
    let (kept, dropped) = (Id::new(), Id::new());
    pair.ada.send_file(&large, to_ben, Some(kept)).await.unwrap();
    pair.ada.send_file(&large, to_ben, Some(dropped)).await.unwrap();
    // Both files are still being sent.
    for number in 1..=20 {
        let text = format!("version {number}");
        pair.ada.edit_message(kept, to_ben, &text, &HashSet::new(), &[]).await.unwrap();
        if number == 10 {
            pair.ada.delete_message(dropped, to_ben);
        }
    }
    eventually("the last version", || texts(&pair.ben, to_ada) == ["version 20", "file:big.bin"] && pair.is_settled())
        .await;
    assert_eq!(fs::metadata(stored("big.bin", &pair.ben, to_ada)).unwrap().len(), 20_000_000);
}

#[tokio::test(flavor = "multi_thread")]
async fn edits_and_deletes_reach_someone_who_was_offline() {
    let pair = pair().await;
    let (to_ben, to_ada) = (pair.to_ben, pair.to_ada);
    let message = pair.send_with_files().await;
    pair.ada.send_text("oops", to_ben, None).unwrap();
    eventually("delivery", || pair.ben.messages(to_ada).len() == 5 && pair.is_settled()).await;
    let files = ["a.txt", "b.txt"].map(|name| stored(name, &pair.ben, to_ada));
    let port = pair.ben.listening_port().unwrap();
    let Pair { ada, ben, folder, .. } = pair;

    drop(ben);
    eventually("Ben to go offline", || ada.status(to_ben) == ContactStatus::Offline).await;
    let gone = HashSet::from([ada.parts(message, to_ben)[1].id]);
    ada.edit_message(message, to_ben, "changed", &gone, &[]).await.unwrap();
    ada.delete_message(ada.messages(to_ben).last().unwrap().message_id(), to_ben);
    let edited = ada.messages(to_ben)[0].clone();
    assert!(edited.state == MessageState::WAITING && edited.has_earlier_delivery == Some(true));
    // Written and changed before Ben ever saw it.
    ada.send_text("draft", to_ben, None).unwrap();
    let draft = ada.messages(to_ben).last().unwrap().message_id();
    ada.edit_message(draft, to_ben, "final", &HashSet::new(), &[]).await.unwrap();
    drop(ada);

    // Both apps start again, so everything has to come from disk.
    let ada = peer("Ada", &folder.path().join("ada"), 0);
    let ben = peer("Ben", &folder.path().join("ben"), port);
    eventually("the changes", || {
        texts(&ben, to_ada) == ["changed", "file:b.txt", "after", "final"] && is_settled(&ada, to_ben)
    })
    .await;
    assert_eq!(texts(&ada, to_ben), texts(&ben, to_ada));
    assert_eq!(files.map(|path| path.exists()), [false, true]);
    let deletions = folder.path().join(format!("ada/conversations/{to_ben}.deleted"));
    eventually("confirmation", || fs::read_to_string(&deletions).is_ok_and(|text| text == "[]")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn refuses_a_different_computer_at_a_known_address() {
    let pair = pair().await;
    let port = pair.ben.listening_port().unwrap();
    let Pair { ada, ben, to_ben, folder, .. } = pair;
    drop(ben);
    eventually("Ben to go offline", || ada.status(to_ben) == ContactStatus::Offline).await;
    let _eve = peer("Eve", &folder.path().join("eve"), port);
    ada.send_text("secret", to_ben, None).unwrap();
    eventually("a problem", || matches!(ada.status(to_ben), ContactStatus::Problem(_))).await;
    assert_eq!(ada.messages(to_ben)[0].state, MessageState::WAITING);
}

#[tokio::test(flavor = "multi_thread")]
async fn echoes_messages_and_files_when_adding_yourself() {
    let folder = tempfile::tempdir().unwrap();
    let mine = folder.path().join("ada");
    let ada = peer("Ada", &mine, 0);
    let port = ada.listening_port().unwrap();
    let me = ada.add_contact("Me", PeerAddress::new("localhost", port));
    eventually("a connection", || ada.status(me) == ContactStatus::Online).await;
    assert!(ada.requests().is_empty());

    let file = folder.path().join("big.bin");
    let contents: Vec<u8> = (0..3_000_000u32).map(|n| n.wrapping_mul(7) as u8).collect();
    fs::write(&file, &contents).unwrap();
    ada.send_text("one", me, None).unwrap();
    ada.send_file(&file, me, None).await.unwrap();
    eventually("the echoes", || ada.messages(me).len() == 4 && is_settled(&ada, me)).await;
    for body in ["one", "file:big.bin"] {
        // The original, then its echo.
        let messages = ada.messages(me);
        let copies = messages.iter().filter(|message| describe(message) == body);
        assert_eq!(copies.map(|message| message.is_mine).collect::<Vec<_>>(), [true, false]);
    }
    for path in ada.messages(me).iter().filter_map(|message| ada.file(message, me)) {
        assert!(fs::read(path).unwrap() == contents);
    }

    // It stays connected for longer than a silent connection is allowed to, and works after a restart.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(ada.status(me), ContactStatus::Online);
    drop(ada);
    let ada = peer("Ada", &mine, port);
    ada.send_text("two", me, None).unwrap();
    eventually("another echo", || ada.messages(me).len() == 6).await;
    assert_eq!(ada.contacts().len(), 1);

    // Edits and deletions reach the echo too.
    let sent = ada.messages(me).iter().rfind(|message| message.is_mine).unwrap().message_id();
    ada.edit_message(sent, me, "three", &HashSet::new(), &[file]).await.unwrap();
    eventually("the edited echo", || texts(&ada, me)[4..] == ["three", "file:big.bin", "three", "file:big.bin"]).await;
    ada.delete_message(sent, me);
    eventually("the echo to go", || ada.messages(me).len() == 4).await;
}

/// With only this thread, the old listener's task can't end in between.
#[tokio::test]
async fn releases_its_port_at_once() {
    let folder = tempfile::tempdir().unwrap();
    let port = peer("Ada", folder.path(), 0).listening_port().unwrap();
    for _ in 0..3 {
        drop(peer("Ada", folder.path(), port));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn reports_a_port_in_use() {
    let folder = tempfile::tempdir().unwrap();
    let ada = peer("Ada", &folder.path().join("ada"), 0);
    let (ben, _events) = open(&folder.path().join("ben"), ada.listening_port().unwrap()).unwrap();
    ben.start();
    assert!(ben.listener_problem().unwrap().contains("already used"));
    ben.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn searches_a_conversation() {
    let pair = pair().await;
    pair.send_with_files().await;
    let filter = MessageFilter { text: "A.TXT".into(), ..MessageFilter::default() };
    let messages = pair.ada.messages(pair.to_ben);
    let found = pair.ada.search(filter, messages, pair.to_ben, Default::default()).await;
    assert_eq!(found, Some(vec![1]));
}
