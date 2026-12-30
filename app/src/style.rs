//! Black on white, or white on black in dark mode, with the Lexend font.

use std::{cell::RefCell, path::Path};

use gtk::{gdk, gio, glib, prelude::*};

/// Behind text that matches the filter, and around what a click would act on.
pub const HIGHLIGHT: &str = "#ff9900";

const CSS: &str = include_str!("style.css");
const FONTS: [(&str, &[u8]); 2] = [
    ("Lexend-Regular.ttf", include_bytes!("../fonts/Lexend-Regular.ttf")),
    ("Lexend-SemiBold.ttf", include_bytes!("../fonts/Lexend-SemiBold.ttf")),
];

#[link(name = "fontconfig")]
unsafe extern "C" {
    fn FcConfigAppFontAddFile(config: *mut std::ffi::c_void, file: *const std::ffi::c_char) -> std::ffi::c_int;
}

/// Makes the font available to this app. Must come before anything draws text.
pub fn load_fonts(folder: &Path) {
    for (name, data) in FONTS {
        let path = folder.join(name);
        let is_there = std::fs::read(&path).is_ok_and(|found| found == data);
        if !is_there && std::fs::create_dir_all(folder).and_then(|()| std::fs::write(&path, data)).is_err() {
            eprintln!("ShareThing couldn't write its font to {}. Another one is used.", folder.display());
            return;
        }
        let Ok(path) = std::ffi::CString::new(path.into_os_string().into_encoded_bytes()) else { return };
        // SAFETY: The path is a valid C string, and fontconfig takes null for its current configuration.
        unsafe { FcConfigAppFontAddFile(std::ptr::null_mut(), path.as_ptr()) };
    }
}

/// Applies the style, and follows the system between light and dark.
pub fn follow_system() {
    let Some(display) = gdk::Display::default() else { return };
    let provider = gtk::CssProvider::new();
    gtk::style_context_add_provider_for_display(&display, &provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 100);
    let settings = gtk::Settings::for_display(&display);
    // The style builds on GTK's own theme, not on what a desktop such as KDE replaces it with.
    settings.set_gtk_theme_name(Some("Default"));
    let show = move |is_dark: bool| {
        let (ink, paper) = if is_dark { ("#ffffff", "#000000") } else { ("#000000", "#ffffff") };
        // GTK 4.20 replaced the setting.
        let scheme = settings
            .find_property("gtk-interface-color-scheme")
            .and_then(|property| glib::EnumClass::with_type(property.value_type()))
            .and_then(|schemes| schemes.to_value_by_nick(if is_dark { "dark" } else { "light" }));
        match scheme {
            Some(scheme) => settings.set_property_from_value("gtk-interface-color-scheme", &scheme),
            None => settings.set_gtk_application_prefer_dark_theme(is_dark),
        }
        provider.load_from_string(&CSS.replace("@ink", ink).replace("@paper", paper).replace("@highlight", HIGHLIGHT));
    };
    show(false);
    glib::spawn_future_local(async move {
        if let Err(error) = follow_portal(show).await {
            eprintln!("ShareThing can't tell whether the system uses dark mode: {error}");
        }
    });
}

thread_local! {
    /// Keeps telling about changes for as long as the app runs.
    static PORTAL: RefCell<Option<gio::DBusProxy>> = const { RefCell::new(None) };
}

/// GNOME, KDE, and others all tell their color scheme through the desktop portal.
async fn follow_portal(show: impl Fn(bool) + 'static) -> Result<(), glib::Error> {
    const NAMESPACE: &str = "org.freedesktop.appearance";
    const KEY: &str = "color-scheme";
    let portal = gio::DBusProxy::for_bus_future(
        gio::BusType::Session,
        gio::DBusProxyFlags::NONE,
        None,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
    )
    .await?;
    let arguments = (NAMESPACE, KEY).to_variant();
    let answer = portal.call_future("Read", Some(&arguments), gio::DBusCallFlags::NONE, 5000).await?;
    // The value is in a variant in another variant.
    let mut value = answer.child_value(0);
    while value.is::<glib::Variant>() {
        value = value.child_value(0);
    }
    show(value.get::<u32>() == Some(1));
    // Sender, name, and arguments of a signal.
    portal.connect_local("g-signal", false, move |values| {
        if values[2].get::<&str>() == Ok("SettingChanged")
            && let Ok(arguments) = values[3].get::<glib::Variant>()
            && let Some((namespace, key, value)) = arguments.get::<(String, String, glib::Variant)>()
            && namespace == NAMESPACE
            && key == KEY
        {
            show(value.get::<u32>() == Some(1));
        }
        None
    });
    PORTAL.set(Some(portal));
    Ok(())
}
