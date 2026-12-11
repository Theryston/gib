use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{self, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use tempfile::NamedTempFile;
use tokio::task;

use super::{CreateOutcome, OperationLock, StorageBackend, TRANSFER_BUFFER};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix::BoundRoot;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::BoundRoot;

#[derive(Clone)]
pub(super) struct LocalStorage {
    root: PathBuf,
    location: String,
    #[cfg(any(unix, windows))]
    bound: Option<Arc<BoundRoot>>,
}

impl LocalStorage {
    pub(super) fn new(path: &Path) -> io::Result<Self> {
        let root = path::absolute(path)?;
        let location = root.display().to_string();
        Ok(Self {
            root,
            location,
            #[cfg(any(unix, windows))]
            bound: None,
        })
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

    fn resolved_local_root(&self, path: &Path) -> io::Result<Option<Arc<dyn StorageBackend>>> {
        Ok(Some(Arc::new(Self {
            root: path.to_owned(),
            location: self.location.clone(),
            #[cfg(any(unix, windows))]
            bound: Some(Arc::new(BoundRoot::new(path)?)),
        })))
    }

    fn supports_snapshot_publication(&self) -> bool {
        true
    }

    async fn verify_snapshot_publication(&self) -> io::Result<()> {
        Ok(())
    }

    async fn list_keys(&self, prefix: &str) -> io::Result<Vec<String>> {
        let storage = self.clone();
        let prefix = prefix.to_owned();
        task::spawn_blocking(move || {
            let names = match storage.names(&prefix) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(error) => return Err(error),
            };
            names
                .into_iter()
                .map(|name| {
                    let name = name.into_string().map_err(|_| {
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
        let storage = self.clone();
        let key = key.to_owned();
        task::spawn_blocking(move || match storage.remove(&key) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn try_lock_operation(
        &self,
        id: &str,
        _encryption: Option<&crate::encryption::Encryption>,
    ) -> io::Result<OperationLock> {
        let storage = self.clone();
        let key = format!("operation-locks/{id}");
        task::spawn_blocking(move || try_lock(storage.lock_file(&key, true)?))
            .await
            .map_err(io::Error::other)?
    }

    async fn operation_is_active(
        &self,
        id: &str,
        _encryption: Option<&crate::encryption::Encryption>,
    ) -> io::Result<bool> {
        let storage = self.clone();
        let key = format!("operation-locks/{id}");
        task::spawn_blocking(move || match storage.lock_file(&key, false) {
            Ok(file) => try_lock(file).map(|lock| matches!(lock, OperationLock::Busy)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn read_range(&self, key: &str, offset: u64, length: usize) -> io::Result<Vec<u8>> {
        let storage = self.clone();
        let key = key.to_owned();
        task::spawn_blocking(move || {
            let mut file = storage.regular_file(&key)?;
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
        let storage = self.clone();
        let key = key.to_owned();
        task::spawn_blocking(move || {
            let file = match storage.regular_file(&key) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            };
            let mut bytes = Vec::new();
            file.take(limit as u64).read_to_end(&mut bytes)?;
            Ok(Some(bytes))
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn create_if_absent(&self, key: &str, bytes: &[u8]) -> io::Result<CreateOutcome> {
        let storage = self.clone();
        let key = key.to_owned();
        let bytes = bytes.to_vec();
        task::spawn_blocking(move || storage.create(&key, |file| file.write_all(&bytes)))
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
        let storage = self.clone();
        let key = key.to_owned();
        let mut source = file.try_clone()?;
        task::spawn_blocking(move || {
            source.rewind()?;
            storage.create(&key, |file| {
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

impl LocalStorage {
    fn names(&self, prefix: &str) -> io::Result<Vec<std::ffi::OsString>> {
        #[cfg(unix)]
        if let Some(bound) = &self.bound {
            return unix::names(&bound.directory(Path::new(prefix), false)?);
        }
        #[cfg(windows)]
        let _directory = self
            .bound
            .as_ref()
            .map(|bound| bound.directory(Path::new(prefix), false))
            .transpose()?;
        fs::read_dir(self.root.join(prefix))?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect()
    }

    fn remove(&self, key: &str) -> io::Result<()> {
        #[cfg(unix)]
        if let Some(bound) = &self.bound {
            let (parent, name) = bound.object(Path::new(key), false)?;
            return unix::remove_file(&parent, &name);
        }
        #[cfg(windows)]
        let _directory = self
            .bound
            .as_ref()
            .map(|bound| bound.parent(Path::new(key), false))
            .transpose()?;
        let path = self.root.join(key);
        fs::remove_file(&path)?;
        #[cfg(unix)]
        File::open(path.parent().expect("object has a parent"))?.sync_all()?;
        Ok(())
    }

    fn lock_file(&self, key: &str, create: bool) -> io::Result<File> {
        #[cfg(unix)]
        if let Some(bound) = &self.bound {
            use rustix::fs::OFlags;
            let (parent, name) = bound.object(Path::new(key), create)?;
            let mut flags = OFlags::RDWR;
            if create {
                flags |= OFlags::CREATE;
            }
            return unix::open_file(&parent, &name, flags);
        }
        let path = self.root.join(key);
        #[cfg(windows)]
        if let Some(bound) = &self.bound {
            let _directory = bound.parent(Path::new(key), create)?;
            return windows::open_file(
                &path,
                fs::OpenOptions::new().read(true).write(true).create(create),
            );
        }
        if create {
            fs::create_dir_all(path.parent().expect("operation lock has a parent"))?;
        }
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .open(path)
    }

    fn regular_file(&self, key: &str) -> io::Result<File> {
        #[cfg(unix)]
        if let Some(bound) = &self.bound {
            let (parent, name) = bound.object(Path::new(key), false)?;
            return unix::open_file(&parent, &name, rustix::fs::OFlags::RDONLY);
        }
        #[cfg(windows)]
        if let Some(bound) = &self.bound {
            let _directory = bound.parent(Path::new(key), false)?;
            return windows::open_file(&self.root.join(key), fs::OpenOptions::new().read(true));
        }
        regular_file(&self.root.join(key))
    }

    fn create(
        &self,
        key: &str,
        write: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> io::Result<CreateOutcome> {
        #[cfg(unix)]
        if let Some(bound) = &self.bound {
            let (parent, name) = bound.object(Path::new(key), true)?;
            return unix::create_file(&parent, &name, write);
        }
        #[cfg(windows)]
        let _directory = self
            .bound
            .as_ref()
            .map(|bound| bound.parent(Path::new(key), true))
            .transpose()?;
        create_file(&self.root.join(key), write)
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

fn create_file(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<CreateOutcome> {
    let directory = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Storage object needs a parent directory",
        )
    })?;
    fs::create_dir_all(directory)?;
    let mut file = NamedTempFile::new_in(directory)?;
    write(file.as_file_mut())?;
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
