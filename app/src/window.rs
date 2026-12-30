//! The window: collaborators, their conversation, the filter bar, and the message field.

use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use gtk::{gdk, gio, glib, prelude::*};
use sharething_core::*;
use tokio::{runtime::Handle, sync::mpsc::UnboundedReceiver};
use tokio_util::sync::CancellationToken;

use crate::{
    composer::{Action, Attachment, Composer, Draft},
    dialogs, format,
    list::{MessageList, Rows, Update},
    preview::line,
    row::{MessageRow, RowAction, RowModel, add_context_menu, pointing_hand},
    system::{Notifier, show_count},
};

type Messages = Arc<Vec<Arc<ChatMessage>>>;

/// The changes being made to a message that was already sent.
struct Edit {
    contact: Id,
    /// A `ChatMessage::message_id`.
    message: Id,
    root: gtk::Box,
    composer: Rc<Composer>,
    problem: gtk::Label,
    /// The message's own files. They have the ID of their entry in the conversation.
    files: HashSet<Id>,
    is_saving: Cell<bool>,
}

/// The messages that a filter found.
#[derive(Clone)]
struct Results {
    filter: MessageFilter,
    messages: Messages,
    /// The conversation's version when it was searched.
    version: u64,
    /// Positions in `messages`.
    matches: Vec<usize>,
}

#[derive(Default)]
struct State {
    selection: Option<Id>,
    drafts: HashMap<Id, Draft>,
    filter: MessageFilter,
    is_filter_shown: bool,
    results: Option<Results>,
    /// The search for these is running or done.
    searched: Option<(Id, MessageFilter, u64)>,
    search: Option<CancellationToken>,
    /// The one message that is being edited. It stays open while another conversation is selected.
    edit: Option<Rc<Edit>>,
    error: Option<String>,
    /// What the list shows.
    listed: Option<Listed>,
    count: usize,
}

#[derive(Clone, PartialEq)]
struct Listed {
    contact: Id,
    filter: MessageFilter,
    version: u64,
    last_sent: Option<Timestamp>,
}

pub struct Ui {
    app: gtk::Application,
    node: Node,
    runtime: Handle,
    notifier: Notifier,
    state: RefCell<State>,
    is_refresh_scheduled: Cell<bool>,

    window: gtk::ApplicationWindow,
    tabs: gtk::Box,
    shown_tabs: RefCell<Vec<Tab>>,
    banners: gtk::Box,
    shown_banners: RefCell<Vec<Banner>>,
    welcome: gtk::Box,
    invitation: gtk::Label,
    conversation: gtk::Box,
    list: OnceCell<MessageList>,
    no_matches: gtk::Label,
    latest: gtk::Button,
    filter_button: gtk::Button,
    explanation: gtk::Label,
    filter_bar: gtk::Box,
    filter_entry: gtk::Entry,
    match_count: gtk::Label,
    clear_filter: gtk::Button,
    kinds: Vec<(ContentKind, gtk::Button)>,
    composer: OnceCell<Rc<Composer>>,
    drop_hint: gtk::Label,
}

#[derive(Clone, PartialEq)]
struct Tab {
    contact: Contact,
    status: ContactStatus,
    is_selected: bool,
}

#[derive(Clone, PartialEq)]
enum Banner {
    Listener(String),
    Notice(String),
    Request(ConnectionRequest),
}

/// The messages of a conversation, or those that match a filter.
struct Source {
    node: Node,
    contact: Contact,
    display_name: String,
    messages: Messages,
    matches: Option<Vec<usize>>,
    query: String,
    edit: Option<Rc<Edit>>,
}

impl Source {
    fn message(&self, index: usize) -> &Arc<ChatMessage> {
        &self.messages[self.matches.as_ref().map_or(index, |matches| matches[index])]
    }
}

impl Rows for Source {
    fn count(&self) -> usize {
        self.matches.as_ref().map_or(self.messages.len(), Vec::len)
    }

    fn id(&self, index: usize) -> Id {
        self.message(index).id
    }

    fn model(&self, index: usize) -> RowModel {
        let message = self.message(index);
        let previous = index.checked_sub(1).map(|index| self.message(index));
        // Messages in a row from the same person share one heading, unless they are five minutes apart.
        let starts_group = previous.is_none_or(|previous| {
            previous.is_mine != message.is_mine || message.sent_at.seconds_since(previous.sent_at) > 300.0
        });
        let edit = self
            .edit
            .as_ref()
            .filter(|edit| message.is_mine && edit.contact == self.contact.id && edit.message == message.message_id());
        RowModel {
            message: message.clone(),
            author: starts_group.then(|| if message.is_mine { &self.display_name } else { &self.contact.name }.clone()),
            file: self.node.file(message, self.contact.id),
            progress: self.node.progress(message.id),
            query: self.query.clone(),
            is_first_part: previous.is_none_or(|previous| previous.message_id() != message.message_id()),
            editor: edit.map(|edit| edit.root.clone().upcast()),
            can_edit: self.edit.is_none(),
        }
    }
}

fn square(icon: &str, label: &str) -> gtk::Button {
    gtk::Button::builder().css_classes(["box", "square"]).icon_name(icon).tooltip_text(label).build()
}

fn padded(orientation: gtk::Orientation) -> gtk::Box {
    gtk::Box::builder()
        .orientation(orientation)
        .spacing(8)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .build()
}

