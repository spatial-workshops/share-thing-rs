//! Where a message is written, or changed after it was sent.

use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
};

use gtk::{gdk, gio, glib, prelude::*};
use sharething_core::Id;
use tokio::runtime::Handle;

use crate::preview::{Card, card};

#[derive(Clone)]
pub struct Attachment {
    pub id: Id,
    pub path: PathBuf,
}

/// What has been typed and attached but not sent.
#[derive(Clone, Default)]
pub struct Draft {
    pub text: String,
    pub attachments: Vec<Attachment>,
}

impl Draft {
    pub fn is_empty(&self) -> bool {
        self.attachments.is_empty() && self.text.trim().is_empty()
    }
}

pub enum Action {
    /// Send, or make the changes.
    Finish,
    Cancel,
    ChooseFiles,
}

pub struct Composer {
    pub root: gtk::Box,
    field: gtk::TextView,
    placeholder: gtk::Label,
    finish: gtk::Button,
    files: gtk::Box,
    files_scroller: gtk::ScrolledWindow,
    attachments: RefCell<Vec<Attachment>>,
    /// While a draft is being replaced.
    is_loading: Cell<bool>,
    runtime: Handle,
}

impl Composer {
    /// `is_edit` is for changing a message that was already sent.
    pub fn new(runtime: Handle, is_edit: bool, act: impl Fn(Action) + 'static) -> Rc<Self> {
        let act = Rc::new(act);
        let root = gtk::Box::new(gtk::Orientation::Vertical, 12);
        let files = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        let files_scroller = gtk::ScrolledWindow::builder()
            .child(&files)
            .hscrollbar_policy(gtk::PolicyType::External)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .visible(false)
            .build();
        root.append(&files_scroller);

        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        root.append(&row);
        let button = |label: &str, action: fn() -> Action| {
            let button = gtk::Button::builder().label(label).css_classes(["box"]).valign(gtk::Align::End).build();
            let act = act.clone();
            button.connect_clicked(move |_| act(action()));
            button
        };
        let add = gtk::Button::builder()
            .css_classes(["box", "square"])
            .icon_name("list-add-symbolic")
            .tooltip_text("Share a file")
            .valign(gtk::Align::End)
            .build();
        add.connect_clicked(glib::clone!(
            #[strong]
            act,
            move |_| act(Action::ChooseFiles)
        ));
        row.append(&add);

        let field = gtk::TextView::builder()
            .wrap_mode(gtk::WrapMode::WordChar)
            .accepts_tab(false)
            .top_margin(5)
            .bottom_margin(5)
            .left_margin(10)
            .right_margin(10)
            .build();
        field.update_property(&[gtk::accessible::Property::Label("Message")]);
        let scroller = gtk::ScrolledWindow::builder()
            .child(&field)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(156)
            .build();
        let placeholder = gtk::Label::builder()
            .css_classes(["placeholder"])
            .halign(gtk::Align::Start)
            .valign(gtk::Align::Start)
            .margin_start(10)
            .margin_top(5)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .can_target(false)
            .build();
        let overlay = gtk::Overlay::builder().child(&scroller).css_classes(["field"]).hexpand(true).build();
        overlay.add_overlay(&placeholder);
        row.append(&overlay);

        let finish = button(if is_edit { "Done" } else { "Send" }, || Action::Finish);
        finish.add_css_class("filled");
        row.append(&finish);
        if is_edit {
            row.append(&button("Cancel", || Action::Cancel));
        }

        let composer = Rc::new(Self {
            root,
            field,
            placeholder,
            finish,
            files,
            files_scroller,
            attachments: RefCell::default(),
            is_loading: Cell::new(false),
            runtime,
        });

        // Return sends; Shift-Return or Alt-Return starts a new line.
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = Rc::downgrade(&composer);
        keys.connect_key_pressed(move |keys, key, _, modifiers| {
            let Some(this) = this.upgrade() else { return glib::Propagation::Proceed };
            match key {
                gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::ISO_Enter if this.field.has_focus() => {
                    if modifiers.intersects(gdk::ModifierType::SHIFT_MASK | gdk::ModifierType::ALT_MASK) {
                        this.field.buffer().insert_interactive_at_cursor("\n", true);
                        this.field.scroll_mark_onscreen(&this.field.buffer().get_insert());
                    } else if let Some(event) = keys.current_event()
                        && this.field.im_context_filter_keypress(&event)
                    {
                        // Return chose a word in an input method, such as for Japanese.
                    } else if !this.draft().is_empty() {
                        act(Action::Finish);
                    }
                    glib::Propagation::Stop
                }
                gdk::Key::Escape if is_edit => {
                    act(Action::Cancel);
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
        composer.root.add_controller(keys);

        let this = Rc::downgrade(&composer);
        composer.field.buffer().connect_changed(move |_| {
            if let Some(this) = this.upgrade() {
                this.changed();
            }
        });
        // Pasting files copied in a file manager shares them.
        let this = Rc::downgrade(&composer);
        composer.field.connect_paste_clipboard(move |field| {
            let clipboard = field.clipboard();
            if !clipboard.formats().contains_type(gdk::FileList::static_type()) {
                return;
            }
            field.stop_signal_emission_by_name("paste-clipboard");
            let this = this.clone();
            let read = clipboard.read_value_future(gdk::FileList::static_type(), glib::Priority::DEFAULT);
            glib::spawn_future_local(async move {
                if let Some(files) = read.await.ok().and_then(|value| value.get::<gdk::FileList>().ok())
                    && let Some(this) = this.upgrade()
                {
                    this.attach(&files.files());
                }
            });
        });
        composer.changed();
        composer
    }

    pub fn set_recipient(&self, name: &str) {
        self.placeholder.set_label(&format!("Message {name}"));
    }

    pub fn focus(&self) {
        self.field.grab_focus();
    }

    pub fn draft(&self) -> Draft {
        let buffer = self.field.buffer();
        let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), true).into();
        Draft { text, attachments: self.attachments.borrow().clone() }
    }

    pub fn set_draft(self: &Rc<Self>, draft: Draft) {
        self.is_loading.set(true);
        self.field.buffer().set_text(&draft.text);
        self.is_loading.set(false);
        self.attachments.replace(draft.attachments);
        self.show_attachments();
    }

    /// Only files on this computer. Those on a server count if the desktop makes them available as such.
    pub fn attach(self: &Rc<Self>, files: &[gio::File]) {
        let paths = files.iter().filter_map(|file| file.path());
        self.attachments.borrow_mut().extend(paths.map(|path| Attachment { id: Id::new(), path }));
        self.show_attachments();
    }

    fn show_attachments(self: &Rc<Self>) {
        while let Some(child) = self.files.first_child() {
            self.files.remove(&child);
        }
        for Attachment { id, path } in self.attachments.borrow().iter().cloned() {
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let content = card(
                Card { name: &name, path: Some(&path), maximum_size: (160, 100), is_cached: false, query: "" },
                &self.runtime,
            );
            let frame = gtk::Box::builder().css_classes(["field"]).valign(gtk::Align::End).build();
            frame.append(&content);
            let remove = gtk::Button::builder()
                .css_classes(["box", "remove"])
                .icon_name("window-close-symbolic")
                .tooltip_text(format!("Remove {name}"))
                .halign(gtk::Align::End)
                .valign(gtk::Align::Start)
                .build();
            let this = Rc::downgrade(self);
            remove.connect_clicked(move |_| {
                if let Some(this) = this.upgrade() {
                    this.attachments.borrow_mut().retain(|attachment| attachment.id != id);
                    this.show_attachments();
                    this.focus();
                }
            });
            let overlay = gtk::Overlay::builder().child(&frame).valign(gtk::Align::End).hexpand(false).build();
            overlay.add_overlay(&remove);
            self.files.append(&overlay);
        }
        self.files_scroller.set_visible(!self.attachments.borrow().is_empty());
        self.changed();
    }

    fn changed(&self) {
        if self.is_loading.get() {
            return;
        }
        let draft = self.draft();
        self.placeholder.set_visible(draft.text.is_empty());
        self.finish.set_sensitive(!draft.is_empty());
    }
}
