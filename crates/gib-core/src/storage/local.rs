use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{self, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use tempfile::NamedTempFile;
use tokio::task;

use super::{CreateOutcome, OperationLock, StorageBackend};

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

    #[cfg(unix)]
    async fn remove_siblings(&self, keys: &std::collections::BTreeSet<String>) -> io::Result<bool> {
        let Some(bound) = self.bound.clone() else {
            return Ok(false);
        };
        let Some(parent) = keys.first().and_then(|key| Path::new(key).parent()) else {
            return Ok(false);
        };
        let mut names = Vec::with_capacity(keys.len());
        for key in keys {
            let path = Path::new(key);
            if path.parent() != Some(parent) {
                return Ok(false);
            }
            let Some(name) = path.file_name() else {
                return Ok(false);
            };
            names.push(name.to_owned());
        }
        let parent = parent.to_owned();
        task::spawn_blocking(move || {
            let directory = match bound.directory(&parent, false) {
                Ok(directory) => directory,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
                Err(error) => return Err(error),
            };
            let mut errors = Vec::new();
            for name in names {
                if let Err(error) =
                    rustix::fs::unlinkat(&directory, &name, rustix::fs::AtFlags::empty())
                    && error != rustix::io::Errno::NOENT
                {
                    errors.push(format!("{}: {error}", parent.join(name).display()));
                }
            }
            unix::sync_directory(&directory)?;
            if errors.is_empty() {
                Ok(true)
            } else {
                Err(io::Error::other(errors.join(", ")))
            }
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

    #[cfg(unix)]
    async fn create_batch_if_absent(
        &self,
        objects: &[(String, Vec<Bytes>)],
    ) -> io::Result<Option<Vec<CreateOutcome>>> {
        let Some(bound) = self.bound.clone() else {
            return Ok(None);
        };
        if !objects.iter().all(|(key, _)| {
            let mut parts = Path::new(key).components();
            matches!(parts.next(), Some(path::Component::Normal(_))) && parts.next().is_none()
        }) {
            return Ok(None);
        }
        if objects.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let directory = Arc::new(
            task::spawn_blocking(move || bound.directory(Path::new(""), true))
                .await
                .map_err(io::Error::other)??,
        );
        let mut writes = task::JoinSet::new();
        for (index, (key, body)) in objects.iter().cloned().enumerate() {
            let directory = directory.clone();
            writes.spawn_blocking(move || {
                let result = unix::create_file(&directory, key.as_ref(), |file| {
                    for bytes in body {
                        file.write_all(&bytes)?;
                    }
                    Ok(())
                });
                (index, result)
            });
        }

        let mut outcomes = vec![CreateOutcome::AlreadyExists; objects.len()];
        let mut failure = None;
        while let Some(result) = writes.join_next().await {
            match result {
                Ok((index, Ok(outcome))) => outcomes[index] = outcome,
                Ok((_, Err(error))) => {
                    failure.get_or_insert(error);
                }
                Err(error) => {
                    failure.get_or_insert_with(|| io::Error::other(error));
                }
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        // Files are individually synced before their names become visible.
        // One directory sync then persists every new or reused name in the batch.
        task::spawn_blocking(move || unix::sync_directory(&directory))
            .await
            .map_err(io::Error::other)??;
        Ok(Some(outcomes))
    }

    #[cfg(unix)]
    async fn confirm_created(&self, key: &str) -> io::Result<()> {
        let storage = self.clone();
        let key = key.to_owned();
        task::spawn_blocking(move || {
            if let Some(bound) = storage.bound {
                return bound.confirm_created(Path::new(&key));
            }
            let path = storage.root.join(key);
            let _object = regular_file(&path)?;
            sync_name(&path)
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn create_pack_if_absent(
        &self,
        key: &str,
        body: Vec<Bytes>,
        _: u64,
        _: &str,
    ) -> io::Result<CreateOutcome> {
        let storage = self.clone();
        let key = key.to_owned();
        task::spawn_blocking(move || {
            storage.create(&key, |file| {
                for record in body {
                    file.write_all(&record)?;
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
            let outcome = unix::create_file(&parent, &name, write)?;
            unix::sync_directory(&parent)?;
            return Ok(outcome);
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

    let outcome = match file.persist_noclobber(path) {
        Ok(_) => CreateOutcome::Created,
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            CreateOutcome::AlreadyExists
        }
        Err(error) => return Err(error.error),
    };
    #[cfg(unix)]
    sync_name(path)?;
    Ok(outcome)
}

#[cfg(unix)]
fn sync_name(path: &Path) -> io::Result<()> {
    let directory = path.parent().expect("object has a parent");
    File::open(directory)?.sync_all()?;
    if let Some(parent) = directory.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn batches_keep_one_immutable_winner_and_report_outcomes_in_input_order() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested").join("repository");
        let backend = LocalStorage::new(&path)
            .unwrap()
            .resolved_local_root(&path)
            .unwrap()
            .unwrap();
        let first = [
            ("shared".into(), vec![Bytes::from_static(b"first")]),
            ("left".into(), vec![Bytes::from_static(b"left")]),
        ];
        let second = [
            ("right".into(), vec![Bytes::from_static(b"right")]),
            ("shared".into(), vec![Bytes::from_static(b"second")]),
        ];
        let (left, right) = tokio::join!(
            backend.create_batch_if_absent(&first),
            backend.create_batch_if_absent(&second),
        );
        let left = left.unwrap().unwrap();
        let right = right.unwrap().unwrap();
        assert_eq!(left[1], CreateOutcome::Created);
        assert_eq!(right[0], CreateOutcome::Created);
        assert_ne!(left[0], right[1]);
        let winner = if left[0] == CreateOutcome::Created {
            b"first".as_slice()
        } else {
            b"second".as_slice()
        };
        assert_eq!(fs::read(path.join("shared")).unwrap(), winner);
        backend.confirm_created("shared").await.unwrap();
        assert_eq!(
            backend.confirm_created("absent").await.unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }
}
