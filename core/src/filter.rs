use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    path::PathBuf,
    sync::Arc,
};

use linkify::{LinkFinder, LinkKind};
use unicode_normalization::char::{decompose_canonical, is_combining_mark};

use crate::{
    models::{ChatMessage, MessageBody},
    text::first_lines,
};

/// A general type of content that a conversation can be filtered by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ContentKind {
    NoAttachment,
    Image,
    Gif,
    Movie,
    Audio,
    Pdf,
    Document,
    Code,
    Markdown,
    Plaintext,
    Link,
    Archive,
    Binary,
}

const CODE_FILE_NAMES: &str = "makefile dockerfile gemfile rakefile podfile procfile brewfile jenkinsfile";

const EXTENSIONS: [(ContentKind, &str); 10] = [
    (ContentKind::Gif, "gif"),
    (
        ContentKind::Image,
        "png jpg jpeg jpe jfif heic heif webp avif jxl tif tiff bmp svg svgz ico icns psd xcf raw dng cr2 cr3 nef arw \
         orf rw2 raf jp2 tga exr hdr",
    ),
    (ContentKind::Pdf, "pdf"),
    (ContentKind::Markdown, "md markdown mdown mkd mdx"),
    (ContentKind::Plaintext, "txt text log"),
    (
        ContentKind::Code,
        "swift m mm h hpp hh c cc cpp cxx cs java kt kts scala go rs zig js mjs cjs jsx ts mts cts tsx vue svelte \
         py pyi ipynb rb php pl pm lua r jl dart ex exs erl hs ml clj lisp el sh bash zsh fish ps1 bat cmd sql \
         html htm css scss sass less json jsonl json5 xml yaml yml toml ini cfg conf plist gradle cmake mk \
         tf proto graphql glsl metal wgsl asm s diff patch spec service desktop",
    ),
    (ContentKind::Movie, "mkv webm avi wmv flv mov mp4 m4v mpg mpeg ogv 3gp m2ts"),
    (ContentKind::Audio, "mp3 m4a wav aif aiff aac flac ogg oga opus mid midi wma caf"),
    (
        ContentKind::Document,
        "doc docx dot dotx xls xlsx xlsm csv tsv ppt pptx pages numbers key odt ods odp rtf rtfd epub",
    ),
    (ContentKind::Archive, "zip gz tgz tar bz2 tbz xz zst 7z rar dmg pkg iso jar img rpm deb flatpak"),
];

/// The part of a file name after its last dot. Empty if there is none.
fn extension(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => extension,
        _ => "",
    }
}

impl ContentKind {
    pub const ALL: [ContentKind; 13] = [
        Self::NoAttachment,
        Self::Image,
        Self::Gif,
        Self::Movie,
        Self::Audio,
        Self::Pdf,
        Self::Document,
        Self::Code,
        Self::Markdown,
        Self::Plaintext,
        Self::Link,
        Self::Archive,
        Self::Binary,
    ];

    /// What a file's name says about its content. A GIF is also an image. None if the name says nothing.
    pub fn of_file(name: &str) -> Option<&'static [ContentKind]> {
        let name = name.to_lowercase();
        let extension = extension(&name);
        if extension.is_empty() {
            return CODE_FILE_NAMES.split(' ').any(|known| known == name).then_some(&[Self::Code]);
        }
        let (kind, _) =
            EXTENSIONS.iter().find(|(_, known)| known.split_whitespace().any(|known| known == extension))?;
        Some(match kind {
            Self::Gif => &[Self::Image, Self::Gif],
            Self::Image => &[Self::Image],
            Self::Pdf => &[Self::Pdf],
            Self::Markdown => &[Self::Markdown],
            Self::Plaintext => &[Self::Plaintext],
            Self::Code => &[Self::Code],
            Self::Movie => &[Self::Movie],
            Self::Audio => &[Self::Audio],
            Self::Document => &[Self::Document],
            _ => &[Self::Archive],
        })
    }
}

