//! Talks to Avahi, which does on Linux what Bonjour does on a Mac, over D-Bus.

// D-Bus decides how many arguments there are.
#![allow(clippy::too_many_arguments)]

use std::{collections::BTreeMap, num::NonZero};

use futures_util::StreamExt;
use tokio::sync::watch;
use zbus::{Connection, MatchRule, MessageStream, OwnedObjectPath, message};

use crate::{NearbyComputer, PeerAddress, link::interface_name};

/// How ShareThing announces itself.
const SERVICE: &str = "_sharething._tcp";
const ANY: i32 = -1;
/// AvahiServerState
const RUNNING: i32 = 2;
/// AVAHI_LOOKUP_RESULT_LOCAL
const IS_THIS_COMPUTER: u32 = 8;

#[derive(Clone, Copy)]
pub(crate) enum Family {
    V4 = 0,
    V6 = 1,
}

#[zbus::proxy(
    interface = "org.freedesktop.Avahi.Server",
    default_service = "org.freedesktop.Avahi",
    default_path = "/"
)]
trait Server {
    fn get_host_name(&self) -> zbus::Result<String>;
    fn get_host_name_fqdn(&self) -> zbus::Result<String>;
    fn entry_group_new(&self) -> zbus::Result<OwnedObjectPath>;
    fn service_browser_new(
        &self,
        interface: i32,
        protocol: i32,
        service: &str,
        domain: &str,
        flags: u32,
    ) -> zbus::Result<OwnedObjectPath>;
    fn resolve_host_name(
        &self,
        interface: i32,
        protocol: i32,
        name: &str,
        address_protocol: i32,
        flags: u32,
    ) -> zbus::Result<(i32, i32, String, i32, String, u32)>;
    #[allow(clippy::type_complexity)]
    fn resolve_service(
        &self,
        interface: i32,
        protocol: i32,
        name: &str,
        service: &str,
        domain: &str,
        address_protocol: i32,
        flags: u32,
    ) -> zbus::Result<(i32, i32, String, String, String, String, i32, String, u16, Vec<Vec<u8>>, u32)>;
}

#[zbus::proxy(interface = "org.freedesktop.Avahi.EntryGroup", default_service = "org.freedesktop.Avahi")]
trait EntryGroup {
    fn add_service(
        &self,
        interface: i32,
        protocol: i32,
        flags: u32,
        name: &str,
        service: &str,
        domain: &str,
        host: &str,
        port: u16,
        text: &[&[u8]],
    ) -> zbus::Result<()>;
    fn commit(&self) -> zbus::Result<()>;
    fn reset(&self) -> zbus::Result<()>;
}

/// The IP address of a computer, such as `mycomputer.local`.
pub(crate) async fn resolve(host: &str, family: Family) -> zbus::Result<String> {
    let connection = Connection::system().await?;
    let server = ServerProxy::new(&connection).await?;
    let (interface, _, _, _, address, _) = server.resolve_host_name(ANY, ANY, host, family as i32, 0).await?;
    // These only mean something together with the network they are on.
    if address.to_lowercase().starts_with("fe80:")
        && let Some(name) = interface_name(interface as u32)
    {
        return Ok(format!("{address}%{name}"));
    }
    Ok(address)
}

pub(crate) enum Update {
    /// This computer's name, such as `mycomputer.local`. None if Avahi isn't running.
    HostName(Option<String>),
    /// Every other computer that announces itself.
    Nearby(Vec<NearbyComputer>),
}

/// Announces this computer while it is listening on a port, and finds others that do the same.
pub(crate) async fn announce_and_browse(mut port: watch::Receiver<Option<u16>>, update: impl Fn(Update)) {
    loop {
        // Ends when Avahi stops, or when this computer gets another name.
        let _ = session(&mut port, &update).await;
        update(Update::HostName(None));
        update(Update::Nearby(Vec::new()));
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
}

async fn session(port: &mut watch::Receiver<Option<u16>>, update: &impl Fn(Update)) -> zbus::Result<()> {
    let connection = Connection::system().await?;
    // Before asking for anything, because answers can come right away.
    let rule = MatchRule::builder().msg_type(message::Type::Signal).sender("org.freedesktop.Avahi").build()?;
    let mut signals = MessageStream::for_match_rule(rule, &connection, NonZero::new(256)).await?;
    let rule = MatchRule::builder()
        .msg_type(message::Type::Signal)
        .sender("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .arg(0, "org.freedesktop.Avahi")
        .build()?;
    let mut owner_changes = MessageStream::for_match_rule(rule, &connection, NonZero::new(4)).await?;

    let server = ServerProxy::new(&connection).await?;
    let host = server.get_host_name_fqdn().await?;
    let name = server.get_host_name().await?;
    update(Update::HostName(Some(host.clone())));
    let group = EntryGroupProxy::new(&connection, server.entry_group_new().await?).await?;
    server.service_browser_new(ANY, ANY, SERVICE, "", 0).await?;

    // A computer is found once for each network and kind of address.
    let mut found: BTreeMap<(i32, i32, String), NearbyComputer> = BTreeMap::new();
    let mut announced = None;
    loop {
        let current = *port.borrow_and_update();
        if announced != current {
            group.reset().await?;
            if let Some(port) = current {
                // Another copy on this computer can already have the name.
                for name in [name.clone(), format!("{name} ({port})")] {
                    if group.add_service(ANY, ANY, 0, &name, SERVICE, "", "", port, &[]).await.is_ok() {
                        group.commit().await?;
                        break;
                    }
                }
            }
            announced = current;
        }
        tokio::select! {
            changed = port.changed() => if changed.is_err() { return Ok(()) },
            _ = owner_changes.next() => return Ok(()),
            signal = signals.next() => {
                let Some(signal) = signal.transpose()? else { return Ok(()) };
                let header = signal.header();
                let body = signal.body();
                match header.member().map(|member| member.as_str()) {
                    Some("ItemNew") => {
                        let Ok((interface, protocol, name, service, domain, _)) =
                            body.deserialize::<(i32, i32, String, String, String, u32)>() else { continue };
                        let Ok((.., address, port, _, flags)) =
                            server.resolve_service(interface, protocol, &name, &service, &domain, ANY, 0).await
                            .map(|(a, b, c, d, e, host, _, _, port, text, flags)| (a, b, c, d, e, host, port, text, flags))
                        else { continue };
                        if flags & IS_THIS_COMPUTER != 0 && Some(port) == current { continue }
                        let computer = NearbyComputer { name: name.clone(), address: PeerAddress::new(address, port) };
                        found.insert((interface, protocol, name), computer);
                    }
                    Some("ItemRemove") => {
                        let Ok((interface, protocol, name, ..)) =
                            body.deserialize::<(i32, i32, String, String, String, u32)>() else { continue };
                        found.remove(&(interface, protocol, name));
                    }
                    Some("StateChanged") if header.interface().is_some_and(|i| i.ends_with(".Server")) => {
                        let is_running = body.deserialize::<(i32, String)>().is_ok_and(|(state, _)| state == RUNNING);
                        if is_running && server.get_host_name_fqdn().await? != host { return Ok(()) }
                        continue;
                    }
                    _ => continue,
                }
                let mut nearby: Vec<_> = found.values().cloned().collect();
                nearby.sort();
                nearby.dedup();
                update(Update::Nearby(nearby));
            }
        }
    }
}
