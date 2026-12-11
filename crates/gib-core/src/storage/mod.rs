#[cfg(any(feature = "s3", feature = "webdav"))]
mod http;
mod local;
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

use self::local::LocalStorage;

/// A storage location scoped to the output of one Gib repository.
#[derive(Clone)]
pub struct Storage {
    pub(crate) backend: Arc<dyn StorageBackend>,
}

impl Storage {
    /// Selects a directory for repository data. Repository operations using
    /// this storage run on the caller's Tokio runtime.
    pub fn local(path: impl AsRef<Path>) -> io::Result<Self> {
        Ok(Self::new(LocalStorage::new(path.as_ref())?))
    }

    /// Returns a display label for the configured destination.
    pub fn location(&self) -> &str {
        self.backend.location()
    }

    pub(crate) fn new(backend: impl StorageBackend + 'static) -> Self {
        Self {
            backend: Arc::new(backend),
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

/// Metadata operations against object keys relative to the configured location.
#[async_trait]
pub(crate) trait StorageBackend: Send + Sync {
    /// Returns a label suitable for user-facing errors and diagnostics.
    fn location(&self) -> &str;

    /// Returns the filesystem root for Local storage.
    fn local_root(&self) -> Option<&Path> {
        None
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

    /// Returns up to `limit` bytes from the beginning of an object, or `None`
    /// if it is absent.
    async fn read_prefix(&self, key: &str, limit: usize) -> io::Result<Option<Vec<u8>>>;

    /// Publishes the complete object atomically if the key is absent. An
    /// existing object must be preserved, including under concurrent writes.
    async fn create_if_absent(&self, key: &str, bytes: &[u8]) -> io::Result<CreateOutcome>;
}