/// A row that scrolls sideways if it doesn't fit.
fn sideways(child: &gtk::Box) -> gtk::ScrolledWindow {
    gtk::ScrolledWindow::builder()
        .child(child)
        .hscrollbar_policy(gtk::PolicyType::External)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .hexpand(true)
        .build()
}

fn empty(container: &gtk::Box) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

fn kind_label(kind: ContentKind) -> (&'static str, &'static str) {
    match kind {
        ContentKind::NoAttachment => ("No attachments", "Messages without a file"),
        ContentKind::Image => ("Images", "Pictures, including GIFs"),
        ContentKind::Gif => ("GIFs", "GIF files"),
        ContentKind::Movie => ("Movies", "Video files"),
        ContentKind::Audio => ("Audio", "Music and recordings"),
        ContentKind::Pdf => ("PDFs", "PDF files"),
        ContentKind::Document => ("Documents", "Word processing, spreadsheets, presentations, and books"),
        ContentKind::Code => ("Code", "Source code, scripts, web pages, and data such as JSON"),
        ContentKind::Markdown => ("Markdown", "Markdown files"),
        ContentKind::Plaintext => ("Plaintext", "Text files that are not code or Markdown"),
        ContentKind::Link => ("URLs", "Messages with a web address"),
        ContentKind::Archive => ("Archives", "Zip files, disk images, and installers"),
        ContentKind::Binary => ("Binary", "Every other file"),
    }
}

fn status_label(status: &ContactStatus) -> &str {
    match status {
        ContactStatus::Online => "Online",
        ContactStatus::Offline => "Offline",
        ContactStatus::AwaitingApproval => "Waiting for them to accept",
        ContactStatus::Declined => "Declined",
        ContactStatus::Problem(problem) => problem,
    }
}

/// Shown above the message field when messages aren't getting through.
fn explain(status: &ContactStatus, name: &str) -> Option<String> {
    match status {
        ContactStatus::Online => None,
        ContactStatus::Offline => {
            Some(format!("{name} is offline. Your messages will be delivered when they're back."))
        }
        ContactStatus::AwaitingApproval => {
            Some(format!("Waiting for {name} to accept. Your messages will be delivered then."))
        }
        ContactStatus::Declined => Some(format!("{name} declined to connect.")),
        ContactStatus::Problem(problem) => Some(problem.clone()),
    }
}

/// For when the app can't start.
pub fn show_problem(app: &gtk::Application, text: &str) {
    let label = gtk::Label::builder().label(text).wrap(true).selectable(true);
    let label = label.margin_top(40).margin_bottom(40).margin_start(40).margin_end(40).build();
    let window = gtk::ApplicationWindow::builder().application(app).title("ShareThing").child(&label);
    window.css_classes(["sharething"]).build().present();
}

impl Ui {
    pub fn new(app: &gtk::Application, node: Node, runtime: Handle) -> Rc<Self> {
        let vertical = || gtk::Box::new(gtk::Orientation::Vertical, 0);
        let ui = Rc::new(Self {
            app: app.clone(),
            node,
            runtime,
            notifier: Notifier::default(),
            state: RefCell::default(),
            is_refresh_scheduled: Cell::new(false),
            window: gtk::ApplicationWindow::builder()
                .application(app)
                .title("ShareThing")
                .icon_name(crate::APP_ID)
                .css_classes(["sharething"])
                .default_width(820)
                .default_height(680)
                .width_request(420)
                .height_request(400)
                .build(),
            tabs: gtk::Box::new(gtk::Orientation::Horizontal, 8),
            shown_tabs: RefCell::default(),
            banners: vertical(),
            shown_banners: RefCell::default(),
            welcome: gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(16)
                .margin_top(24)
                .margin_bottom(24)
                .margin_start(24)
                .margin_end(24)
                .valign(gtk::Align::End)
                .vexpand(true)
                .build(),
            invitation: gtk::Label::builder().xalign(0.0).wrap(true).selectable(true).can_focus(false).build(),
            conversation: vertical(),
            list: OnceCell::new(),
            no_matches: gtk::Label::builder()
                .label("No messages match this filter.")
                .css_classes(["dim"])
                .can_target(false)
                .build(),
            latest: gtk::Button::builder()
                .label("↓ Latest")
                .tooltip_text("Go to the newest message")
                .css_classes(["box", "filled"])
                .build(),
            filter_button: square("view-more-horizontal-symbolic", ""),
            explanation: gtk::Label::builder()
                .css_classes(["small"])
                .xalign(0.0)
                .wrap(true)
                .margin_start(16)
                .margin_end(16)
                .margin_bottom(10)
                .build(),
            filter_bar: vertical(),
            filter_entry: gtk::Entry::builder()
                .placeholder_text("Filter messages and file names")
                .css_classes(["box"])
                .hexpand(true)
                .build(),
            match_count: gtk::Label::builder().css_classes(["small"]).build(),
            clear_filter: square("window-close-symbolic", "Clear the filter"),
            kinds: ContentKind::ALL
                .into_iter()
                .map(|kind| {
                    let (label, explanation) = kind_label(kind);
                    let button = gtk::Button::builder().label(label).tooltip_text(explanation);
                    (kind, button.css_classes(["box", "kind"]).build())
                })
                .collect(),
            composer: OnceCell::new(),
            drop_hint: gtk::Label::builder().css_classes(["drop-hint"]).can_target(false).visible(false).build(),
        });
        ui.build();
        ui.refresh();
        ui
    }

