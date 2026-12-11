use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{self, Path, PathBuf};

use async_trait::async_trait;
use tempfile::NamedTempFile;
use tokio::task;

use super::{CreateOutcome, StorageBackend};

pub(super) struct LocalStorage {
    root: PathBuf,
    location: String,
}

impl LocalStorage {
    pub(super) fn new(path: &Path) -> io::Result<Self> {
        let root = path::absolute(path)?;
        let location = root.display().to_string();
        Ok(Self { root, location })
    }
}

#[async_trait]
impl StorageBackend for LocalStorage {
    fn location(&self) -> &str {
        &self.location
    }

    async fn read_prefix(&self, key: &str, limit: usize) -> io::Result<Option<Vec<u8>>> {
        let path = self.root.join(key);
        task::spawn_blocking(move || match read_file_prefix(&path, limit) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn create_if_absent(&self, key: &str, bytes: &[u8]) -> io::Result<CreateOutcome> {
        let path = self.root.join(key);
        let bytes = bytes.to_vec();
        task::spawn_blocking(move || create_file(&path, &bytes))
            .await
            .map_err(io::Error::other)?
    }
}

fn read_file_prefix(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Expected a regular file",
        ));
    }

    let mut bytes = Vec::new();
    File::open(path)?
        .take(limit as u64)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn create_file(path: &Path, bytes: &[u8]) -> io::Result<CreateOutcome> {
    let directory = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Storage object needs a parent directory",
        )
    })?;
    fs::create_dir_all(directory)?;
    let mut file = NamedTempFile::new_in(directory)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;

    match file.persist_noclobber(path) {
        Ok(_) => {
            // On Unix, persist the new directory entry as well as the file.
            #[cfg(unix)]
            File::open(directory)?.sync_all()?;
            Ok(CreateOutcome::Created)
        }
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            Ok(CreateOutcome::AlreadyExists)
        }
        Err(error) => Err(error.error),
    }
}
