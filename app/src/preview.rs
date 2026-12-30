//! A file's name with a picture, its first lines, or its icon.

use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, LazyLock},
    time::Duration,
};

use gtk::{gdk, gdk_pixbuf, gio, glib, pango, prelude::*, subclass::prelude::*};
use sharething_core::{ContentKind, first_lines};
use tokio::{process::Command, runtime::Handle, sync::Semaphore};

use crate::format::highlighted;

/// A small picture or excerpt of a file.
#[derive(Clone, Debug)]
pub enum Preview {
    Picture(gdk::Texture),
    Video(gdk::Texture),
    Text(String),
    /// Nothing to show but the icon and name.
    None,
}

const MAXIMUM_PIXELS: i32 = 720;
/// A picture can be a small file and still take a lot of memory.
const MAXIMUM_SOURCE_PIXELS: i64 = 200_000_000;

async fn load(path: PathBuf) -> Preview {
    // Scrolling fast through many pictures should not keep every processor busy.
    static TURNS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(3)));
    let Ok(_turn) = TURNS.acquire().await else { return Preview::None };

    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let kinds = ContentKind::of_file(&name).unwrap_or_default();
    let is = |kind| kinds.contains(&kind);
    if is(ContentKind::Image) {
        let path = path.clone();
        let picture = tokio::task::spawn_blocking(move || picture(&path)).await.ok().flatten();
        if let Some(texture) = picture {
            return Preview::Picture(texture);
        }
    }
    if is(ContentKind::Pdf) {
        let mut command = Command::new("pdftocairo");
        command.args(["-png", "-singlefile", "-f", "1", "-l", "1", "-scale-to", &MAXIMUM_PIXELS.to_string()]);
        command.arg(&path).arg("-");
        return run(command).await.map_or(Preview::None, Preview::Picture);
    }
    if is(ContentKind::Movie) {
        // A little way in, because many videos start with a black frame.
        for start in ["0.5", "0"] {
            let mut command = Command::new("ffmpeg");
            command.args(["-nostdin", "-v", "error", "-protocol_whitelist", "file,pipe", "-ss", start, "-i"]);
            command.arg(&path).args(["-frames:v", "1", "-vf"]);
            command.arg(format!("scale={MAXIMUM_PIXELS}:{MAXIMUM_PIXELS}:force_original_aspect_ratio=decrease"));
            command.args(["-f", "image2pipe", "-c:v", "png", "-"]);
            if let Some(texture) = run(command).await {
                return Preview::Video(texture);
            }
        }
        return Preview::None;
    }
    if path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("rtf")) {
        return Preview::None;
    }
    tokio::task::spawn_blocking(move || first_lines(&path)).await.ok().flatten().map_or(Preview::None, Preview::Text)
}

/// Runs a program that writes a picture, separately, so that a broken file can't take the app with it.
async fn run(mut command: Command) -> Option<gdk::Texture> {
    command.stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(10), command.output()).await.ok()?.ok()?;
    if output.stdout.is_empty() {
        return None;
    }
    gdk::Texture::from_bytes(&glib::Bytes::from_owned(output.stdout)).ok()
}

fn picture(path: &Path) -> Option<gdk::Texture> {
    let (_, width, height) = gdk_pixbuf::Pixbuf::file_info(path)?;
    if i64::from(width) * i64::from(height) > MAXIMUM_SOURCE_PIXELS {
        return None;
    }
    let is_large = width > MAXIMUM_PIXELS || height > MAXIMUM_PIXELS;
    let pixbuf = if is_large {
        gdk_pixbuf::Pixbuf::from_file_at_scale(path, MAXIMUM_PIXELS, MAXIMUM_PIXELS, true)
    } else {
        gdk_pixbuf::Pixbuf::from_file(path)
    };
    let pixbuf = pixbuf.ok()?;
    let pixbuf = pixbuf.apply_embedded_orientation().unwrap_or(pixbuf);
    let format = if pixbuf.has_alpha() { gdk::MemoryFormat::R8g8b8a8 } else { gdk::MemoryFormat::R8g8b8 };
    let bytes = pixbuf.read_pixel_bytes();
    let stride = pixbuf.rowstride() as usize;
    Some(gdk::MemoryTexture::new(pixbuf.width(), pixbuf.height(), format, &bytes, stride).upcast())
}

/// Recently shown previews, the latest first.
const CACHE_SIZE: usize = 64;
thread_local! {
    static CACHE: RefCell<VecDeque<(PathBuf, Preview)>> = const { RefCell::new(VecDeque::new()) };
}

fn cached(path: &Path) -> Option<Preview> {
    CACHE.with_borrow_mut(|cache| {
        let entry = cache.iter().position(|(known, _)| known == path).and_then(|index| cache.remove(index))?;
        cache.push_front(entry);
        cache.front().map(|(_, preview)| preview.clone())
    })
}

fn remember(path: PathBuf, preview: Preview) {
    CACHE.with_borrow_mut(|cache| {
        cache.retain(|(known, _)| *known != path);
        cache.push_front((path, preview));
        cache.truncate(CACHE_SIZE);
    });
}