    fn composer(&self) -> &Rc<Composer> {
        self.composer.get().expect("set when created")
    }

    fn list(&self) -> &MessageList {
        self.list.get().expect("set when created")
    }

    /// Calls a method of this when something happens.
    fn callback<A>(self: &Rc<Self>, perform: impl Fn(&Rc<Self>, A) + 'static) -> impl Fn(A) + 'static {
        let this = Rc::downgrade(self);
        move |argument| {
            if let Some(this) = this.upgrade() {
                perform(&this, argument);
            }
        }
    }

    fn on_click(self: &Rc<Self>, button: &gtk::Button, perform: impl Fn(&Rc<Self>) + 'static) {
        let perform = self.callback(move |this, ()| perform(this));
        button.connect_clicked(move |_| perform(()));
    }

    fn build(self: &Rc<Self>) {
        let menu = gio::Menu::new();
        for (label, action) in [
            ("Add Collaborator…", "app.add"),
            ("Filter Messages", "app.filter"),
            ("Settings…", "app.settings"),
            ("Quit", "app.quit"),
        ] {
            menu.append(Some(label), Some(action));
        }
        let header = gtk::HeaderBar::new();
        let menu_button = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&menu)
            .tooltip_text("Menu")
            .primary(true);
        header.pack_end(&menu_button.build());
        self.window.set_titlebar(Some(&header));

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let bar = padded(gtk::Orientation::Horizontal);
        bar.append(&sideways(&self.tabs));
        let add = square("list-add-symbolic", "Add a collaborator");
        self.on_click(&add, |this| this.add_contact());
        bar.append(&add);
        content.append(&bar);
        content.append(&line());
        content.append(&self.banners);

        let hint = gtk::Label::builder().label("Add someone on your network to start sharing.").xalign(0.0).wrap(true);
        self.welcome.append(&hint.build());
        let add = gtk::Button::builder().label("Add Collaborator…").css_classes(["box", "filled"]);
        let add = add.halign(gtk::Align::Start).build();
        self.on_click(&add, |this| this.add_contact());
        self.welcome.append(&add);
        self.welcome.append(&self.invitation);
        content.append(&self.welcome);

        self.build_conversation();
        content.append(&self.conversation);

        let overlay = gtk::Overlay::builder().child(&content).build();
        overlay.add_overlay(&self.drop_hint);
        self.window.set_child(Some(&overlay));
        self.accept_drops();

        self.window.connect_close_request(|window| {
            // Not closed, so that it comes back as it was.
            window.set_visible(false);
            glib::Propagation::Stop
        });
        let read = Rc::new(self.callback(|this, ()| this.refresh()));
        let seen = read.clone();
        self.window.connect_is_active_notify(move |_| read(()));
        self.window.connect_map(move |_| seen(()));
        for button in descendants(&content).into_iter().filter(|widget| widget.is::<gtk::Button>()) {
            button.set_cursor(Some(&pointing_hand()));
        }
    }

    fn build_conversation(self: &Rc<Self>) {
        let act: Rc<dyn Fn(RowAction)> = Rc::new(self.callback(|this, action| this.act(action)));
        let runtime = self.runtime.clone();
        let moved = self.callback(|this, ()| this.latest.set_visible(this.list().is_far_from_end()));
        let list =
            MessageList::new(move |model| MessageRow::new(model, runtime.clone(), act.clone()), move || moved(()));
        let scroller =
            gtk::ScrolledWindow::builder().child(&list).hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).build();
        let _ = self.list.set(list);

        let overlay = gtk::Overlay::builder().child(&scroller).build();
        overlay.add_overlay(&self.no_matches);
        let floating = padded(gtk::Orientation::Horizontal);
        floating.set_halign(gtk::Align::End);
        floating.set_valign(gtk::Align::End);
        self.latest.set_visible(false);
        self.on_click(&self.latest, |this| {
            this.list().scroll_to_end();
            this.latest.set_visible(false);
        });
        self.filter_button.set_child(Some(&filter_icon()));
        self.on_click(&self.filter_button, |this| this.toggle_filter());
        floating.append(&self.latest);
        floating.append(&self.filter_button);
        overlay.add_overlay(&floating);
        self.conversation.append(&overlay);
        self.conversation.append(&self.explanation);
        self.conversation.append(&line());

        let filter = padded(gtk::Orientation::Vertical);
        let first = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        first.append(&self.filter_entry);
        first.append(&self.match_count);
        first.append(&self.clear_filter);
        filter.append(&first);
        let kinds = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        for (kind, button) in &self.kinds {
            let kind = *kind;
            self.on_click(button, move |this| {
                let mut state = this.state.borrow_mut();
                if !state.filter.kinds.remove(&kind) {
                    state.filter.kinds.insert(kind);
                }
                drop(state);
                this.refresh();
            });
            kinds.append(button);
        }
        filter.append(&sideways(&kinds));
        self.filter_bar.append(&filter);
        self.filter_bar.append(&line());
        self.conversation.append(&self.filter_bar);
        self.on_click(&self.clear_filter, |this| {
            this.set_filter(MessageFilter::default());
            this.filter_entry.grab_focus();
        });
        let typed = self.callback(|this, text: String| {
            if this.state.borrow().filter.text != text {
                this.state.borrow_mut().filter.text = text;
                this.refresh();
            }
        });
        self.filter_entry.connect_changed(move |entry| typed(entry.text().into()));
        // Escape clears the filter, and then hides the bar.
        let keys = gtk::EventControllerKey::new();
        let escape = self.callback(|this, ()| {
            if this.state.borrow().filter == MessageFilter::default() {
                this.toggle_filter();
            } else {
                this.set_filter(MessageFilter::default());
            }
        });
        keys.connect_key_pressed(move |_, key, _, _| {
            if key != gdk::Key::Escape {
                return glib::Propagation::Proceed;
            }
            escape(());
            glib::Propagation::Stop
        });
        filter.add_controller(keys);

