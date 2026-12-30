//! ShareThing without a window, to test it together with the macOS app. Accepts everyone who asks.
//!
//! Usage: headless FOLDER PORT
//!
//! Reads one command per line, and writes its state as a line of JSON whenever that changes:
//!
//!     add ADDRESS       add a collaborator
//!     text TEXT         send a message
//!     file PATH         send a file
//!     both PATH TEXT    send a text and a file together
//!     edit TEXT         change the text of the last message sent
//!     delete            delete the last message sent

use std::{collections::HashSet, path::Path, time::Duration};

use serde_json::json;
use sharething_core::*;
use tokio::io::{AsyncBufReadExt, BufReader, stdin};

fn state(node: &Node) -> serde_json::Value {
    let Some(contact) = node.contacts().first().map(|contact| contact.id) else {
        return json!({ "port": node.listening_port(), "host": node.host_name(), "nearby": nearby(node), "messages": [] });
    };
    let messages: Vec<_> = node
        .messages(contact)
        .iter()
        .map(|message| {
            json!({
                "mine": message.is_mine,
                "text": match &message.body {
                    MessageBody::Text { text } => text,
                    MessageBody::File { info } => &info.name,
                },
                "file": node.file(message, contact),
                "complete": message.state == MessageState::COMPLETE,
                "edited": message.is_edited(),
            })
        })
        .collect();
    json!({
        "port": node.listening_port(),
        "host": node.host_name(),
        "nearby": nearby(node),
        "status": format!("{:?}", node.status(contact)),
        "messages": messages,
    })
}

fn nearby(node: &Node) -> Vec<String> {
    node.nearby().iter().map(|computer| computer.address.to_string()).collect()
}

async fn run(node: &Node, line: &str) -> Result<(), ShareError> {
    let (command, rest) = line.split_once(' ').unwrap_or((line, ""));
    if command == "add" {
        node.add_contact("Them", PeerAddress::parse(rest).ok_or_else(|| ShareError::new("not an address"))?);
        return Ok(());
    }
    let contact = node.contacts().first().ok_or_else(|| ShareError::new("nobody to send to"))?.id;
    let last = || {
        let messages = node.messages(contact);
        let last = messages.iter().rfind(|message| message.is_mine);
        last.map(|message| message.message_id()).ok_or_else(|| ShareError::new("nothing sent"))
    };
    match command {
        "text" => node.send_text(rest, contact, None),
        "file" => node.send_file(Path::new(rest), contact, None).await,
        "both" => {
            let (path, text) = rest.split_once(' ').ok_or_else(|| ShareError::new("no text"))?;
            let message = Some(Id::new());
            node.send_text(text, contact, message)?;
            node.send_file(Path::new(path), contact, message).await
        }
        "edit" => node.edit_message(last()?, contact, rest, &HashSet::new(), &[]).await,
        "delete" => {
            node.delete_message(last()?, contact);
            Ok(())
        }
        _ => Err(ShareError::new("unknown command")),
    }
}

#[tokio::main]
async fn main() -> Result<(), ShareError> {
    let arguments: Vec<String> = std::env::args().collect();
    let [_, folder, port] = arguments.as_slice() else { return Err(ShareError::new("usage: headless FOLDER PORT")) };
    let port = port.parse().map_err(|_| ShareError::new("not a port"))?;
    let timing = Timing { retry_ticks: vec![2], ..Timing::default() };
    let (node, mut events) =
        Node::open(Path::new(folder), "Linux", Some(port), timing, tokio::runtime::Handle::current())?;
    node.start();
    let mut lines = BufReader::new(stdin()).lines();
    let mut shown = serde_json::Value::Null;
    loop {
        tokio::select! {
            line = lines.next_line() => match line? {
                Some(line) => if let Err(error) = run(&node, &line).await { eprintln!("{line}: {error}") },
                None => return Ok(()),
            },
            _ = events.recv() => {
                for request in node.requests() {
                    node.accept_request(&request.peer_id);
                }
            }
            // Until Avahi has answered, nothing else may happen.
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
        let new = state(&node);
        if new != shown {
            println!("{new}");
            shown = new;
        }
    }
}
