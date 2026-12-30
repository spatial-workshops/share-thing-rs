use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use unicode_normalization::char::is_combining_mark;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use crate::{
    incoming::create_folder,
    models::{ChatMessage, Contact, FileInfo, Id, MessageBody, MessageState, ShareError},
    wire::Identity,
};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SavedState {
    pub display_name: String,
    pub port: u16,
    #[serde(default)]
    pub contacts: Vec<Contact>,
    #[serde(default)]
    pub blocked: BTreeSet<String>,
}

/// Everything ShareThing keeps on disk, in the same form as on macOS:
///
/// ```text
/// identity.key                         this computer's private key
/// state.json                           settings and collaborators
/// conversations/<contact>.jsonl        one JSON message per line; a later line replaces an earlier one
/// conversations/<contact>.deleted      messages that the collaborator still has to delete
/// files/<contact>/<message>/<name>     every shared file, sent or received
/// ```
#[derive(Clone)]
pub(crate) struct Store {
    root: PathBuf,
}

impl Store {
    pub fn open(root: &Path) -> Result<Self, ShareError> {
        for folder in [root.to_owned(), root.join("conversations"), root.join("files")] {
            create_folder(&folder)?;
        }
        Ok(Self { root: root.to_owned() })
    }

    // Identity and state

    pub fn load_identity(&self) -> Result<Identity, ShareError> {
        let path = self.root.join("identity.key");
        match fs::read(&path) {
            Ok(bytes) => {
                let bytes = bytes.try_into().map_err(|_| ShareError::new("identity.key is damaged."))?;
                Ok(Identity::from_bytes(&bytes))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let identity = Identity::generate();
                write_atomically(&path, &identity.private_bytes())?;
                Ok(identity)
            }
            Err(error) => Err(error.into()),
        }
    }

    pub fn load_state(&self) -> Result<Option<SavedState>, ShareError> {
        let Some(data) = read_if_exists(&self.root.join("state.json"))? else { return Ok(None) };
        serde_json::from_slice(&data).map(Some).map_err(|error| ShareError(format!("state.json is damaged: {error}")))
    }

    pub fn save_state(&self, state: &SavedState) -> io::Result<()> {
        write_atomically(&self.root.join("state.json"), &serde_json::to_vec_pretty(state)?)
    }

    // Conversations

    fn conversation_path(&self, contact: Id) -> PathBuf {
        self.root.join(format!("conversations/{contact}.jsonl"))
    }

    pub fn load_conversation(&self, contact: Id) -> io::Result<Vec<Arc<ChatMessage>>> {
        let Some(data) = read_if_exists(&self.conversation_path(contact))? else { return Ok(Vec::new()) };
        let mut messages: HashMap<Id, ChatMessage> = HashMap::new();
        let mut lines = 0;
        for line in data.split(|byte| *byte == b'\n').filter(|line| !line.is_empty()) {
            lines += 1;
            // A crash can leave half a line at the end. Skip it.
            if let Ok(message) = serde_json::from_slice::<ChatMessage>(line) {
                messages.insert(message.id, message);
            }
        }
        let mut sorted: Vec<_> = messages.into_values().map(Arc::new).collect();
        sorted.sort_by_key(|message| message.sort_key());
        if lines != sorted.len() || data.last().is_some_and(|byte| *byte != b'\n') {
            self.rewrite_conversation(contact, &sorted)?;
        }
        Ok(sorted)
    }

    /// Replaces a whole conversation, so that nothing is left of earlier versions of its messages.
    pub fn rewrite_conversation(&self, contact: Id, messages: &[Arc<ChatMessage>]) -> io::Result<()> {
        let mut data = Vec::new();
        for message in messages {
            data.extend(encode_line(message)?);
        }
        write_atomically(&self.conversation_path(contact), &data)
    }

    pub fn append(&self, message: &ChatMessage, contact: Id) -> io::Result<()> {
        let mut file =
            OpenOptions::new().append(true).create(true).mode(0o600).open(self.conversation_path(contact))?;
        file.write_all(&encode_line(message)?)
    }

    fn deletions_path(&self, contact: Id) -> PathBuf {
        self.root.join(format!("conversations/{contact}.deleted"))
    }

    /// Messages that were deleted here, and that the collaborator has not confirmed deleting.
    pub fn load_deletions(&self, contact: Id) -> io::Result<HashSet<Id>> {
        match read_if_exists(&self.deletions_path(contact))? {
            Some(data) => Ok(serde_json::from_slice(&data)?),
            None => Ok(HashSet::new()),
        }
    }

    pub fn save_deletions(&self, deletions: &HashSet<Id>, contact: Id) -> io::Result<()> {
        write_atomically(&self.deletions_path(contact), &serde_json::to_vec(deletions)?)
    }

