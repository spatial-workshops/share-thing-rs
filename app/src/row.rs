//! One text or file in a conversation.

use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use gtk::{gdk, gio, glib, pango, prelude::*};
use sharething_core::{ChatMessage, Id, MessageBody, MessageState};
use tokio::runtime::Handle;

use crate::{
    format,
    preview::{Card, card},
};

/// Everything that a row shows. Rows are drawn again only when this changes.
#[derive(Clone, PartialEq)]
pub struct RowModel {
    pub message: Arc<ChatMessage>,
    /// None if the row belongs to the group above it.
    pub author: Option<String>,
    /// None until the file has arrived.
    pub file: Option<PathBuf>,
    pub progress: Option<f64>,
    /// Text to highlight.
    pub query: String,
    /// Whether this is the first row of what was sent together.
    pub is_first_part: bool,
    /// The editor, while this message is being edited.
    pub editor: Option<gtk::Widget>,
    /// Only one message can be edited at a time.
    pub can_edit: bool,
}

pub enum RowAction {
    Retry(Id),
    Open(PathBuf),
    ShowInFolder(PathBuf),
    SaveAs(PathBuf),
    /// These two have a `ChatMessage::message_id`.
    Edit(Id),
    Delete(Id),
}

pub const CARD_WIDTH: i32 = 280;

type Act = Rc<dyn Fn(RowAction)>;

pub struct MessageRow {
    root: gtk::Overlay,
    model: RefCell<RowModel>,
    toolbar: Rc<RefCell<Option<Toolbar>>>,
    is_hovering: Rc<Cell<bool>>,
    progress: RefCell<Option<gtk::ProgressBar>>,
    act: Act,
    runtime: Handle,
}

impl MessageRow {
    pub fn new(model: RowModel, runtime: Handle, act: Act) -> Self {
        let root = gtk::Overlay::new();
        let toolbar: Rc<RefCell<Option<Toolbar>>> = Rc::default();
        let is_hovering = Rc::new(Cell::new(false));
        let hover = gtk::EventControllerMotion::new();
        hover.connect_contains_pointer_notify(glib::clone!(
            #[strong]
            toolbar,
            #[strong]
            is_hovering,
            move |hover| {
                is_hovering.set(hover.contains_pointer());
                if let Some(toolbar) = &*toolbar.borrow() {
                    toolbar.show(hover.contains_pointer());
                }
            }
        ));
        root.add_controller(hover);
        let row =
            Self { root, model: RefCell::new(model), toolbar, is_hovering, progress: RefCell::default(), act, runtime };
        row.build();
        row
    }

    pub fn widget(&self) -> &gtk::Widget {
        self.root.upcast_ref()
    }

    pub fn show(&self, model: RowModel) {
        let old = self.model.replace(model.clone());
        if old == model {
            return;
        }
        // Many times a second, so without drawing the rest again.
        if let (Some(_), Some(value)) = (old.progress, model.progress)
            && (RowModel { progress: model.progress, ..old }) == model
            && let Some(bar) = &*self.progress.borrow()
        {
            bar.set_fraction(value);
            return;
        }
        self.build();
    }

