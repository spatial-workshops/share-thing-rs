//! Everything in ShareThing that isn't the user interface. The protocol and the files on disk are those of the
//! [macOS app](https://github.com/spatial-workshops/share-thing).

mod address;
#[cfg(target_os = "linux")]
mod avahi;
mod filter;
mod incoming;
mod link;
mod models;
mod node;
mod store;
mod text;
mod wire;

pub use address::PeerAddress;
pub use filter::{ContentKind, FoundLink, MessageFilter, find_links, ranges};
pub use models::*;
pub use node::{Event, Node, Timing};
pub use text::first_lines;