        let composer = Composer::new(
            self.runtime.clone(),
            false,
            self.callback(|this, action| match action {
                Action::Finish => this.send(),
                Action::ChooseFiles => this.choose_files(this.composer().clone()),
                Action::Cancel => {}
            }),
        );
        for set_margin in [
            gtk::Box::set_margin_top,
            gtk::Box::set_margin_bottom,
            gtk::Box::set_margin_start,
            gtk::Box::set_margin_end,
        ] {
            set_margin(&composer.root, 12);
        }
        self.conversation.append(&composer.root);
        let _ = self.composer.set(composer);
    }

    /// Files dropped anywhere on the window are shared.
    fn accept_drops(self: &Rc<Self>) {
        let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        // Before the message field, which would insert their names.
        drop.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = Rc::downgrade(self);
        drop.connect_accept(move |target, drop| {
            let is_ours = drop.drag().is_some();
            !is_ours
                && target.formats().is_some_and(|formats| formats.match_(&drop.formats()))
                && this.upgrade().is_some_and(|this| this.selected().is_some())
        });
        let show_hint = Rc::new(self.callback(|this, is_shown: bool| {
            if let Some(contact) = this.selected() {
                this.drop_hint.set_label(&format!("Share with {}", contact.name));
            }
            this.drop_hint.set_visible(is_shown);
        }));
        let show = show_hint.clone();
        drop.connect_enter(move |_, _, _| {
            show(true);
            gdk::DragAction::COPY
        });
        drop.connect_leave(move |_| show_hint(false));
        let this = Rc::downgrade(self);
        drop.connect_drop(move |_, value, _, _| {
            let (Some(this), Ok(files)) = (this.upgrade(), value.get::<gdk::FileList>()) else { return false };
            this.drop_hint.set_visible(false);
            this.composer().attach(&files.files());
            this.composer().focus();
            true
        });
        self.window.add_controller(drop);
    }

    pub fn handle_events(self: &Rc<Self>, mut events: UnboundedReceiver<Event>) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            while let Some(event) = events.recv().await {
                match event {
                    Event::Changed => this.schedule_refresh(),
                    Event::Received(message, contact) => {
                        if !this.is_seen() {
                            this.notifier.show(&this.app, &message, &contact);
                        }
                    }
                    Event::Deleted(messages) => this.notifier.deleted(&this.app, &messages),
                }
            }
        });
    }

    /// Many changes can come at once, and drawing once is enough for all of them.
    fn schedule_refresh(self: &Rc<Self>) {
        if !self.is_refresh_scheduled.replace(true) {
            let refresh = self.callback(|this, ()| {
                this.is_refresh_scheduled.set(false);
                this.refresh();
            });
            glib::timeout_add_local_once(Duration::from_millis(16), move || refresh(()));
        }
    }

    // MARK: Actions

    pub fn present(&self) {
        self.window.present();
    }

    /// Whether the user is looking at the window. A hidden one can still count as active.
    fn is_seen(&self) -> bool {
        self.window.is_active() && self.window.is_visible()
    }

    pub fn set_activation_token(&self, token: &str) {
        self.window.set_startup_id(token);
    }

    fn selected(&self) -> Option<Contact> {
        let selection = self.state.borrow().selection?;
        self.node.contacts().into_iter().find(|contact| contact.id == selection)
    }

    fn select(self: &Rc<Self>, contact: Option<Id>) {
        let old = self.state.borrow().selection;
        if old == contact {
            return;
        }
        let draft = self.composer().draft();
        let new = {
            let mut state = self.state.borrow_mut();
            if let Some(old) = old {
                state.drafts.insert(old, draft);
            }
            state.selection = contact;
            contact.and_then(|contact| state.drafts.remove(&contact)).unwrap_or_default()
        };
        self.composer().set_draft(new);
        self.set_filter(MessageFilter::default());
        self.composer().focus();
    }

    /// Shows the newest messages with a collaborator.
    pub fn show_contact(self: &Rc<Self>, contact: Id) {
        if self.node.contacts().iter().any(|known| known.id == contact) {
            self.select(Some(contact));
            self.set_filter(MessageFilter::default());
            self.list().scroll_to_end();
        }
    }

    pub fn add_contact(self: &Rc<Self>) {
        let added = self.callback(|this, contact| this.select(Some(contact)));
        dialogs::edit_contact(&self.window, &self.node, None, added);
    }

    pub fn show_settings(self: &Rc<Self>) {
        dialogs::settings(&self.window, &self.node);
    }

    fn set_filter(self: &Rc<Self>, filter: MessageFilter) {
        let text = filter.text.clone();
        self.state.borrow_mut().filter = filter;
        if self.filter_entry.text() != text {
            self.filter_entry.set_text(&text);
        }
        self.refresh();
    }

    /// Hiding the filter bar also clears the filter, so that no messages are missing without a visible reason.
    pub fn toggle_filter(self: &Rc<Self>) {
        let is_shown = !self.state.borrow().is_filter_shown && self.selected().is_some();
        self.state.borrow_mut().is_filter_shown = is_shown;
        self.set_filter(MessageFilter::default());
        if is_shown {
            self.filter_entry.grab_focus();
        } else {
            self.composer().focus();
        }
    }

    fn show_error(self: &Rc<Self>, error: String) {
        self.state.borrow_mut().error = Some(error);
        self.refresh();
    }

    fn send(self: &Rc<Self>) {
        let Some(contact) = self.selected().map(|contact| contact.id) else { return };
        let draft = self.composer().draft();
        let text = draft.text.trim();
        let message = Id::new();
        if !text.is_empty()
            && let Err(error) = self.node.send_text(text, contact, Some(message))
        {
            return self.show_error(error.0);
        }
        self.composer().set_draft(Draft::default());
        self.composer().focus();
        // Show the message that is being sent.
        self.set_filter(MessageFilter::default());
        let this = self.clone();
        glib::spawn_future_local(async move {
            for attachment in draft.attachments {
                if let Err(error) = this.node.send_file(&attachment.path, contact, Some(message)).await {
                    let name = attachment.path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    this.return_attachment(contact, attachment);
                    this.show_error(format!("{name} wasn't shared: {error}"));
                }
            }
        });
    }

    /// Puts a file that couldn't be sent back in the draft.
    fn return_attachment(self: &Rc<Self>, contact: Id, attachment: Attachment) {
        if self.state.borrow().selection == Some(contact) {
            let mut draft = self.composer().draft();
            draft.attachments.push(attachment);
            self.composer().set_draft(draft);
        } else {
            self.state.borrow_mut().drafts.entry(contact).or_default().attachments.push(attachment);
        }
    }

    fn choose_files(self: &Rc<Self>, composer: Rc<Composer>) {
        let dialog = gtk::FileDialog::builder().title("Share files").accept_label("Share").build();
        let window = self.window.clone();
        glib::spawn_future_local(async move {
            if let Ok(files) = dialog.open_multiple_future(Some(&window)).await {
                let files: Vec<gio::File> = files.iter().flatten().collect();
                composer.attach(&files);
                composer.focus();
            }
        });
    }

    fn act(self: &Rc<Self>, action: RowAction) {
        let Some(contact) = self.selected() else { return };
        match action {
            RowAction::Retry(message) => self.node.retry(message, contact.id),
            RowAction::Open(path) => self.launch(path, false),
            RowAction::ShowInFolder(path) => self.launch(path, true),
            RowAction::SaveAs(path) => self.save_as(path),
            RowAction::Edit(message) => self.edit(message, &contact),
            RowAction::Delete(message) => {
                let explanation = self.explain_deletion(message, &contact);
                let node = self.node.clone();
                let delete = move || node.delete_message(message, contact.id);
                dialogs::confirm(&self.window, "Delete this message?", &explanation, "Delete Message", delete);
            }
        }
    }

    /// Opens a file with the app for it, or the folder it is in.
    fn launch(self: &Rc<Self>, path: PathBuf, is_folder: bool) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(path)));
            let result = if is_folder {
                launcher.open_containing_folder_future(Some(&this.window)).await
            } else {
                launcher.launch_future(Some(&this.window)).await
            };
            if let Err(error) = result
                && !error.matches(gtk::DialogError::Dismissed)
            {
                this.show_error(format!("The file couldn't be opened: {error}"));
            }
        });
    }

    fn save_as(self: &Rc<Self>, path: PathBuf) {
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let dialog = gtk::FileDialog::builder().title("Save As").initial_name(name).build();
        if let Some(downloads) = glib::user_special_dir(glib::UserDirectory::Downloads) {
            dialog.set_initial_folder(Some(&gio::File::for_path(downloads)));
        }
        let this = self.clone();
        glib::spawn_future_local(async move {
            let Ok(destination) = dialog.save_future(Some(&this.window)).await else { return };
            // The dialog has already asked about replacing an existing file.
            let flags = gio::FileCopyFlags::OVERWRITE | gio::FileCopyFlags::TARGET_DEFAULT_PERMS;
            let (copy, _) = gio::File::for_path(path).copy_future(&destination, flags, glib::Priority::DEFAULT);
            if let Err(error) = copy.await {
                this.show_error(format!("The file wasn't saved: {error}"));
            }
        });
    }

    // MARK: Editing and deleting

    fn edit(self: &Rc<Self>, message: Id, contact: &Contact) {
        let parts = self.node.parts(message, contact.id);
        if parts.is_empty() || self.state.borrow().edit.is_some() {
            return;
        }
        let mut draft = Draft::default();
        for part in &parts {
            match &part.body {
                MessageBody::Text { text } => draft.text = text.clone(),
                MessageBody::File { .. } => {
                    let path = self.node.file(part, contact.id);
                    draft.attachments.extend(path.map(|path| Attachment { id: part.id, path }));
                }
            }
        }
        let composer = Composer::new(
            self.runtime.clone(),
            true,
            self.callback(|this, action| {
                let Some(edit) = this.state.borrow().edit.clone().filter(|edit| !edit.is_saving.get()) else { return };
                match action {
                    Action::Finish => this.finish_edit(edit),
                    Action::ChooseFiles => this.choose_files(edit.composer.clone()),
                    Action::Cancel => this.end_edit(),
                }
            }),
        );
        composer.set_recipient(&contact.name);
        let files = draft.attachments.iter().map(|attachment| attachment.id).collect();
        composer.set_draft(draft);
        let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let problem = gtk::Label::builder().css_classes(["tiny"]).xalign(0.0).wrap(true).visible(false).build();
        root.append(&composer.root);
        root.append(&problem);
        let edit = Edit { contact: contact.id, message, root, composer, problem, files, is_saving: Cell::new(false) };
        let edit = Rc::new(edit);
        self.state.borrow_mut().edit = Some(edit.clone());
        self.refresh();
        // Once it is in the window.
        glib::idle_add_local_once(move || edit.composer.focus());
    }

    fn finish_edit(self: &Rc<Self>, edit: Rc<Edit>) {
        edit.is_saving.set(true);
        edit.root.set_sensitive(false);
        let this = self.clone();
        glib::spawn_future_local(async move {
            let draft = edit.composer.draft();
            let (kept, added): (Vec<_>, Vec<_>) =
                draft.attachments.into_iter().partition(|attachment| edit.files.contains(&attachment.id));
            let removed =
                edit.files.iter().filter(|id| kept.iter().all(|attachment| attachment.id != **id)).copied().collect();
            let added: Vec<PathBuf> = added.into_iter().map(|attachment| attachment.path).collect();
            let result = this.node.edit_message(edit.message, edit.contact, &draft.text, &removed, &added).await;
            edit.is_saving.set(false);
            edit.root.set_sensitive(true);
            match result {
                Ok(()) => this.end_edit(),
                Err(error) => {
                    edit.problem.set_label(&format!("The message wasn't changed. {error}"));
                    edit.problem.set_visible(true);
                }
            }
        });
    }

    fn end_edit(self: &Rc<Self>) {
        let edit = self.state.borrow_mut().edit.take();
        drop(edit);
        self.refresh();
        self.composer().focus();
    }

    fn explain_deletion(&self, message: Id, contact: &Contact) -> String {
        let parts = self.node.parts(message, contact.id);
        let files = parts.iter().filter(|part| matches!(part.body, MessageBody::File { .. })).count();
        let what = match (files, parts.len() - files) {
            (0, _) => "The message is".to_owned(),
            (1, 0) => "The file is".to_owned(),
            (_, 0) => format!("The {files} files are"),
            (1, _) => "The message and its file are".to_owned(),
            _ => format!("The message and its {files} files are"),
        };
        let name = &contact.name;
        if self.node.accepts_changes(contact.id) == Some(false) {
            format!(
                "{what} removed from your computer. {name} needs a newer version of ShareThing before their copy can \
                 be removed."
            )
        } else if self.node.status(contact.id) == ContactStatus::Online {
            format!("{what} removed from your computer and from {name}'s.")
        } else {
            format!("{what} removed from your computer now, and from {name}'s when you're connected again.")
        }
    }

    // MARK: Showing

    /// Makes everything in the window show what the node and the state say.
    fn refresh(self: &Rc<Self>) {
        let contacts = self.node.contacts();
        let is_known = |id: Id| contacts.iter().any(|contact| contact.id == id);
        if !self.state.borrow().selection.is_some_and(is_known) {
            let gone = self.state.borrow_mut().selection.take();
            if let Some(gone) = gone {
                self.composer().set_draft(Draft::default());
                self.state.borrow_mut().drafts.remove(&gone);
            }
            if let Some(first) = contacts.first() {
                return self.select(Some(first.id));
            }
        }
        let gone = self.state.borrow_mut().edit.take_if(|edit| !is_known(edit.contact));
        drop(gone);

        self.refresh_tabs(&contacts);
        self.refresh_banners();
        let selected = self.selected();
        self.welcome.set_visible(selected.is_none());
        self.conversation.set_visible(selected.is_some());
        self.invitation.set_label(&dialogs::invitation(&self.node, self.node.port()));
        if let Some(contact) = &selected {
            self.composer().set_recipient(&contact.name);
            let explanation = explain(&self.node.status(contact.id), &contact.name);
            self.explanation.set_visible(explanation.is_some());
            self.explanation.set_label(&explanation.unwrap_or_default());
            self.search(contact.id);
            self.refresh_filter_bar();
            self.refresh_list(contact);
        }
        self.mark_read(selected);
    }

    fn refresh_tabs(self: &Rc<Self>, contacts: &[Contact]) {
        let selection = self.state.borrow().selection;
        let tabs: Vec<Tab> = contacts
            .iter()
            .map(|contact| Tab {
                contact: Contact { last_seen: None, ..contact.clone() },
                status: self.node.status(contact.id),
                is_selected: selection == Some(contact.id),
            })
            .collect();
        if *self.shown_tabs.borrow() == tabs {
            return;
        }
        // Changing the ones that are there keeps the focus and the pointer on them.
        if self.shown_tabs.borrow().len() != tabs.len() {
            empty(&self.tabs);
            self.shown_tabs.borrow_mut().clear();
            for _ in &tabs {
                self.tabs.append(&gtk::Box::new(gtk::Orientation::Horizontal, 0));
            }
        }
        let holders = children(&self.tabs).into_iter().filter_map(|child| child.downcast::<gtk::Box>().ok());
        for (index, (tab, holder)) in tabs.iter().zip(holders).enumerate() {
            if self.shown_tabs.borrow().get(index) != Some(tab) {
                let had_focus = holder.focus_child().is_some();
                empty(&holder);
                let button = self.tab(tab);
                holder.append(&button);
                if had_focus {
                    button.grab_focus();
                }
            }
        }
        self.shown_tabs.replace(tabs);
    }

    fn tab(self: &Rc<Self>, tab: &Tab) -> gtk::Button {
        let contact = &tab.contact;
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let dot = gtk::Box::builder().css_classes(["dot"]).valign(gtk::Align::Center).build();
        if tab.status == ContactStatus::Online {
            dot.add_css_class("online");
        }
        content.append(&dot);
        let name = gtk::Label::builder()
            .label(&contact.name)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .max_width_chars(20)
            .build();
        content.append(&name);
        if contact.has_unread {
            name.add_css_class("bold");
            content.append(&gtk::Label::builder().label("•").css_classes(["bold"]).build());
        }
        let status = status_label(&tab.status);
        let button = gtk::Button::builder()
            .child(&content)
            .css_classes(["box"])
            .tooltip_text(format!("{}\n{status}", contact.address))
            .cursor(&pointing_hand())
            .build();
        if tab.is_selected {
            button.add_css_class("filled");
        }
        let unread = if contact.has_unread { ", unread messages" } else { "" };
        let label = format!("{}, {status}{unread}", contact.name);
        button.update_property(&[gtk::accessible::Property::Label(&label)]);
        let id = contact.id;
        self.on_click(&button, move |this| this.select(Some(id)));

        let edit = self.callback(move |this, ()| {
            let contact = this.node.contacts().into_iter().find(|contact| contact.id == id);
            if contact.is_some() {
                dialogs::edit_contact(&this.window, &this.node, contact, |_| {});
            }
        });
        let name = contact.name.clone();
        let remove = self.callback(move |this, ()| {
            let node = this.node.clone();
            dialogs::confirm(
                &this.window,
                &format!("Remove {name}?"),
                "This deletes your copy of the conversation, including its files. Save any files you need first.",
                "Remove",
                move || node.remove_contact(id),
            );
        });
        add_context_menu(
            &button,
            vec![
                ("Edit…".to_owned(), Box::new(move || edit(()))),
                ("Remove…".to_owned(), Box::new(move || remove(()))),
            ],
        );
        button
    }

    fn refresh_banners(self: &Rc<Self>) {
        let mut banners = Vec::new();
        banners.extend(self.node.listener_problem().map(Banner::Listener));
        let error = self.state.borrow().error.clone();
        banners.extend(error.or_else(|| self.node.notice()).map(Banner::Notice));
        banners.extend(self.node.requests().into_iter().map(Banner::Request));
        if *self.shown_banners.borrow() == banners {
            return;
        }
        empty(&self.banners);
        for banner in &banners {
            let row = padded(gtk::Orientation::Horizontal);
            let text = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(2).hexpand(true).build();
            let label = |text: &str| {
                gtk::Label::builder()
                    .label(text)
                    .xalign(0.0)
                    .wrap(true)
                    .wrap_mode(gtk::pango::WrapMode::WordChar)
                    .build()
            };
            type Perform = Box<dyn Fn(&Rc<Ui>)>;
            let button = |label: &str, perform: Perform| {
                let button = gtk::Button::builder().label(label).css_classes(["box"]).valign(gtk::Align::Center);
                let button = button.cursor(&pointing_hand()).build();
                self.on_click(&button, perform);
                button
            };
            row.append(&text);
            match banner {
                Banner::Listener(problem) => {
                    text.append(&label(problem));
                    row.append(&button("Settings…", Box::new(|this| this.show_settings())));
                }
                Banner::Notice(notice) => {
                    text.append(&label(notice));
                    let dismiss = |this: &Rc<Self>| {
                        this.state.borrow_mut().error = None;
                        this.node.dismiss_notice();
                    };
                    row.append(&button("Dismiss", Box::new(dismiss)));
                }
                Banner::Request(request) => {
                    let title = label(&format!("{} wants to share with you", request.name));
                    title.add_css_class("bold");
                    text.append(&title);
                    let address = label(&request.address.to_string());
                    address.add_css_class("small");
                    text.append(&address);
                    let peer = request.peer_id.clone();
                    row.append(&button("Decline", Box::new(move |this| this.node.decline_request(&peer))));
                    let peer = request.peer_id.clone();
                    let accept = move |this: &Rc<Self>| {
                        let contact = this.node.accept_request(&peer);
                        if contact.is_some() {
                            this.select(contact);
                        }
                    };
                    let accept = button("Accept", Box::new(accept));
                    accept.add_css_class("filled");
                    row.append(&accept);
                }
            }
            self.banners.append(&row);
            self.banners.append(&line());
        }
        self.shown_banners.replace(banners);
    }

    /// Finds the messages that match the filter, in the background. The previous results stay until then.
    fn search(self: &Rc<Self>, contact: Id) {
        let mut state = self.state.borrow_mut();
        let filter = state.filter.applied();
        if filter.is_empty() {
            state.results = None;
            state.searched = None;
            if let Some(search) = state.search.take() {
                search.cancel();
            }
            return;
        }
        let version = self.node.version(contact);
        let wanted = Some((contact, filter.clone(), version));
        if state.searched == wanted {
            return;
        }
        state.searched = wanted;
        let cancelled = CancellationToken::new();
        if let Some(search) = state.search.replace(cancelled.clone()) {
            search.cancel();
        }
        let this = self.clone();
        glib::spawn_future_local(async move {
            let messages = this.node.messages(contact);
            let search = this.node.search(filter.clone(), messages.clone(), contact, cancelled.clone());
            let Some(matches) = search.await.filter(|_| !cancelled.is_cancelled()) else { return };
            this.state.borrow_mut().results = Some(Results { filter, messages, version, matches });
            this.refresh();
        });
    }

    fn refresh_filter_bar(&self) {
        let state = self.state.borrow();
        self.filter_bar.set_visible(state.is_filter_shown);
        let label = if state.is_filter_shown { "Hide the filter bar" } else { "Filter messages" };
        self.filter_button.set_tooltip_text(Some(label));
        set_class(&self.filter_button, "filled", state.is_filter_shown);
        self.clear_filter.set_sensitive(state.filter != MessageFilter::default());
        for (kind, button) in &self.kinds {
            set_class(button, "filled", state.filter.kinds.contains(kind));
        }
        let count = state.results.as_ref().map(|results| results.matches.len());
        let is_too_short = state.filter.is_text_too_short();
        self.match_count.set_visible(is_too_short || count.is_some());
        set_class(&self.match_count, "dim", is_too_short);
        self.match_count.set_label(&if is_too_short {
            format::too_short_hint()
        } else {
            count.map(format::matches).unwrap_or_default()
        });
        self.no_matches.set_visible(count == Some(0));
    }

    fn refresh_list(&self, contact: &Contact) {
        let current = self.node.messages(contact.id);
        let version = self.node.version(contact.id);
        let last_sent = current.iter().rfind(|message| message.is_mine).map(|message| message.sent_at);
        let (results, edit, old) = {
            let state = self.state.borrow();
            (state.results.clone(), state.edit.clone(), state.listed.clone())
        };
        let (filter, version, messages, matches) = match results {
            // Messages change in place as they are delivered. After one was added, edited, or
            // deleted, positions are out of date until the next search finishes.
            Some(results) if results.version == version => (results.filter, version, current, Some(results.matches)),
            Some(results) => (results.filter, results.version, results.messages, Some(results.matches)),
            None => (MessageFilter::default(), version, current, None),
        };
        let query = filter.query().to_owned();
        let listed = Listed { contact: contact.id, filter, version, last_sent };
        let update = match &old {
            Some(old) if old.contact == listed.contact && old.filter == listed.filter => {
                // Not when the newest one was deleted, which leaves an earlier date.
                let is_sent = listed.last_sent > old.last_sent;
                if is_sent {
                    self.list().scroll_to_end();
                }
                if old.version == listed.version { Update::Refresh } else { Update::List }
            }
            _ => Update::Restart,
        };
        self.state.borrow_mut().listed = Some(listed);
        let source = Source {
            node: self.node.clone(),
            contact: contact.clone(),
            display_name: self.node.display_name(),
            messages,
            matches,
            query,
            edit,
        };
        self.list().update(Rc::new(source), update);
        self.latest.set_visible(self.list().is_far_from_end());
    }

    /// Marks what is on screen as read, and counts the rest on the launcher.
    fn mark_read(&self, selected: Option<Contact>) {
        // A filter can hide new messages.
        if self.is_seen()
            && self.state.borrow().filter.is_empty()
            && let Some(contact) = selected
        {
            self.notifier.read(&self.app, contact.id);
            if contact.has_unread {
                self.node.mark_read(contact.id);
            }
        }
        let unread = self.node.contacts().iter().filter(|contact| contact.has_unread).count();
        let count = unread + self.node.requests().len();
        if self.state.borrow_mut().count != count {
            self.state.borrow_mut().count = count;
            show_count(&self.app, count);
        }
    }
}

