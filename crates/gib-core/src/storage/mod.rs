#[cfg(any(feature = "s3", feature = "webdav"))]
mod http;
mod local;
mod operation;
mod registration;
#[cfg(feature = "s3")]
mod s3;
#[cfg(feature = "webdav")]
mod webdav;

pub use registration::{
    StorageRegistration, StorageRegistrationError, StorageRegistry, StorageSettings,
    ValidatedStorage, canonical_storage_name,
};

#[cfg(feature = "s3")]
pub use s3::S3Settings;
#[cfg(feature = "webdav")]
pub use webdav::WebDavSettings;

use std::fmt;
use std::io;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;

use crate::encryption::Encryption;

use self::local::LocalStorage;

/// A storage location scoped to the output of one Gib repository.
#[derive(Clone)]
pub struct Storage {
    pub(crate) backend: Arc<dyn StorageBackend>,
    pub(crate) encryption: Option<Arc<Encryption>>,
}

impl Storage {
    /// Selects a directory for repository data. Repository operations using
    /// this storage run on the caller's Tokio runtime.
    pub fn local(path: impl AsRef<Path>) -> io::Result<Self> {
        Ok(Self::new(LocalStorage::new(path.as_ref())?))
    }

    pub(crate) fn with_resolved_local_root(&self, path: &Path) -> io::Result<Self> {
        Ok(match self.backend.resolved_local_root(path)? {
            Some(backend) => Self {
                backend,
                encryption: self.encryption.clone(),
            },
            None => self.clone(),
        })
    }

    /// Returns a display label for the configured destination.
    pub fn location(&self) -> &str {
        self.backend.location()
    }

    pub(crate) fn new(backend: impl StorageBackend + 'static) -> Self {
        Self {
            backend: Arc::new(backend),
            encryption: None,
        }
    }
}

impl fmt::Debug for Storage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("Storage")
            .field(&self.location())
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CreateOutcome {
    Created,
    AlreadyExists,
}

// S3 can own separate file-read, request body, protocol and TLS buffers.
pub(crate) const TRANSFER_BUFFER: usize = 32 * 1024;
pub(crate) const TRANSFER_RESERVATION: usize = 4 * TRANSFER_BUFFER;

pub(crate) use operation::OperationLock;

/// Plan-scoped storage for verified packs when whole objects must be downloaded.
pub(crate) struct PackCache {
    #[cfg(feature = "webdav")]
    failures: std::collections::BTreeMap<[u8; 32], (io::ErrorKind, String)>,
    #[cfg(feature = "webdav")]
    directory: Option<tempfile::TempDir>,
    #[cfg(feature = "webdav")]
    max_pack_length: u64,
}

impl PackCache {
    pub(crate) fn new(_max_pack_length: u64) -> Self {
        Self {
            #[cfg(feature = "webdav")]
            failures: std::collections::BTreeMap::new(),
            #[cfg(feature = "webdav")]
            directory: None,
            #[cfg(feature = "webdav")]
            max_pack_length: _max_pack_length,
        }
    }
}

/// Operations against object keys relative to the configured location.
#[async_trait]
pub(crate) trait StorageBackend: Send + Sync {
    /// Lists object keys under a repository-relative prefix.
    async fn list_keys(&self, _prefix: &str) -> io::Result<Vec<String>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Object listing is unavailable",
        ))
    }

    /// Removes a repository object after its operation has committed.
    async fn remove_object(&self, _key: &str) -> io::Result<()> {
        Ok(())
    }

    /// Removes sibling checkpoint files with a shared directory durability barrier.
    /// Returns false when the backend uses individual removes.
    async fn remove_siblings(
        &self,
        _keys: &std::collections::BTreeSet<String>,
    ) -> io::Result<bool> {
        Ok(false)
    }

    /// Claims an operation using the same verified atomic create as publication.
    async fn try_lock_operation(
        &self,
        id: &str,
        encryption: Option<&Encryption>,
    ) -> io::Result<OperationLock> {
        operation::acquire(self, id, encryption).await
    }

    /// Inspects ownership without changing repository state.
    async fn operation_is_active(
        &self,
        id: &str,
        encryption: Option<&Encryption>,
    ) -> io::Result<bool> {
        operation::active(self, id, encryption).await
    }

    /// Returns a label suitable for user-facing errors and diagnostics.
    fn location(&self) -> &str;

    /// Returns the filesystem root for Local storage.
    fn local_root(&self) -> Option<&Path> {
        None
    }

    /// Binds a Local backend to the resolved path checked by the caller.
    fn resolved_local_root(&self, _path: &Path) -> io::Result<Option<Arc<dyn StorageBackend>>> {
        Ok(None)
    }

    /// Indicates whether the backend may publish snapshot generations.
    fn supports_snapshot_publication(&self) -> bool {
        false
    }

    /// Verifies the atomic commit primitive before any repository data is written.
    async fn verify_snapshot_publication(&self) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Snapshot publication is unavailable",
        ))
    }

    /// Reads one byte range from a sealed pack.
    async fn read_range(&self, _key: &str, _offset: u64, _length: usize) -> io::Result<Vec<u8>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Pack ranges are unavailable",
        ))
    }

    /// Reads a pack range using the restore plan's scratch space if required.
    async fn read_pack_range(
        &self,
        key: &str,
        _checksum: &[u8; 32],
        offset: u64,
        length: usize,
        _cache: &mut PackCache,
    ) -> io::Result<Vec<u8>> {
        self.read_range(key, offset, length).await
    }

    /// Returns up to `limit` bytes from the beginning of an object, or `None`
    /// if it is absent.
    async fn read_prefix(&self, key: &str, limit: usize) -> io::Result<Option<Vec<u8>>>;

    /// Publishes the complete object atomically if the key is absent. An
    /// existing object must be preserved, including under concurrent writes.
    async fn create_if_absent(&self, key: &str, bytes: &[u8]) -> io::Result<CreateOutcome>;

    /// Publishes independent immutable objects and completes any durability
    /// barrier before reporting outcomes in input order. Backends may let the
    /// caller fall back to individual writes.
    async fn create_batch_if_absent(
        &self,
        _objects: &[(String, Vec<Bytes>)],
    ) -> io::Result<Option<Vec<CreateOutcome>>> {
        Ok(None)
    }

    /// Confirms durability before treating a visible object as proof of an
    /// ambiguous publication outcome.
    async fn confirm_created(&self, _key: &str) -> io::Result<()> {
        Ok(())
    }

    /// Publishes an owned, already sealed pack without copying its records.
    async fn create_pack_if_absent(
        &self,
        _key: &str,
        _body: Vec<Bytes>,
        _length: u64,
        _checksum: &str,
    ) -> io::Result<CreateOutcome> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Pack creation is unavailable",
        ))
    }

    /// Streams an entire sealed object for verification when the backend can
    /// do so without keeping a local copy. None uses the generic range reader.
    async fn verify_pack_body(
        &self,
        _key: &str,
        _length: u64,
        _checksum: &str,
    ) -> io::Result<Option<bool>> {
        Ok(None)
    }
}