    fn build(&self) {
        let model = self.model.borrow().clone();
        let message = &model.message;
        if let Some(old) = self.toolbar.take()
            && old.place != Place::Heading
        {
            self.root.remove_overlay(&old.widget);
        }
        self.progress.take();
        self.root.set_child(None::<&gtk::Widget>);

        // The editor in the first row has everything that was sent together.
        if model.editor.is_some() && !model.is_first_part {
            return;
        }
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .margin_top(3)
            .margin_bottom(3)
            .margin_start(16)
            // Text stays clear of the floating filter button.
            .margin_end(52)
            .build();
        self.root.set_child(Some(&content));

        let has_toolbar = message.is_mine && model.editor.is_none();
        if let Some(author) = &model.author {
            let heading = gtk::Box::builder().spacing(8).margin_top(12).build();
            let name = gtk::Label::builder().label(author).css_classes(["bold"]).ellipsize(pango::EllipsizeMode::End);
            heading.append(&name.build());
            heading.append(&small(&format::time(message.sent_at), true));
            if has_toolbar {
                let toolbar = self.new_toolbar(&model);
                heading.append(&toolbar);
                self.toolbar.replace(Some(Toolbar { widget: toolbar, place: Place::Heading }));
            }
            content.append(&heading);
        } else if has_toolbar {
            // Rows without a heading have no time to put it next to.
            let toolbar = gtk::Box::builder().spacing(8).css_classes(["floating"]).valign(gtk::Align::Start).build();
            toolbar.append(&small(&format::time(message.sent_at), true));
            toolbar.append(&self.new_toolbar(&model));
            let is_file = matches!(message.body, MessageBody::File { .. });
            let place = if is_file { Place::File } else { Place::Text };
            self.root.add_overlay(&toolbar);
            self.toolbar.replace(Some(Toolbar { widget: toolbar, place }));
        }
        if let Some(toolbar) = &*self.toolbar.borrow() {
            toolbar.show(self.is_hovering.get());
        }

        if let Some(editor) = &model.editor {
            // It can still be in a row that is about to go.
            editor.unparent();
            content.append(editor);
            return;
        }
        match &message.body {
            MessageBody::Text { text } => {
                let label = gtk::Label::builder()
                    .use_markup(true)
                    .label(format::message(text, &model.query))
                    .wrap(true)
                    .wrap_mode(pango::WrapMode::WordChar)
                    .xalign(0.0)
                    .halign(gtk::Align::Start)
                    .selectable(true)
                    .build();
                content.append(&label);
            }
            MessageBody::File { info } => {
                content.append(&self.file_card(&info.name, &model));
                let details = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                details.append(&small(&format::size(info.size), true));
                if let Some(value) = model.progress {
                    let bar = gtk::ProgressBar::builder()
                        .css_classes(["box"])
                        .fraction(value)
                        .valign(gtk::Align::Center)
                        .build();
                    details.append(&bar);
                    self.progress.replace(Some(bar));
                } else if let Some(path) = model.file.clone() {
                    details.append(&self.link("Save As…", move || RowAction::SaveAs(path.clone())));
                }
                content.append(&details);
            }
        }

        let notes = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        if message.is_edited() && model.is_first_part {
            notes.append(&small("Edited", true));
        }
        match &message.state {
            MessageState::Failed { reason } => {
                let what = if message.is_mine { "Not delivered." } else { "Not received." };
                let note = small(&format!("{what} {reason}"), false);
                note.set_wrap(true);
                notes.append(&note);
                if message.is_mine {
                    let id = message.id;
                    notes.append(&self.link("Try again", move || RowAction::Retry(id)));
                }
            }
            MessageState::Waiting {} if message.is_mine && model.progress.is_none() => {
                let is_edit = message.has_earlier_delivery == Some(true);
                notes.append(&small(if is_edit { "Edit not delivered yet" } else { "Not delivered yet" }, true));
            }
            _ => {}
        }
        if notes.first_child().is_some() {
            content.append(&notes);
        }
    }

    fn link(&self, label: &str, action: impl Fn() -> RowAction + 'static) -> gtk::Button {
        let button = gtk::Button::builder()
            .label(label)
            .css_classes(["link-button", "tiny"])
            .cursor(&pointing_hand())
            .valign(gtk::Align::Center)
            .build();
        let act = self.act.clone();
        button.connect_clicked(move |_| act(action()));
        button
    }

    fn new_toolbar(&self, model: &RowModel) -> gtk::Box {
        let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        toolbar.add_css_class("dim");
        let id = model.message.message_id();
        let edit = self.link("Edit", move || RowAction::Edit(id));
        edit.set_sensitive(model.can_edit);
        if !model.can_edit {
            edit.set_tooltip_text(Some("Finish the edit you started first"));
        }
        toolbar.append(&edit);
        toolbar.append(&self.link("Delete", move || RowAction::Delete(id)));
        toolbar
    }

    /// A shared file. Clicking it opens it.
    fn file_card(&self, name: &str, model: &RowModel) -> gtk::Button {
        let path = model.file.as_deref();
        let content = card(
            Card { name, path, maximum_size: (CARD_WIDTH, 200), is_cached: true, query: &model.query },
            &self.runtime,
        );
        let button = gtk::Button::builder()
            .child(&content)
            .css_classes(["card"])
            .halign(gtk::Align::Start)
            .sensitive(path.is_some())
            .build();
        let Some(path) = path.map(Path::to_owned) else { return button };
        button.set_cursor(Some(&pointing_hand()));

        // Other apps can get the file by dragging it out of the window.
        let drag = gtk::DragSource::new();
        let files = gdk::FileList::from_array(&[gio::File::for_path(&path)]);
        drag.set_content(Some(&gdk::ContentProvider::for_value(&files.to_value())));
        button.add_controller(drag);

        type FileAction = fn(PathBuf) -> RowAction;
        let menu = [
            ("Open", RowAction::Open as FileAction),
            ("Show in Folder", RowAction::ShowInFolder),
            ("Save As…", RowAction::SaveAs),
        ];
        let items = menu.into_iter().map(|(label, action)| {
            let (act, path) = (self.act.clone(), path.clone());
            (label.to_owned(), Box::new(move || act(action(path.clone()))) as Box<dyn Fn()>)
        });
        add_context_menu(&button, items.collect());

        let act = self.act.clone();
        button.connect_clicked(move |_| act(RowAction::Open(path.clone())));
        button
    }
}