    pub fn delete_conversation(&self, contact: Id) {
        let _ = fs::remove_file(self.conversation_path(contact));
        let _ = fs::remove_file(self.deletions_path(contact));
        let _ = fs::remove_dir_all(self.root.join(format!("files/{contact}")));
    }

    // Files

    fn file_folder(&self, contact: Id, message: Id) -> PathBuf {
        self.root.join(format!("files/{contact}/{message}"))
    }

    /// Does nothing if the message has no file.
    pub fn delete_file(&self, contact: Id, message: Id) -> io::Result<()> {
        match fs::remove_dir_all(self.file_folder(contact, message)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    pub fn file_path(&self, contact: Id, message: Id, name: &str) -> PathBuf {
        self.file_folder(contact, message).join(safe_file_name(name))
    }

    /// Where a message's file is. None if there is no file or it has not arrived yet.
    pub fn file_of(&self, message: &ChatMessage, contact: Id) -> Option<PathBuf> {
        match &message.body {
            MessageBody::File { info } if message.is_mine || message.state == MessageState::COMPLETE => {
                Some(self.file_path(contact, message.id, &info.name))
            }
            _ => None,
        }
    }

    /// Copies a file into the store, or a zip of it if it is a folder. On Btrfs, copying takes no extra space.
    pub fn import_file(&self, source: &Path, contact: Id, message: Id) -> Result<FileInfo, ShareError> {
        let source = source.canonicalize()?;
        let metadata = fs::metadata(&source)?;
        if !metadata.is_dir() && !metadata.is_file() {
            return Err(ShareError::new("It is not a file or folder."));
        }
        let name = source.file_name().map(|name| name.to_string_lossy()).unwrap_or_default();
        let name = safe_file_name(&if metadata.is_dir() { format!("{name}.zip") } else { name.into_owned() });
        let folder = self.file_folder(contact, message);
        create_folder(&folder)?;
        let destination = folder.join(&name);
        let copied = if metadata.is_dir() {
            zip_folder(&source, &destination)
        } else {
            fs::copy(&source, &destination).map(|_| ())
        };
        match copied.and_then(|()| fs::metadata(&destination)) {
            Ok(metadata) => Ok(FileInfo { name, size: metadata.len() as i64 }),
            Err(error) => {
                let _ = fs::remove_dir_all(&folder);
                Err(error.into())
            }
        }
    }
}

fn encode_line(message: &ChatMessage) -> io::Result<Vec<u8>> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    Ok(line)
}

fn read_if_exists(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Leaves either the old or the new contents, even if the computer stops halfway.
fn write_atomically(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".new");
    let mut file = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&temporary)?;
    file.write_all(data)?;
    file.sync_all()?;
    fs::rename(temporary, path)
}

/// Zips a folder, with the folder itself at the top. Links stay links, so nothing outside the folder is included.
fn zip_folder(source: &Path, destination: &Path) -> io::Result<()> {
    let mut zip = ZipWriter::new(File::create_new(destination)?);
    let parent = source.parent().unwrap_or(source);
    for entry in walkdir::WalkDir::new(source) {
        let entry = entry?;
        let name = entry.path().strip_prefix(parent).map_err(io::Error::other)?.to_string_lossy().into_owned();
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated).large_file(true);
        if entry.file_type().is_dir() {
            zip.add_directory(name, options)?;
        } else if entry.file_type().is_symlink() {
            zip.add_symlink(name, fs::read_link(entry.path())?.to_string_lossy(), options)?;
        } else if entry.file_type().is_file() {
            zip.start_file(name, options)?;
            io::copy(&mut File::open(entry.path())?, &mut zip)?;
        }
    }
    zip.finish()?;
    Ok(())
}

/// Characters that don't show, and can make a name look like another one.
fn is_invisible(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{AD}' | '\u{61C}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}' | '\u{E0001}'..='\u{E007F}')
}

