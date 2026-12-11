mod format;
mod pack;
mod publication;
mod source;
mod target;

use std::collections::BTreeSet;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::storage::{StorageRegistration, StorageSettings};
use crate::{
    AuthorError, BackupExclusion, Repository, RepositoryError, RepositoryId, Storage,
    validate_author,
};

/// The identity of a committed snapshot.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SnapshotId(Uuid);

impl fmt::Display for SnapshotId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl FromStr for SnapshotId {
    type Err = uuid::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.parse().map(Self)
    }
}

/// The repository destination and source directory for a backup.
#[derive(Clone, Debug)]
pub struct BackupRequest {
    storage: Storage,
    source: PathBuf,
    exclusions: BTreeSet<BackupExclusion>,
    registered_local_roots: Vec<PathBuf>,
    author: Option<String>,
    message: Option<String>,
}

impl BackupRequest {
    /// Selects an explicit repository and source directory.
    pub fn new(storage: Storage, source: impl Into<PathBuf>) -> Self {
        Self {
            storage,
            source: source.into(),
            exclusions: BTreeSet::new(),
            registered_local_roots: Vec::new(),
            author: None,
            message: None,
        }
    }

    /// Records an optional author for the snapshot.
    pub fn with_author(mut self, author: impl Into<String>) -> Self {
        self.author = Some(author.into());
        self
    }

    /// Records an optional description for the snapshot.
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }

    /// Omits entries with the supplied literal names below the source root.
    pub fn with_exclusions(
        mut self,
        exclusions: impl IntoIterator<Item = BackupExclusion>,
    ) -> Self {
        self.exclusions.extend(exclusions);
        self
    }

    /// Protects registered Local storage roots found strictly below the source.
    pub fn with_registered_storages<'a>(
        mut self,
        registrations: impl IntoIterator<Item = &'a StorageRegistration>,
    ) -> Self {
        self.registered_local_roots
            .extend(registrations.into_iter().filter_map(|registration| {
                match registration.settings() {
                    StorageSettings::Local { path } => Some(PathBuf::from(path)),
                    #[cfg(any(feature = "s3", feature = "webdav"))]
                    _ => None,
                }
            }));
        self
    }
}

/// A confirmed backup publication.
#[derive(Debug)]
#[non_exhaustive]
pub struct BackupOutcome {
    pub repository_id: RepositoryId,
    pub snapshot_id: SnapshotId,
    pub file_count: u64,
    pub logical_bytes: u64,
    pub elapsed: Duration,
}

/// An explicit snapshot reference, target, and optional path selection.
#[derive(Clone, Debug)]
pub struct RestoreRequest {
    storage: Storage,
    reference: String,
    target: PathBuf,
    only: Option<PathBuf>,
}

impl RestoreRequest {
    /// Selects a full restore by exact snapshot ID or `latest`.
    pub fn new(storage: Storage, reference: impl Into<String>, target: impl Into<PathBuf>) -> Self {
        Self {
            storage,
            reference: reference.into(),
            target: target.into(),
            only: None,
        }
    }

    /// Selects one literal relative path or subtree within the snapshot.
    pub fn only(mut self, path: impl Into<PathBuf>) -> Self {
        self.only = Some(path.into());
        self
    }
}

/// Files successfully installed from a committed snapshot.
#[derive(Debug)]
#[non_exhaustive]
pub struct RestoreOutcome {
    pub repository_id: RepositoryId,
    pub snapshot_id: SnapshotId,
    pub author: Option<String>,
    pub message: Option<String>,
    pub file_count: u64,
    pub logical_bytes: u64,
    pub elapsed: Duration,
}

/// An error that prevented backup or restore from completing.
#[derive(Debug)]
#[non_exhaustive]
pub enum SnapshotError {
    Repository(RepositoryError),
    InvalidAuthor(AuthorError),
    Io {
        path: PathBuf,
        source: io::Error,
    },
    UnsupportedStorage(String),
    UnverifiedPublication {
        location: String,
        source: io::Error,
    },
    OverlappingRoots {
        source: PathBuf,
        repository: PathBuf,
    },
    UnsupportedSourceEntry(PathBuf),
    InvalidRelativePath(PathBuf),
    Integrity(String),
    PublicationConflict,
    SnapshotNotFound(String),
    PathNotFound(PathBuf),
}

