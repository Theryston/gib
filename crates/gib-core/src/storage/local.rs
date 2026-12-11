use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{self, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use tempfile::NamedTempFile;
use tokio::task;

use super::{CreateOutcome, OperationLock, StorageBackend, TRANSFER_BUFFER};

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

    fn local_root(&self) -> Option<&Path> {
        Some(&self.root)
    }

    fn resolved_local_root(&self, path: &Path) -> Option<Arc<dyn StorageBackend>> {
        Some(Arc::new(Self {
            root: path.to_owned(),
            location: self.location.clone(),
        }))
    }

    fn supports_snapshot_publication(&self) -> bool {
        true
    }

    async fn verify_snapshot_publication(&self) -> io::Result<()> {
        Ok(())
    }

    async fn list_keys(&self, prefix: &str) -> io::Result<Vec<String>> {
        let directory = self.root.join(prefix);
        let prefix = prefix.to_owned();
        task::spawn_blocking(move || {
            let entries = match fs::read_dir(directory) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(error) => return Err(error),
            };
            entries
                .map(|entry| {
                    let entry = entry?;
                    let name = entry.file_name().into_string().map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "Non-UTF-8 storage key")
                    })?;
                    Ok(format!("{prefix}{name}"))
                })
                .collect()
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn remove_object(&self, key: &str) -> io::Result<()> {
        let path = self.root.join(key);
        task::spawn_blocking(move || match fs::remove_file(&path) {
            Ok(()) => {
                #[cfg(unix)]
                File::open(path.parent().expect("object has a parent"))?.sync_all()?;
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn try_lock_operation(
        &self,
        id: &str,
        _encryption: Option<&crate::encryption::Encryption>,
    ) -> io::Result<OperationLock> {
        let path = self.root.join("operation-locks").join(id);
        task::spawn_blocking(move || {
            fs::create_dir_all(path.parent().expect("operation lock has a parent"))?;
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)?;
            try_lock(file)
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn operation_is_active(
        &self,
        id: &str,
        _encryption: Option<&crate::encryption::Encryption>,
    ) -> io::Result<bool> {
        let path = self.root.join("operation-locks").join(id);
        task::spawn_blocking(move || {
            match fs::OpenOptions::new().read(true).write(true).open(path) {
                Ok(file) => try_lock(file).map(|lock| matches!(lock, OperationLock::Busy)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error),
            }
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn read_range(&self, key: &str, offset: u64, length: usize) -> io::Result<Vec<u8>> {
        let path = self.root.join(key);
        task::spawn_blocking(move || {
            let mut file = regular_file(&path)?;
            file.seek(SeekFrom::Start(offset))?;
            let mut bytes = Vec::new();
            file.take(length as u64).read_to_end(&mut bytes)?;
            if bytes.len() != length {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Truncated pack record",
                ));
            }
            Ok(bytes)
        })
        .await
        .map_err(io::Error::other)?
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
        task::spawn_blocking(move || create_file(&path, |file| file.write_all(&bytes)))
            .await
            .map_err(io::Error::other)?
    }

    async fn create_file_if_absent(
        &self,
        key: &str,
        file: &File,
        length: u64,
        _: &str,
    ) -> io::Result<CreateOutcome> {
        let path = self.root.join(key);
        let mut source = file.try_clone()?;
        task::spawn_blocking(move || {
            source.rewind()?;
            create_file(&path, |file| {
                let mut source = source.take(length);
                let mut buffer = vec![0; TRANSFER_BUFFER];
                while source.limit() > 0 {
                    let count = (source.limit() as usize).min(buffer.len());
                    source.read_exact(&mut buffer[..count])?;
                    file.write_all(&buffer[..count])?;
                }
                Ok(())
            })
        })
        .await
        .map_err(io::Error::other)?
    }
}

fn try_lock(file: File) -> io::Result<OperationLock> {
    match file.try_lock() {
        Ok(()) => Ok(OperationLock::Local { _file: file }),
        Err(fs::TryLockError::WouldBlock) => Ok(OperationLock::Busy),
        Err(fs::TryLockError::Error(error)) => Err(error),
    }
}

fn regular_file(path: &Path) -> io::Result<File> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Expected a regular file",
        ));
    }

    File::open(path)
}

fn read_file_prefix(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    regular_file(path)?
        .take(limit as u64)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn create_file(
    path: &Path,
    write: impl FnOnce(&mut NamedTempFile) -> io::Result<()>,
) -> io::Result<CreateOutcome> {
    let directory = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Storage object needs a parent directory",
        )
    })?;
    fs::create_dir_all(directory)?;
    let mut file = NamedTempFile::new_in(directory)?;
    write(&mut file)?;
    file.as_file().sync_all()?;

    match file.persist_noclobber(path) {
        Ok(_) => {
            // On Unix, persist the new directory entry as well as the file.
            #[cfg(unix)]
            {
                File::open(directory)?.sync_all()?;
                if let Some(parent) = directory.parent() {
                    File::open(parent)?.sync_all()?;
                }
            }
            Ok(CreateOutcome::Created)
        }
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            Ok(CreateOutcome::AlreadyExists)
        }
        Err(error) => Err(error.error),
    }
}