#[derive(PartialEq)]
enum Place {
    Heading,
    Text,
    File,
}

/// "Edit" and "Delete", which show while the pointer is over the row.
struct Toolbar {
    widget: gtk::Box,
    place: Place,
}

impl Toolbar {
    /// Without changing the size of anything.
    fn show(&self, is_shown: bool) {
        let full = if self.place == Place::Heading { 0.6 } else { 1.0 };
        self.widget.set_opacity(if is_shown { full } else { 0.0 });
        self.widget.set_can_target(is_shown);
        if self.place == Place::Heading {
            return;
        }
        // Beside a file, or over its corner in a narrow window.
        const BESIDE: i32 = 16 + CARD_WIDTH + 4;
        // Includes the margins of the last time.
        let (_, width, ..) = self.widget.measure(gtk::Orientation::Horizontal, -1);
        let row = self.widget.parent().map_or(0, |row| row.width());
        let is_beside =
            self.place == Place::File && row >= BESIDE + width - self.widget.margin_start() - self.widget.margin_end();
        self.widget.set_halign(if is_beside { gtk::Align::Start } else { gtk::Align::End });
        self.widget.set_margin_start(if is_beside { BESIDE } else { 0 });
        self.widget.set_margin_end(if is_beside { 0 } else { 52 });
    }
}

pub fn pointing_hand() -> gdk::Cursor {
    gdk::Cursor::from_name("pointer", None).expect("every theme has this cursor")
}

fn small(text: &str, is_dim: bool) -> gtk::Label {
    let label = gtk::Label::builder().label(text).css_classes(["tiny"]).xalign(0.0).build();
    if is_dim {
        label.add_css_class("dim");
    }
    label
}

type MenuItem = (String, Box<dyn Fn()>);

/// Shows a menu when a button is clicked with the right mouse button, or when Menu is pressed.
pub fn add_context_menu(button: &gtk::Button, items: Vec<MenuItem>) {
    let actions = gio::SimpleActionGroup::new();
    let menu = gio::Menu::new();
    for (index, (label, perform)) in items.into_iter().enumerate() {
        let action = gio::SimpleAction::new(&format!("item{index}"), None);
        action.connect_activate(move |_, _| perform());
        actions.add_action(&action);
        menu.append(Some(&label), Some(&format!("context.item{index}")));
    }
    let show = Rc::new(glib::clone!(
        #[weak]
        button,
        move |x: f64, y: f64| {
            // In the window, because the button can be replaced while the menu is open.
            let Some(window) = button.root() else { return };
            let point = gtk::graphene::Point::new(x as f32, y as f32);
            let Some(point) = button.compute_point(&window, &point) else { return };
            let popover = gtk::PopoverMenu::from_model(Some(&menu));
            popover.insert_action_group("context", Some(&actions));
            popover.set_parent(&window);
            popover.set_has_arrow(false);
            popover.set_halign(gtk::Align::Start);
            popover.set_pointing_to(Some(&gdk::Rectangle::new(point.x() as i32, point.y() as i32, 1, 1)));
            // The chosen action runs after it closes.
            popover.connect_closed(|popover| {
                let popover = popover.clone();
                glib::idle_add_local_once(move || popover.unparent());
            });
            popover.popup();
        }
    ));
    let click = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
    click.connect_pressed(glib::clone!(
        #[strong]
        show,
        move |click, _, x, y| {
            click.set_state(gtk::EventSequenceState::Claimed);
            show(x, y);
        }
    ));
    button.add_controller(click);
    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        let is_menu =
            key == gdk::Key::Menu || key == gdk::Key::F10 && modifiers.contains(gdk::ModifierType::SHIFT_MASK);
        if is_menu {
            show(0.0, 0.0);
        }
        if is_menu { glib::Propagation::Stop } else { glib::Propagation::Proceed }
    });
    button.add_controller(keys);
}