impl SnapshotError {
    fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }

    /// A stable machine-readable error category.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Repository(RepositoryError::Legacy { .. }) => "legacy_repository",
            Self::Repository(_) => "repository_error",
            Self::InvalidAuthor(_) => "invalid_backup_author",
            Self::Io { .. } => "snapshot_io_error",
            Self::UnsupportedStorage(_) => "unsupported_snapshot_storage",
            Self::UnverifiedPublication { .. } => "storage_publication_unverified",
            Self::OverlappingRoots { .. } => "overlapping_backup_roots",
            Self::UnsupportedSourceEntry(_) => "unsupported_source_entry",
            Self::InvalidRelativePath(_) => "invalid_snapshot_path",
            Self::Integrity(_) => "snapshot_integrity_error",
            Self::PublicationConflict => "publication_conflict",
            Self::SnapshotNotFound(_) => "snapshot_not_found",
            Self::PathNotFound(_) => "snapshot_path_not_found",
        }
    }
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Repository(error) => error.fmt(formatter),
            Self::InvalidAuthor(error) => error.fmt(formatter),
            Self::Io { path, source } => write!(formatter, "{}: {source}", path.display()),
            Self::UnsupportedStorage(location) => write!(
                formatter,
                "Snapshot operations are unavailable for storage at {location}"
            ),
            Self::UnverifiedPublication { location, source } => write!(
                formatter,
                "Could not verify storage for snapshot publication at {location}: {source}"
            ),
            Self::OverlappingRoots { source, repository } => write!(
                formatter,
                "Source {} overlaps repository {}",
                source.display(),
                repository.display()
            ),
            Self::UnsupportedSourceEntry(path) => {
                write!(formatter, "Unsupported source entry {}", path.display())
            }
            Self::InvalidRelativePath(path) => write!(
                formatter,
                "Invalid snapshot-relative path {}",
                path.display()
            ),
            Self::Integrity(message) => write!(formatter, "Invalid snapshot data: {message}"),
            Self::PublicationConflict => {
                formatter.write_str("Another backup published a newer repository generation")
            }
            Self::SnapshotNotFound(reference) => {
                write!(formatter, "No committed snapshot matches '{reference}'")
            }
            Self::PathNotFound(path) => {
                write!(formatter, "No snapshot entry matches {}", path.display())
            }
        }
    }
}

impl std::error::Error for SnapshotError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Repository(error) => Some(error),
            Self::InvalidAuthor(error) => Some(error),
            Self::Io { source, .. } | Self::UnverifiedPublication { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<RepositoryError> for SnapshotError {
    fn from(error: RepositoryError) -> Self {
        Self::Repository(error)
    }
}

/// Reads and publishes a complete snapshot from a source directory.
pub async fn backup(request: BackupRequest) -> Result<BackupOutcome, SnapshotError> {
    let start = Instant::now();
    let BackupRequest {
        storage,
        source,
        exclusions,
        registered_local_roots,
        author,
        message,
    } = request;
    if let Some(author) = &author {
        validate_author(author).map_err(SnapshotError::InvalidAuthor)?;
    }
    check_storage(&storage)?;
    let source = source::resolve_root(&storage, &source)?;
    storage
        .backend
        .verify_snapshot_publication()
        .await
        .map_err(|source| SnapshotError::UnverifiedPublication {
            location: storage.location().to_owned(),
            source,
        })?;
    let repository = Repository::init(storage.clone()).await?;
    let previous = publication::current_generation(&storage, repository.id()).await?;
    let captured = tokio::task::spawn_blocking(move || {
        source::capture(&source, &exclusions, &registered_local_roots)
    })
    .await
    .map_err(|error| SnapshotError::io(storage.location(), error.into()))??;
    let outcome = publication::publish(
        &storage,
        repository.id(),
        previous,
        captured,
        author,
        message,
    )
    .await?;
    Ok(BackupOutcome {
        repository_id: repository.id(),
        snapshot_id: outcome.id,
        file_count: outcome.file_count,
        logical_bytes: outcome.logical_bytes,
        elapsed: start.elapsed(),
    })
}

/// Restores verified entries from a committed snapshot into the target directory.
pub async fn restore(request: RestoreRequest) -> Result<RestoreOutcome, SnapshotError> {
    let start = Instant::now();
    let RestoreRequest {
        storage,
        reference,
        target,
        only,
    } = request;
    check_storage(&storage)?;
    let selected = only
        .as_deref()
        .map(format::RelativePath::from_path)
        .transpose()?;
    let repository = Repository::open(storage.clone()).await?;
    let manifest = publication::find_snapshot(&storage, repository.id(), &reference).await?;
    let tree = format::load_object(&storage, format::TREE, manifest.tree).await?;
    let locator = format::load_object(&storage, format::LOCATOR, manifest.locator).await?;
    let (file_count, logical_bytes) =
        target::restore(&storage, &target, tree, &locator, selected).await?;
    Ok(RestoreOutcome {
        repository_id: repository.id(),
        snapshot_id: manifest.id,
        author: manifest.author,
        message: manifest.message,
        file_count,
        logical_bytes,
        elapsed: start.elapsed(),
    })
}

fn check_storage(storage: &Storage) -> Result<(), SnapshotError> {
    if storage.backend.supports_snapshot_publication() {
        Ok(())
    } else {
        Err(SnapshotError::UnsupportedStorage(
            storage.location().to_owned(),
        ))
    }
}

fn at<T>(path: &Path, result: io::Result<T>) -> Result<T, SnapshotError> {
    result.map_err(|error| SnapshotError::io(path, error))
}

#[cfg(test)]
mod tests;