pub struct Card<'a> {
    pub name: &'a str,
    /// None while the file is on its way.
    pub path: Option<&'a Path>,
    pub maximum_size: (i32, i32),
    /// Whether to remember the preview. Only for files that don't change.
    pub is_cached: bool,
    /// Text to highlight in the name.
    pub query: &'a str,
}

/// What a file looks like in a conversation, without an outline.
pub fn card(card: Card, runtime: &Handle) -> gtk::Box {
    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.set_size_request(card.maximum_size.0 - 4, -1);
    let picture = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.append(&picture);

    let caption = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    for set_margin in
        [gtk::Box::set_margin_top, gtk::Box::set_margin_bottom, gtk::Box::set_margin_start, gtk::Box::set_margin_end]
    {
        set_margin(&caption, 8);
    }
    let is_folder = card.path.is_some_and(|path| path.is_dir());
    let content_type =
        if is_folder { "inode/directory".into() } else { gio::content_type_guess(Some(card.name), None::<&[u8]>).0 };
    let icon = gtk::Image::from_gicon(&gio::content_type_get_icon(&content_type));
    icon.set_pixel_size(32);
    caption.append(&icon);
    let name = gtk::Label::builder()
        .css_classes(["small"])
        .use_markup(true)
        .label(highlighted(card.name, card.query))
        .xalign(0.0)
        .hexpand(true)
        .max_width_chars(1)
        .build();
    if card.query.is_empty() {
        name.set_ellipsize(pango::EllipsizeMode::Middle);
    } else {
        // Don't cut off a match.
        name.set_wrap(true);
        name.set_wrap_mode(pango::WrapMode::WordChar);
    }
    caption.append(&name);
    root.append(&caption);

    let Some(path) = card.path.filter(|_| !is_folder).map(Path::to_owned) else { return root };
    let maximum_size = card.maximum_size;
    let show = move |preview: Preview| {
        let content: gtk::Widget = match &preview {
            Preview::Picture(texture) => Thumbnail::new(texture, maximum_size).upcast(),
            Preview::Video(texture) => {
                let play = gtk::Image::from_icon_name("media-playback-start-symbolic");
                play.add_css_class("play");
                play.set_halign(gtk::Align::Center);
                play.set_valign(gtk::Align::Center);
                let overlay = gtk::Overlay::builder().child(&Thumbnail::new(texture, maximum_size)).build();
                overlay.add_overlay(&play);
                overlay.upcast()
            }
            Preview::Text(text) => gtk::Label::builder()
                .css_classes(["tiny"])
                .label(text)
                .xalign(0.0)
                .wrap(true)
                .wrap_mode(pango::WrapMode::WordChar)
                .lines(6)
                .ellipsize(pango::EllipsizeMode::End)
                .max_width_chars(1)
                .margin_top(8)
                .margin_bottom(8)
                .margin_start(8)
                .margin_end(8)
                .build()
                .upcast(),
            Preview::None => return,
        };
        icon.set_visible(false);
        picture.append(&content);
        picture.append(&line());
    };
    // Start with the right size when scrolling back to a message.
    if card.is_cached
        && let Some(known) = cached(&path)
    {
        show(known);
        return root;
    }
    let is_cached = card.is_cached;
    let loading = runtime.spawn(load(path.clone()));
    glib::spawn_future_local(async move {
        let Ok(preview) = loading.await else { return };
        if is_cached {
            remember(path, preview.clone());
        }
        show(preview);
    });
    root
}

/// A solid horizontal line.
pub fn line() -> gtk::Box {
    gtk::Box::builder().css_classes(["line"]).build()
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Thumbnail {
        pub texture: RefCell<Option<gdk::Texture>>,
        pub size: Cell<(i32, i32)>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Thumbnail {
        const NAME: &'static str = "ShareThingThumbnail";
        type Type = super::Thumbnail;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for Thumbnail {}

    impl WidgetImpl for Thumbnail {
        fn measure(&self, orientation: gtk::Orientation, _: i32) -> (i32, i32, i32, i32) {
            let (width, height) = self.size.get();
            let size = if orientation == gtk::Orientation::Horizontal { width } else { height };
            (size, size, -1, -1)
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let Some(texture) = self.texture.borrow().clone() else { return };
            let ((width, height), all) = (self.size.get(), self.obj().width());
            let area = gtk::graphene::Rect::new(((all - width) / 2) as f32, 0.0, width as f32, height as f32);
            snapshot.append_scaled_texture(&texture, gtk::gsk::ScalingFilter::Trilinear, &area);
        }
    }
}

glib::wrapper! {
    /// A picture as large as fits. GTK's own widget would take the size of the original.
    pub struct Thumbnail(ObjectSubclass<imp::Thumbnail>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Thumbnail {
    fn new(texture: &gdk::Texture, maximum: (i32, i32)) -> Self {
        let thumbnail: Self = glib::Object::new();
        let (width, height) = (texture.width().max(1) as f64, texture.height().max(1) as f64);
        let scale = ((maximum.0 - 4) as f64 / width).min(maximum.1 as f64 / height);
        thumbnail.imp().size.set(((width * scale).round().max(1.0) as i32, (height * scale).round().max(1.0) as i32));
        thumbnail.imp().texture.replace(Some(texture.clone()));
        thumbnail
    }
}