/// Which messages of a conversation to show: those that contain the text and are of any of the kinds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MessageFilter {
    pub text: String,
    pub kinds: HashSet<ContentKind>,
}

impl MessageFilter {
    /// Shorter text matches too much to be useful, and is ignored.
    pub const MINIMUM_TEXT_LENGTH: usize = 3;

    /// The text to look for, without spaces around it. Empty if it is too short.
    pub fn query(&self) -> &str {
        let text = self.text.trim();
        if text.chars().count() < Self::MINIMUM_TEXT_LENGTH { "" } else { text }
    }

    /// Whether some text was entered, but not enough to look for.
    pub fn is_text_too_short(&self) -> bool {
        !self.text.trim().is_empty() && self.query().is_empty()
    }

    pub fn is_empty(&self) -> bool {
        self.query().is_empty() && self.kinds.is_empty()
    }

    /// The same filter without text that has no effect.
    pub fn applied(&self) -> Self {
        Self { text: self.query().to_owned(), kinds: self.kinds.clone() }
    }

    /// The positions of the messages that match. None if `is_cancelled` says so.
    ///
    /// `file` tells where a message's file is, to tell text from binary if its name doesn't.
    pub(crate) fn matches(
        &self,
        messages: &[Arc<ChatMessage>],
        file: impl Fn(&ChatMessage) -> Option<PathBuf>,
        is_cancelled: impl Fn() -> bool,
    ) -> Option<Vec<usize>> {
        let query = fold(self.query());
        let mut known: HashMap<String, Option<&'static [ContentKind]>> = HashMap::new();
        let mut result = Vec::new();
        for (index, message) in messages.iter().enumerate() {
            if index % 256 == 0 && is_cancelled() {
                return None;
            }
            if !query.is_empty() {
                let text = match &message.body {
                    MessageBody::Text { text } => text,
                    MessageBody::File { info } => &info.name,
                };
                if find_folded(&fold(text), &query, 0).is_none() {
                    continue;
                }
            }
            let is_of_kind = |kind| self.kinds.contains(&kind);
            let matches = self.kinds.is_empty()
                || match &message.body {
                    MessageBody::Text { text } => {
                        is_of_kind(ContentKind::NoAttachment)
                            || is_of_kind(ContentKind::Link) && find_links(text).iter().any(|link| link.is_web())
                    }
                    MessageBody::File { info } => {
                        let key = match extension(&info.name) {
                            "" => info.name.clone(),
                            extension => format!(".{extension}"),
                        };
                        match known.entry(key).or_insert_with(|| ContentKind::of_file(&info.name)) {
                            Some(kinds) => kinds.iter().any(|kind| is_of_kind(*kind)),
                            // Don't open files for nothing.
                            None if !is_of_kind(ContentKind::Plaintext) && !is_of_kind(ContentKind::Binary) => false,
                            None if file(message).and_then(|path| first_lines(&path)).is_some() => {
                                is_of_kind(ContentKind::Plaintext)
                            }
                            None => is_of_kind(ContentKind::Binary),
                        }
                    }
                };
            if matches {
                result.push(index);
            }
        }
        Some(result)
    }
}

/// Lowercase letters with their accents apart, so that both ways to write "é" are the same, and where each one is.
fn fold(text: &str) -> Vec<(char, usize)> {
    let mut folded = Vec::with_capacity(text.len());
    for (index, c) in text.char_indices() {
        if c.is_ascii() {
            folded.push((c.to_ascii_lowercase(), index));
        } else {
            for lower in c.to_lowercase() {
                decompose_canonical(lower, |part| folded.push((part, index)));
            }
        }
    }
    folded
}

fn find_folded(text: &[(char, usize)], query: &[(char, usize)], from: usize) -> Option<usize> {
    (from..(text.len() + 1).saturating_sub(query.len())).find(|start| {
        let end = start + query.len();
        text[*start..end].iter().zip(query).all(|(a, b)| a.0 == b.0)
            // "e" is not a match for the first half of "é".
            && text.get(end).is_none_or(|next| !is_combining_mark(next.0))
    })
}

