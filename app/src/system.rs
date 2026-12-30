//! What the app shows outside its window: notifications, an icon in the panel, and a count on the launcher.

use std::{cell::RefCell, collections::HashSet};

use gtk::{gio, glib, prelude::*};
use sharething_core::{ChatMessage, Contact, Id, MessageBody};
use tokio::sync::mpsc;

use crate::{APP_ID, format};

/// Shows a system notification for each message that arrives while nobody is looking.
#[derive(Default)]
pub struct Notifier {
    /// By message and contact.
    shown: RefCell<Vec<(Id, Id)>>,
}

impl Notifier {
    pub fn show(&self, app: &gtk::Application, message: &ChatMessage, contact: &Contact) {
        let notification = gio::Notification::new(&contact.name);
        notification.set_body(Some(&match &message.body {
            MessageBody::Text { text } => text.chars().take(500).collect(),
            MessageBody::File { info } => format!("Shared a file: {} ({})", info.name, format::size(info.size)),
        }));
        notification
            .set_default_action_and_target_value("app.show-contact", Some(&contact.id.to_string().to_variant()));
        app.send_notification(Some(&message.id.to_string()), &notification);
        self.shown.borrow_mut().push((message.id, contact.id));
    }

    fn withdraw(&self, app: &gtk::Application, is_gone: impl Fn(&(Id, Id)) -> bool) {
        for (message, _) in self.shown.borrow_mut().extract_if(.., |shown| is_gone(shown)) {
            app.withdraw_notification(&message.to_string());
        }
    }

    /// Clears a conversation's notifications once it has been read.
    pub fn read(&self, app: &gtk::Application, read: Id) {
        self.withdraw(app, |(_, contact)| *contact == read);
    }

    pub fn deleted(&self, app: &gtk::Application, deleted: &HashSet<Id>) {
        self.withdraw(app, |(message, _)| deleted.contains(message));
    }
}

/// Shows how many conversations are waiting. KDE, and docks for GNOME, understand this.
pub fn show_count(app: &gtk::Application, count: usize) {
    let Some(connection) = app.dbus_connection() else { return };
    let properties = glib::VariantDict::new(None);
    properties.insert("count", count as i64);
    properties.insert("count-visible", count > 0);
    let arguments = (format!("application://{APP_ID}.desktop"), properties.end());
    let arguments = glib::Variant::tuple_from_iter([arguments.0.to_variant(), arguments.1]);
    let _ = connection.emit_signal(
        None,
        "/com/canonical/Unity/LauncherEntry",
        "com.canonical.Unity.LauncherEntry",
        "Update",
        Some(&arguments),
    );
}

pub enum TrayAction {
    /// With permission from the desktop to come to the front, if it gave one.
    Show(Option<String>),
    Quit,
}

struct Tray {
    actions: mpsc::UnboundedSender<TrayAction>,
    /// Whether the icon theme has our icon, which follows the color of the panel.
    is_installed: bool,
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        APP_ID.into()
    }

    fn title(&self) -> String {
        "ShareThing".into()
    }

    fn icon_name(&self) -> String {
        if self.is_installed { format!("{APP_ID}-symbolic") } else { String::new() }
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![speech_bubble(22), speech_bubble(44)]
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip { title: "Show ShareThing".into(), ..Default::default() }
    }

    fn activate(&mut self, _: i32, _: i32, token: Option<String>) {
        let _ = self.actions.send(TrayAction::Show(token));
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        let item = |label: &str, action: fn(Option<String>) -> TrayAction| {
            ksni::menu::StandardItem {
                label: label.into(),
                activate: Box::new(move |tray: &mut Self, token| {
                    let _ = tray.actions.send(action(token));
                }),
                ..Default::default()
            }
            .into()
        };
        vec![item("Show ShareThing", TrayAction::Show), item("Quit", |_| TrayAction::Quit)]
    }
}

/// The app's icon in the colors of the app, for when it isn't installed.
fn speech_bubble(size: i32) -> ksni::Icon {
    let is_ink = |x: f64, y: f64| {
        let is_in = |left: f64, top: f64, right: f64, bottom: f64| x >= left && x < right && y >= top && y < bottom;
        let is_plus = is_in(8.0, 4.5, 10.0, 10.5) || is_in(6.0, 6.5, 12.0, 8.5);
        let is_tail = is_in(4.0, 13.0, 8.0, 16.5) && (x - 4.0) / 4.0 + (y - 13.0) / 3.5 < 1.0;
        is_in(1.0, 2.0, 17.0, 13.0) && !is_plus || is_tail
    };
    let data = (0..size * size).flat_map(|index| {
        let place = |pixel: i32| (pixel as f64 + 0.5) * 18.0 / size as f64;
        let color = if is_ink(place(index % size), place(index / size)) { 0 } else { 255 };
        [255, color, color, color]
    });
    ksni::Icon { width: size, height: size, data: data.collect() }
}

/// Shows the icon wherever the desktop has a place for one. GNOME needs an extension for that.
pub async fn show_tray(is_installed: bool) -> Option<(impl Sized, mpsc::UnboundedReceiver<TrayAction>)> {
    use ksni::TrayMethods;
    let (actions, receiver) = mpsc::unbounded_channel();
    let handle = Tray { actions, is_installed }.assume_sni_available(true).spawn().await.ok()?;
    Some((handle, receiver))
}
