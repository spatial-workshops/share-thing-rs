//! ShareThing for Linux: messages and files for people on the same local network.

mod composer;
mod dialogs;
mod format;
mod list;
mod preview;
mod row;
mod style;
mod system;
mod window;

use std::path::PathBuf;

use gtk::{gio, glib, prelude::*};
use sharething_core::{Id, Node, ShareError, Timing};

pub const APP_ID: &str = "com.spatial_workshops.ShareThing";

const USAGE: &str = "\
Usage: sharething [--port PORT] [--data-folder FOLDER]

  --port PORT            Listen on this port instead of the one in Settings
  --data-folder FOLDER   Keep everything in this folder instead of the usual one

With --data-folder, this runs next to another copy of ShareThing.";

struct Options {
    port: Option<u16>,
    data_folder: Option<PathBuf>,
}

fn parse(mut arguments: impl Iterator<Item = std::ffi::OsString>) -> Option<Options> {
    let mut options = Options { port: None, data_folder: None };
    while let Some(argument) = arguments.next() {
        match argument.to_str()? {
            "--port" => options.port = Some(arguments.next()?.to_str()?.parse().ok()?),
            "--data-folder" => options.data_folder = Some(std::path::absolute(arguments.next()?).ok()?),
            _ => return None,
        }
    }
    Some(options)
}

fn main() -> glib::ExitCode {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("ShareThing {}", env!("CARGO_PKG_VERSION"));
        return glib::ExitCode::SUCCESS;
    }
    let Some(options) = parse(std::env::args_os().skip(1)) else {
        eprintln!("{USAGE}");
        return glib::ExitCode::from(2);
    };
    // A second copy with its own data must not hand over to the first.
    let flags = if options.data_folder.is_some() {
        gio::ApplicationFlags::NON_UNIQUE
    } else {
        gio::ApplicationFlags::empty()
    };
    let app = gtk::Application::builder().application_id(APP_ID).flags(flags).build();
    glib::set_application_name("ShareThing");
    app.connect_startup(move |app| {
        style::load_fonts(&glib::user_cache_dir().join("sharething/fonts"));
        style::follow_system();
        start(app, &options);
    });
    // The arguments have been handled.
    app.run_with_args::<&str>(&[])
}

fn start(app: &gtk::Application, options: &Options) {
    let folder = options.data_folder.clone().unwrap_or_else(|| glib::user_data_dir().join("sharething"));
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build();
    let opened = runtime.map_err(ShareError::from).and_then(|runtime| {
        let name = glib::real_name().to_string_lossy().trim().to_owned();
        let name = if name.is_empty() || name == "Unknown" { "Me".to_owned() } else { name };
        let node = Node::open(&folder, &name, options.port, Timing::default(), runtime.handle().clone())?;
        Ok((runtime, node))
    });
    let (runtime, (node, events)) = match opened {
        Ok(opened) => opened,
        Err(error) => {
            let text = format!("ShareThing couldn't open its data in {}.\n\n{error}", folder.display());
            eprintln!("{text}");
            app.connect_activate(move |app| window::show_problem(app, &text));
            return;
        }
    };
    node.start();
    let ui = window::Ui::new(app, node.clone(), runtime.handle().clone());
    ui.handle_events(events);

    let handle = runtime.handle().clone();
    let is_installed = gtk::gdk::Display::default()
        .is_some_and(|display| gtk::IconTheme::for_display(&display).has_icon(&format!("{APP_ID}-symbolic")));
    glib::spawn_future_local(glib::clone!(
        #[strong]
        app,
        #[strong]
        ui,
        async move {
            let Ok(Some((_tray, mut actions))) = handle.spawn(system::show_tray(is_installed)).await else { return };
            while let Some(action) = actions.recv().await {
                match action {
                    system::TrayAction::Show(token) => {
                        // Without it, Wayland only says that the window would like attention.
                        if let Some(token) = token {
                            ui.set_activation_token(&token);
                        }
                        ui.present();
                    }
                    system::TrayAction::Quit => app.quit(),
                }
            }
        }
    ));

    let show_contact = gio::SimpleAction::new("show-contact", Some(glib::VariantTy::STRING));
    show_contact.connect_activate(glib::clone!(
        #[strong]
        ui,
        move |_, target| {
            if let Some(contact) = target.and_then(|target| target.str()).and_then(Id::parse) {
                ui.show_contact(contact);
            }
            ui.present();
        }
    ));
    app.add_action(&show_contact);
    for (name, key, perform) in [
        ("add", "<Control>n", window::Ui::add_contact as fn(&std::rc::Rc<window::Ui>)),
        ("settings", "<Control>comma", window::Ui::show_settings),
        ("filter", "<Control>f", window::Ui::toggle_filter),
    ] {
        let action = gio::SimpleAction::new(name, None);
        let ui = ui.clone();
        action.connect_activate(move |_, _| {
            ui.present();
            perform(&ui);
        });
        app.add_action(&action);
        app.set_accels_for_action(&format!("app.{name}"), &[key]);
    }
    let quit = gio::SimpleAction::new("quit", None);
    quit.connect_activate(glib::clone!(
        #[weak]
        app,
        move |_, _| app.quit()
    ));
    app.add_action(&quit);
    app.set_accels_for_action("app.quit", &["<Control>q"]);
    app.set_accels_for_action("window.close", &["<Control>w"]);

    app.connect_activate(move |_| ui.present());
    // Keep receiving when the window is closed.
    let running = std::cell::RefCell::new(Some((runtime, app.hold())));
    app.connect_shutdown(move |_| {
        node.stop();
        if let Some((runtime, _)) = running.take() {
            runtime.shutdown_timeout(std::time::Duration::from_millis(500));
        }
    });
}