fn set_class(widget: &impl IsA<gtk::Widget>, class: &str, is_set: bool) {
    if is_set {
        widget.add_css_class(class);
    } else {
        widget.remove_css_class(class);
    }
}

fn children(widget: &impl IsA<gtk::Widget>) -> Vec<gtk::Widget> {
    std::iter::successors(widget.first_child(), |child| child.next_sibling()).collect()
}

fn descendants(widget: &impl IsA<gtk::Widget>) -> Vec<gtk::Widget> {
    children(widget).into_iter().flat_map(|child| [descendants(&child), vec![child]].concat()).collect()
}

/// Three lines, each shorter than the one above it.
fn filter_icon() -> gtk::DrawingArea {
    let icon = gtk::DrawingArea::builder().content_width(16).content_height(16).build();
    icon.set_halign(gtk::Align::Center);
    icon.set_valign(gtk::Align::Center);
    icon.set_draw_func(|icon, context, _, _| {
        let color = icon.color();
        context.set_source_rgba(color.red().into(), color.green().into(), color.blue().into(), color.alpha().into());
        for (inset, y) in [(1.0, 3.0), (3.0, 7.0), (5.0, 11.0)] {
            context.rectangle(inset, y, 16.0 - 2.0 * inset, 2.0);
        }
        let _ = context.fill();
    });
    icon
}
