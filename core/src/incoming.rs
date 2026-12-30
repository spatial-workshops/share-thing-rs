use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};

use crate::models::{Id, ShareError};

/// A file being received. It is written next to its destination and moved into place once verified.
pub(crate) struct IncomingFile {
    pub size: i64,
    pub received: i64,
    destination: PathBuf,
    partial: PathBuf,
    file: File,
    hash: Sha256,
}

impl IncomingFile {
    pub fn create(size: i64, destination: PathBuf) -> Result<Self, ShareError> {
        let folder = destination.parent().expect("a file is always in a folder");
        // Whatever is here is left over from an attempt that didn't finish.
        let _ = fs::remove_dir_all(folder);
        create_folder(folder)?;
        if let Ok(space) = rustix::fs::statvfs(folder)
            && space.f_bavail as u128 * space.f_frsize as u128 <= size as u128
        {
            return Err(ShareError::new("There isn't enough disk space."));
        }
        let partial = folder.join(format!(".incoming-{}", Id::new()));
        // Never executable, and only for this user.
        let file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&partial)?;
        Ok(Self { size, received: 0, destination, partial, file, hash: Sha256::new() })
    }

    pub fn append(&mut self, bytes: &[u8]) -> Result<(), ShareError> {
        self.received += bytes.len() as i64;
        if self.received > self.size {
            return Err(ShareError::new("The file is larger than announced."));
        }
        self.hash.update(bytes);
        self.file.write_all(bytes)?;
        Ok(())
    }

    pub fn finish(&mut self, sha256: &[u8]) -> Result<(), ShareError> {
        if self.received != self.size || self.hash.finalize_reset()[..] != *sha256 {
            return Err(ShareError::new("The file was damaged on the way."));
        }
        fs::rename(&self.partial, &self.destination)?;
        Ok(())
    }
}

impl Drop for IncomingFile {
    /// Does nothing after `finish`.
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.partial);
    }
}

pub(crate) fn create_folder(path: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(path)
}