/// Every place where `query` occurs in `text`, whatever the case.
pub fn ranges(query: &str, text: &str) -> Vec<Range<usize>> {
    if query.is_empty() {
        return Vec::new();
    }
    let (folded, query) = (fold(text), fold(query));
    let mut ranges = Vec::new();
    let mut from = 0;
    while let Some(start) = find_folded(&folded, &query, from) {
        from = start + query.len();
        ranges.push(folded[start].1..folded.get(from).map_or(text.len(), |next| next.1));
    }
    ranges
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundLink {
    pub range: Range<usize>,
    pub url: String,
}

impl FoundLink {
    fn is_web(&self) -> bool {
        !self.url.starts_with("mailto:")
    }
}

/// What an address without `https://` can end in. Others are more likely a file name, such as `main.rs`.
const DOMAINS: &str = "com org net edu gov mil int io dev app ai info biz me tv xyz site online tech cloud page blog \
                       shop store design studio art space news live link wiki uk us ca au nz ie de fr es it nl be ch \
                       at dk se no fi pl cz pt gr jp cn kr in br mx ar za eu";

/// Finds web and email addresses in text.
pub fn find_links(text: &str) -> Vec<FoundLink> {
    let mut finder = LinkFinder::new();
    finder.url_must_have_scheme(false);
    finder
        .links(text)
        .filter_map(|link| {
            let found = link.as_str();
            let url = match (link.kind(), found.split_once("://")) {
                (LinkKind::Email, _) => format!("mailto:{found}"),
                (_, Some((scheme, _))) if ["http", "https"].contains(&scheme.to_lowercase().as_str()) => {
                    found.to_owned()
                }
                (_, None) => {
                    let host = found.split(['/', '?', '#', ':']).next()?.to_lowercase();
                    let domain = host.rsplit('.').next()?;
                    let is_known = DOMAINS.split_whitespace().any(|known| known == domain);
                    (is_known || host.starts_with("www.")).then(|| format!("https://{found}"))?
                }
                _ => return None,
            };
            Some(FoundLink { range: link.start()..link.end(), url })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{FileInfo, Id, MessageState, Timestamp};
    use ContentKind::*;

    fn message(body: MessageBody) -> Arc<ChatMessage> {
        Arc::new(ChatMessage {
            id: Id::new(),
            order: 1,
            sent_at: Timestamp::now(),
            is_mine: true,
            body,
            state: MessageState::COMPLETE,
            part: None,
            revision: None,
            has_earlier_delivery: None,
        })
    }

    fn text(text: &str) -> Arc<ChatMessage> {
        message(MessageBody::text(text))
    }

    fn file(name: &str) -> Arc<ChatMessage> {
        message(MessageBody::File { info: FileInfo { name: name.into(), size: 1 } })
    }

    fn filter(text: &str, kinds: &[ContentKind]) -> MessageFilter {
        MessageFilter { text: text.into(), kinds: kinds.iter().copied().collect() }
    }

    fn matches(filter: MessageFilter, messages: &[Arc<ChatMessage>]) -> Vec<usize> {
        filter.matches(messages, |_| None, || false).unwrap()
    }

    #[test]
    fn finds_text_and_file_names_in_any_case() {
        let messages = [text("The Budget is done"), file("BUDGET.xlsx"), text("Lunch?"), file("a.png")];
        assert_eq!(matches(filter(" budget ", &[]), &messages), [0, 1]);
        assert_eq!(matches(filter("budget", &[Document]), &messages), [1]);
        assert_eq!(matches(filter("", &[Document, Image]), &messages), [1, 3]);
        assert_eq!(matches(filter("", &[NoAttachment]), &messages), [0, 2]);
        assert_eq!(matches(filter("", &[NoAttachment, Image]), &messages), [0, 2, 3]);
        assert!(filter("  ", &[]).is_empty());
        assert_eq!(filter("budget", &[]).matches(&messages, |_| None, || true), None);
    }

    #[test]
    fn ignores_text_under_three_characters() {
        let messages = [text("The Budget is done"), file("notes.md")];
        assert!(filter(" bu ", &[]).is_empty() && filter(" bu ", &[]).is_text_too_short());
        assert!(!filter("bud", &[]).is_empty() && !filter("", &[]).is_text_too_short());
        assert_eq!(matches(filter("bu", &[Markdown]), &messages), [1]);
        assert_eq!(filter("bu", &[Markdown]).applied(), filter("", &[Markdown]));
    }

    #[test]
    fn finds_every_place_to_highlight() {
        // The last one is written the way macOS writes file names, with the accent apart.
        let text = "Été, ÉTÉ 👩‍👩‍👧 e\u{301}te\u{301}.";
        let found: Vec<&str> = ranges("été", text).into_iter().map(|range| &text[range]).collect();
        assert_eq!(found, ["Été", "ÉTÉ", "e\u{301}te\u{301}"]);
        assert!(ranges("", text).is_empty());
        assert_eq!(ranges("aa", "aaaaa").len(), 2);
        assert!(ranges("cafe", "cafe\u{301}").is_empty() && ranges("long query", "a").is_empty());
    }

    #[test]
    fn knows_kinds_of_files() {
        for (name, expected) in [
            ("a.png", Some(&[Image][..])),
            ("a.HEIC", Some(&[Image])),
            ("a.svg", Some(&[Image])),
            ("a.gif", Some(&[Image, Gif])),
            ("a.pdf", Some(&[Pdf])),
            ("a.mov", Some(&[Movie])),
            ("a.mkv", Some(&[Movie])),
            ("a.mp3", Some(&[Audio])),
            ("a.ts", Some(&[Code])),
            ("a.py", Some(&[Code])),
            ("a.json", Some(&[Code])),
            ("Makefile", Some(&[Code])),
            ("a.md", Some(&[Markdown])),
            ("a.txt", Some(&[Plaintext])),
            ("a.docx", Some(&[Document])),
            ("a.csv", Some(&[Document])),
            ("a.zip", Some(&[Archive])),
            ("a.unknown", None),
            ("LICENSE", None),
        ] {
            assert_eq!(ContentKind::of_file(name), expected, "{name}");
        }
    }

    #[test]
    fn looks_inside_files_with_unknown_names() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("LICENSE"), "Permission is granted").unwrap();
        std::fs::write(folder.path().join("a.unknown"), [0, 1, 2, 0xFF]).unwrap();
        let messages = [file("LICENSE"), file("a.unknown"), text("LICENSE")];
        let path = |message: &ChatMessage| match &message.body {
            MessageBody::File { info } => Some(folder.path().join(&info.name)),
            _ => None,
        };
        assert_eq!(filter("", &[Plaintext]).matches(&messages, path, || false).unwrap(), [0]);
        assert_eq!(filter("", &[Binary]).matches(&messages, path, || false).unwrap(), [1]);
    }

    #[test]
    fn finds_web_addresses() {
        for (content, expected) in [
            ("See https://example.com.", true),
            ("example.com/a is up", true),
            ("Done. Next one: lunch", false),
            ("Write to me@example.com", false),
            ("v1.2", false),
            ("open main.rs", false),
            ("ftp://example.com", false),
        ] {
            assert_eq!(matches(filter("", &[Link]), &[text(content)]).len(), expected as usize, "{content}");
        }
        let links = find_links("é https://example.com/a?b=c. Or me@example.com, or example.com.");
        let urls: Vec<&str> = links.iter().map(|link| link.url.as_str()).collect();
        assert_eq!(urls, ["https://example.com/a?b=c", "mailto:me@example.com", "https://example.com"]);
        assert_eq!(links[0].range, 3..28);
    }
}
