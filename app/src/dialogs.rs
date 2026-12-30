//! Small windows that ask for something.

use std::rc::Rc;

use gtk::{gdk, glib, prelude::*};
use sharething_core::{Contact, Id, Node, PeerAddress};

struct Dialog {
    window: gtk::Window,
    content: gtk::Box,
    confirm: gtk::Button,
}

impl Dialog {
    fn new(parent: &gtk::ApplicationWindow, title: &str, action: &str) -> Self {
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(16)
            .margin_top(8)
            .margin_bottom(24)
            .margin_start(24)
            .margin_end(24)
            .build();
        let heading = gtk::Label::builder().label(title).css_classes(["large", "bold"]).xalign(0.0).wrap(true);
        content.append(&heading.build());
        let window = gtk::Window::builder()
            .transient_for(parent)
            .modal(true)
            .destroy_with_parent(true)
            .title(title)
            .css_classes(["sharething"])
            .default_width(400)
            .resizable(false)
            .child(&content)
            .build();
        // The heading already says what this is.
        let bar = gtk::HeaderBar::builder().title_widget(&gtk::Label::new(None)).build();
        window.set_titlebar(Some(&bar));
        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed(glib::clone!(
            #[weak]
            window,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, key, _, _| {
                if key != gdk::Key::Escape {
                    return glib::Propagation::Proceed;
                }
                window.close();
                glib::Propagation::Stop
            }
        ));
        window.add_controller(keys);
        let confirm = gtk::Button::builder().label(action).css_classes(["box", "filled"]).build();
        Self { window, content, confirm }
    }

    fn text(&self, text: &str) -> gtk::Label {
        let label = gtk::Label::builder().label(text).xalign(0.0).wrap(true).max_width_chars(40).build();
        self.content.append(&label);
        label
    }

    fn field(&self, label: &str, prompt: &str, text: &str) -> gtk::Entry {
        let group = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let entry = gtk::Entry::builder()
            .text(text)
            .placeholder_text(prompt)
            .css_classes(["box"])
            .activates_default(true)
            .build();
        let label = gtk::Label::builder().label(label).css_classes(["small", "bold"]).xalign(0.0).build();
        label.set_mnemonic_widget(Some(&entry));
        group.append(&label);
        group.append(&entry);
        self.content.append(&group);
        entry
    }

    /// Adds the buttons, and shows the window.
    fn show(self, perform: impl Fn() + 'static) {
        let buttons = gtk::Box::builder().spacing(8).halign(gtk::Align::End).build();
        let cancel = gtk::Button::builder().label("Cancel").css_classes(["box"]).build();
        let window = &self.window;
        cancel.connect_clicked(glib::clone!(
            #[weak]
            window,
            move |_| window.close()
        ));
        self.confirm.connect_clicked(glib::clone!(
            #[weak]
            window,
            move |_| {
                window.close();
                perform();
            }
        ));
        buttons.append(&cancel);
        buttons.append(&self.confirm);
        self.content.append(&buttons);
        self.window.set_default_widget(Some(&self.confirm));
        self.window.present();
    }
}

/// Asks before something that can't be undone.
pub fn confirm(
    parent: &gtk::ApplicationWindow, title: &str, explanation: &str, action: &str, perform: impl Fn() + 'static,
) {
    let dialog = Dialog::new(parent, title, action);
    dialog.text(explanation);
    dialog.show(perform);
}