/// Reduces a name chosen by another computer to one that can't leave its folder or hide itself.
fn safe_file_name(name: &str) -> String {
    let safe: String = name.chars().map(|c| if matches!(c, '/' | ':') || is_invisible(c) { '_' } else { c }).collect();
    let safe = safe.trim_start_matches('.');
    if safe.trim().is_empty() {
        return "file".to_owned();
    }
    // File systems allow 255 bytes. Shorten the name rather than the extension.
    if safe.len() <= 240 {
        return safe.to_owned();
    }
    let suffix = match safe.rsplit_once('.') {
        Some((_, extension)) if !extension.is_empty() && extension.len() <= 20 => format!(".{extension}"),
        _ => String::new(),
    };
    let mut end = 240 - suffix.len();
    // Not between a letter and its accent.
    while !safe.is_char_boundary(end) || safe[end..].chars().next().is_some_and(is_combining_mark) && end > 1 {
        end -= 1;
    }
    format!("{}{suffix}", &safe[..end])
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::models::Timestamp;

    fn message(order: i64, text: &str) -> ChatMessage {
        ChatMessage {
            id: Id::new(),
            order,
            sent_at: Timestamp::now(),
            is_mine: true,
            body: MessageBody::text(text),
            state: MessageState::WAITING,
            part: None,
            revision: None,
            has_earlier_delivery: None,
        }
    }

    fn store() -> (tempfile::TempDir, Store) {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(folder.path()).unwrap();
        (folder, store)
    }

    fn load(store: &Store, contact: Id) -> Vec<ChatMessage> {
        store.load_conversation(contact).unwrap().iter().map(|message| (**message).clone()).collect()
    }

    #[test]
    fn keeps_the_latest_version_of_each_message_in_order() {
        let (_folder, store) = store();
        let contact = Id::new();
        let (mut first, mut second) = (message(1, "hi"), message(2, "hi"));
        store.append(&second, contact).unwrap();
        store.append(&first, contact).unwrap();
        first.state = MessageState::COMPLETE;
        second.state = MessageState::Failed { reason: "No".into() };
        store.append(&first, contact).unwrap();
        store.append(&second, contact).unwrap();
        let expected = [first, second];
        assert_eq!(load(&store, contact), expected);
        // Loading compacts the log. It must still say the same.
        assert_eq!(load(&store, contact), expected);
    }

    #[test]
    fn survives_a_half_written_line() {
        let (_folder, store) = store();
        let contact = Id::new();
        let (first, second) = (message(1, "hi"), message(2, "hi"));
        store.append(&first, contact).unwrap();
        let log = store.conversation_path(contact);
        fs::write(&log, [fs::read(&log).unwrap(), b"{\"id\":".to_vec()].concat()).unwrap();
        assert_eq!(load(&store, contact), std::slice::from_ref(&first));
        store.append(&second, contact).unwrap();
        assert_eq!(load(&store, contact), [first, second]);
    }

    #[test]
    fn forgets_deleted_text_and_remembers_deletions() {
        let (_folder, store) = store();
        let contact = Id::new();
        let (kept, deleted) = (message(1, "kept"), message(2, "secret"));
        store.append(&kept, contact).unwrap();
        store.append(&deleted, contact).unwrap();
        store.save_deletions(&HashSet::from([deleted.id]), contact).unwrap();
        store.rewrite_conversation(contact, &[Arc::new(kept.clone())]).unwrap();
        assert!(!fs::read_to_string(store.conversation_path(contact)).unwrap().contains("secret"));
        assert_eq!(load(&store, contact), [kept]);
        assert_eq!(store.load_deletions(contact).unwrap(), HashSet::from([deleted.id]));
        store.delete_conversation(contact);
        assert!(store.load_deletions(contact).unwrap().is_empty());
    }

    #[test]
    fn identity_persists_and_is_private() {
        let (folder, store) = store();
        let identity = store.load_identity().unwrap();
        assert_eq!(store.load_identity().unwrap().peer_id(), identity.peer_id());
        let mode = |name: &str| fs::metadata(folder.path().join(name)).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode("identity.key"), mode("conversations")), (0o600, 0o700));
    }

    #[test]
    fn makes_names_safe() {
        for (name, expected) in [
            ("report.pdf", "report.pdf"),
            ("../../etc/passwd", "_.._etc_passwd"),
            ("..", "file"),
            ("", "file"),
            (".bashrc", "bashrc"),
            ("a\0b\n", "a_b_"),
            ("été 1.txt", "été 1.txt"),
            ("a\u{202E}fdp.exe", "a_fdp.exe"),
        ] {
            assert_eq!(safe_file_name(name), expected);
        }
        for letter in ["é", "e\u{301}", "👩"] {
            let name = safe_file_name(&(letter.repeat(300) + ".txt"));
            assert!(name.len() <= 240 && name.ends_with(&format!("{letter}.txt")), "{name}");
            assert_eq!(safe_file_name(&name), name);
        }
    }

    #[test]
    fn zips_folders() {
        let (folder, store) = store();
        let photos = folder.path().join("Photos");
        fs::create_dir_all(photos.join("empty")).unwrap();
        fs::write(photos.join("a.txt"), "x").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", photos.join("link")).unwrap();
        let (contact, message) = (Id::new(), Id::new());
        let info = store.import_file(&photos, contact, message).unwrap();
        assert_eq!(info.name, "Photos.zip");
        let zip = zip::ZipArchive::new(File::open(store.file_path(contact, message, &info.name)).unwrap()).unwrap();
        let mut names: Vec<_> = zip.file_names().map(|name| name.unwrap()).collect();
        names.sort();
        assert_eq!(names, ["Photos/", "Photos/a.txt", "Photos/empty/", "Photos/link"]);
        assert!(store.import_file(Path::new("/dev/null"), contact, message).is_err());
    }
}