/// Adds a collaborator, or edits one. `added` is called with a new one.
pub fn edit_contact(
    parent: &gtk::ApplicationWindow, node: &Node, contact: Option<Contact>, added: impl Fn(Id) + 'static,
) {
    let is_new = contact.is_none();
    let dialog = Dialog::new(
        parent,
        if is_new { "Add a collaborator" } else { "Edit collaborator" },
        if is_new { "Add" } else { "Save" },
    );
    let (old_name, old_address) =
        contact.as_ref().map(|c| (c.name.clone(), c.address.to_string())).unwrap_or_default();

    let nearby = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .column_spacing(8)
        .row_spacing(8)
        .max_children_per_line(3)
        .build();
    let nearby_group = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let label = gtk::Label::builder().label("On your network").css_classes(["small", "bold"]).xalign(0.0).build();
    nearby_group.append(&label);
    nearby_group.append(&nearby);
    dialog.content.append(&nearby_group);

    let name = dialog.field("Name", "Alex", &old_name);
    let address = dialog.field("Address", "mycomputer.local or 192.168.1.20", &old_address);
    let hint = dialog.text("");
    hint.add_css_class("small");

    // Others can come and go while this is open.
    let show_nearby = glib::clone!(
        #[strong]
        node,
        #[weak]
        name,
        #[weak]
        address,
        move || {
            let computers = if is_new { node.nearby() } else { Vec::new() };
            let labels: Vec<String> = computers.iter().map(|computer| computer.address.to_string()).collect();
            let mut shown = Vec::new();
            while let Some(child) = nearby.child_at_index(shown.len() as i32) {
                shown.push(child.widget_name().to_string());
            }
            if shown != labels {
                nearby.remove_all();
                for (computer, label) in computers.into_iter().zip(labels) {
                    let button = gtk::Button::builder().label(&label).css_classes(["box"]).build();
                    button.connect_clicked(glib::clone!(
                        #[weak]
                        name,
                        #[weak]
                        address,
                        #[strong]
                        label,
                        move |_| {
                            address.set_text(&label);
                            if name.text().is_empty() {
                                name.set_text(&computer.name);
                            }
                            name.grab_focus();
                        }
                    ));
                    let child = gtk::FlowBoxChild::builder().child(&button).focusable(false).name(label).build();
                    nearby.append(&child);
                }
            }
            nearby_group.set_visible(nearby.child_at_index(0).is_some());
        }
    );
    show_nearby();
    let timer = glib::timeout_add_seconds_local(1, move || {
        show_nearby();
        glib::ControlFlow::Continue
    });
    let timer = std::cell::Cell::new(Some(timer));
    dialog.window.connect_destroy(move |_| {
        if let Some(timer) = timer.take() {
            timer.remove();
        }
    });

    let check = {
        let (name, address, confirm) = (name.clone(), address.clone(), dialog.confirm.clone());
        Rc::new(move || {
            let is_valid = PeerAddress::parse(&address.text()).is_some();
            hint.set_label(&if address.text().is_empty() || is_valid {
                format!(
                    "Port {} is used unless you add another, like 192.168.1.20:8888.",
                    PeerAddress::DEFAULT_PORT
                )
            } else {
                "Enter a hostname or an IP address.".to_owned()
            });
            confirm.set_sensitive(is_valid && !name.text().trim().is_empty());
        })
    };
    check();
    for entry in [&name, &address] {
        let check = check.clone();
        entry.connect_changed(move |_| check());
    }
    name.grab_focus();
    let node = node.clone();
    dialog.show(move || {
        let Some(address) = PeerAddress::parse(&address.text()) else { return };
        match &contact {
            Some(contact) => node.update_contact(contact.id, name.text().trim(), address),
            None => added(node.add_contact(name.text().trim(), address)),
        }
    });
}

pub fn settings(parent: &gtk::ApplicationWindow, node: &Node) {
    let dialog = Dialog::new(parent, "Settings", "Save");
    let name = dialog.field("Your name", "", &node.display_name());
    let port = dialog.field("Port", &PeerAddress::DEFAULT_PORT.to_string(), &node.port().to_string());
    let hint = dialog.text("");
    hint.add_css_class("small");
    hint.set_selectable(true);
    hint.set_can_focus(false);
    let parsed = {
        let port = port.clone();
        move || port.text().parse::<u16>().ok().filter(|port| *port >= 1024)
    };
    let check = {
        let (name, node, confirm, parsed) = (name.clone(), node.clone(), dialog.confirm.clone(), parsed.clone());
        Rc::new(move || {
            let port = parsed();
            let address = invitation(&node, port.unwrap_or(node.port()));
            let problem = if port.is_none() { "\nChoose a port from 1024 to 65535." } else { "" };
            hint.set_label(&format!("{address}{problem}"));
            confirm.set_sensitive(port.is_some() && !name.text().trim().is_empty());
        })
    };
    check();
    for entry in [&name, &port] {
        let check = check.clone();
        entry.connect_changed(move |_| check());
    }
    let node = node.clone();
    dialog.show(move || {
        if let Some(port) = parsed() {
            node.update_settings(name.text().trim(), port);
        }
    });
}

/// How others can add this computer.
pub fn invitation(node: &Node, port: u16) -> String {
    match node.host_name() {
        Some(host) => format!("Others can add you as {}", PeerAddress::new(host, port)),
        None => "Avahi isn't running, so others can only add you by your IP address.".to_owned(),
    }
}
