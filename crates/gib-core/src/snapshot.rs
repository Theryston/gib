mod codec;
mod format;
mod history;
mod locator;
mod native;
mod pack;
mod pending;
mod publication;
mod restore;
mod source;
mod target;
mod tree;
mod tuning;

pub use history::{
    CatalogCoverage, CatalogPage, DirectoryEntry, HistoricalCatalog, PathEntryType, PathRevision,
    RestoreReference, SnapshotDirectory, SnapshotDirectoryPage, list_directory,
    list_directory_page,
};
pub use pending::{
    BackupCancellation, ContinueBackupRequest, PendingBackupEntry, PendingBackupStatus,
    PendingBackups, continue_backup, continue_backup_with_progress, pending_backups,
    pending_backups_with_access,
};
pub use restore::{
    RestorePhase, RestorePlan, RestoreProgress, RestoreSnapshot, SnapshotSummary,
    committed_snapshots, plan_restore, restore,
};
pub use tuning::{BackupSize, BackupTuning, BackupTuningError, BackupTuningOverrides};

use std::collections::BTreeSet;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::repository::RepositoryInit;
use crate::storage::{OperationLock, StorageRegistration, StorageSettings};
use crate::{
    AuthorError, BackupExclusion, Repository, RepositoryAccess, RepositoryError, RepositoryId,
    Storage, validate_author,
};

/// The identity of a committed snapshot.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialOrd, PartialEq, Serialize, Deserialize)]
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

/// The identity of a backup operation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BackupOperationId(Uuid);

impl fmt::Display for BackupOperationId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl FromStr for BackupOperationId {
    type Err = uuid::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.parse().map(Self)
    }
}

struct Provenance {
    operation: BackupOperationId,
    author: Option<String>,
    message: Option<String>,
}

/// The current stage of a backup operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupPhase {
    Preparing,
    Scanning,
    Storing,
    Publishing,
}

/// A coalesced update from an in-progress backup.
#[derive(Clone, Copy, Debug, Serialize)]
#[non_exhaustive]
pub struct BackupProgress {
    pub operation_id: BackupOperationId,
    pub phase: BackupPhase,
    pub file_count: u64,
    pub logical_bytes: u64,
    pub uploaded_bytes: u64,
    /// Source payload bytes read, including retries, while scanning.
    #[serde(skip)]
    pub source_bytes_read: u64,
    /// Unique candidate bytes checked or stored in the current storing phase.
    #[serde(skip)]
    pub stored_work_bytes: u64,
    /// Total candidate bytes for the storing phase, available once scanning finishes.
    #[serde(skip)]
    pub total_work_bytes: u64,
    /// A live counters update between the established phase and upload events.
    #[serde(skip)]
    pub activity_only: bool,
}

struct Progress<F> {
    event: BackupProgress,
    emitted: Instant,
    live_emitted: Instant,
    report: F,
}

impl<F: FnMut(BackupProgress)> Progress<F> {
    fn phase(&mut self, phase: BackupPhase) {
        self.event.phase = phase;
        (self.report)(self.event);
        self.emitted = Instant::now();
        self.live_emitted = self.emitted;
    }

    fn activity(&mut self) {
        (self.report)(BackupProgress {
            activity_only: true,
            ..self.event
        });
    }

    fn stored(&mut self, work_bytes: u64, uploaded_bytes: u64) {
        self.event.stored_work_bytes += work_bytes;
        if uploaded_bytes != self.event.uploaded_bytes {
            self.event.uploaded_bytes = uploaded_bytes;
            if self.emitted.elapsed() >= Duration::from_millis(250) {
                self.phase(BackupPhase::Storing);
                return;
            }
        }
        if self.live_emitted.elapsed() >= Duration::from_millis(250) {
            self.activity();
            self.live_emitted = Instant::now();
        }
    }
}

/// The repository destination and source directory for a backup.
#[derive(Clone, Debug)]
pub struct BackupRequest {
    storage: Storage,
    access: RepositoryAccess,
    source: PathBuf,
    exclusions: BTreeSet<BackupExclusion>,
    registered_local_roots: Vec<PathBuf>,
    author: Option<String>,
    message: Option<String>,
    tuning: BackupTuning,
    reuse_cache: bool,
    cache_directory: Option<PathBuf>,
    cancellation: BackupCancellation,
}

impl BackupRequest {
    /// Selects an explicit repository and source directory.
    pub fn new(storage: Storage, source: impl Into<PathBuf>) -> Self {
        Self {
            storage,
            access: RepositoryAccess::default(),
            source: source.into(),
            exclusions: BTreeSet::new(),
            registered_local_roots: Vec::new(),
            author: None,
            message: None,
            tuning: BackupTuning::default(),
            reuse_cache: true,
            cancellation: BackupCancellation::default(),
            cache_directory: None,
        }
    }

    /// Supplies application-provided repository credentials and creation policy.
    pub fn with_access(mut self, access: RepositoryAccess) -> Self {
        self.access = access;
        self
    }

    /// Supplies a handle for stopping the backup before publication.
    pub fn with_cancellation(mut self, cancellation: BackupCancellation) -> Self {
        self.cancellation = cancellation;
        self
    }

    /// Selects a directory dedicated to disposable source-cache state.
    ///
    /// Gib omits this directory when it is beneath the source root.
    pub fn with_source_cache_directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.cache_directory = Some(directory.into());
        self
    }

    /// Bypasses the source cache while retaining repository deduplication.
    pub fn without_cache(mut self) -> Self {
        self.reuse_cache = false;
        self
    }

    /// Selects chunking, compression and resource limits for this backup.
    pub fn with_tuning(mut self, tuning: BackupTuning) -> Self {
        self.tuning = tuning;
        self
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
    pub operation_id: BackupOperationId,
    pub snapshot_id: SnapshotId,
    pub file_count: u64,
    pub logical_bytes: u64,
    /// Bytes in newly written snapshot objects, including data packs.
    pub uploaded_bytes: u64,
    /// Bytes in newly written data packs, including pack framing.
    pub data_pack_bytes_uploaded: u64,
    /// Peak bytes reserved for source, transform or transfer buffers.
    pub peak_reserved_bytes: usize,
    /// Peak number of concurrent work reservations for transformations.
    pub peak_processing_workers: usize,
    /// Bytes read from source file payloads, including reads retried after a change.
    pub source_bytes_read: u64,
    /// Logical bytes reused from validated source-cache entries.
    pub reused_logical_bytes: u64,
    pub warnings: Vec<BackupWarning>,
    pub cleanup_warnings: Vec<String>,
    pub elapsed: Duration,
}

/// An eligible source entry the backup could not represent.
#[derive(Debug)]
#[non_exhaustive]
pub enum BackupWarning {
    UnsupportedEntry {
        path: PathBuf,
        entry_type: UnsupportedSourceType,
    },
}

/// The type of an unsupported special source entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum UnsupportedSourceType {
    Fifo,
    Socket,
    CharacterDevice,
    BlockDevice,
    Other,
}

impl fmt::Display for UnsupportedSourceType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Fifo => "FIFO",
            Self::Socket => "socket",
            Self::CharacterDevice => "character device",
            Self::BlockDevice => "block device",
            Self::Other => "special entry",
        };
        formatter.write_str(name)
    }
}

/// An explicit snapshot reference, target, and optional path selection.
#[derive(Clone, Debug)]
pub struct RestoreRequest {
    storage: Storage,
    access: RepositoryAccess,
    reference: String,
    target: PathBuf,
    only: Option<Vec<PathBuf>>,
    overwrite: bool,
}

impl RestoreRequest {
    /// Selects a full restore by exact snapshot ID or `latest`.
    pub fn new(storage: Storage, reference: impl Into<String>, target: impl Into<PathBuf>) -> Self {
        Self {
            storage,
            access: RepositoryAccess::default(),
            reference: reference.into(),
            target: target.into(),
            only: None,
            overwrite: false,
        }
    }

    /// Supplies credentials to unlock this repository.
    pub fn with_access(mut self, access: RepositoryAccess) -> Self {
        self.access = access;
        self
    }

    /// Selects one literal relative path or subtree within the snapshot.
    pub fn only(mut self, path: impl Into<PathBuf>) -> Self {
        self.only = Some(vec![path.into()]);
        self
    }

    /// Selects literal paths or subtrees. Each must exist in the snapshot.
    pub fn with_paths(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.only = Some(paths.into_iter().collect());
        self
    }

    /// Authorizes replacing existing regular files that differ from the snapshot.
    pub fn with_overwrite(mut self) -> Self {
        self.overwrite = true;
        self
    }
}

/// Results from applying a committed snapshot, including any failed entries.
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
    /// Whether execution stopped before applying all selected entries.
    pub canceled: bool,
    /// Snapshot-relative paths installed or updated with applicable metadata.
    pub restored_paths: Vec<PathBuf>,
    /// Directories created below the target, including parents of selected paths.
    /// On cancellation, a created directory may still await its saved metadata.
    pub created_directories: Vec<PathBuf>,
    /// Snapshot-relative paths that already matched their applicable metadata and content.
    pub unchanged_paths: Vec<PathBuf>,
    pub failures: Vec<RestoreFailure>,
    pub warnings: Vec<RestoreWarning>,
}

/// A failure specific to a selected snapshot entry.
#[derive(Debug)]
#[non_exhaustive]
pub struct RestoreFailure {
    pub path: PathBuf,
    pub error: SnapshotError,
}

/// A successfully verified restore with destination-specific metadata projection.
#[derive(Debug)]
#[non_exhaustive]
pub struct RestoreWarning {
    pub path: PathBuf,
    pub kind: RestoreWarningKind,
}

/// Compatibility adjustments required by the destination filesystem.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RestoreWarningKind {
    ReadonlyProjection,
    TimestampPrecision { precision_nanos: u32 },
}

impl RestoreWarningKind {
    /// A stable machine-readable warning category.
    pub fn code(self) -> &'static str {
        match self {
            Self::ReadonlyProjection => "restore_readonly_projection",
            Self::TimestampPrecision { .. } => "restore_timestamp_precision",
        }
    }
}

impl fmt::Display for RestoreWarningKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadonlyProjection => {
                formatter.write_str("Applied the read-only projection of the recorded mode")
            }
            Self::TimestampPrecision { precision_nanos } => write!(
                formatter,
                "Applied modification time at destination precision of {precision_nanos} nanoseconds"
            ),
        }
    }
}

/// An error that prevented backup or restore from completing.
#[derive(Debug)]
#[non_exhaustive]
pub enum SnapshotError {
    Repository(RepositoryError),
    InvalidAuthor(AuthorError),
    InvalidTuning(BackupTuningError),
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
    Catalog(String),
    PublicationConflict {
        operation_id: BackupOperationId,
    },
    PublicationUncertain {
        operation_id: BackupOperationId,
        source: Box<SnapshotError>,
    },
    BackupCanceled {
        operation_id: Option<BackupOperationId>,
    },
    BackupBusy(BackupOperationId),
    PendingBackupNotFound(String),
    AmbiguousPendingBackup(String),
    ConflictingBackupOption(&'static str),
    BackupSourceChanged(PathBuf),
    SnapshotNotFound(String),
    AmbiguousSnapshot(String),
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
            Self::Repository(RepositoryError::PasswordRequired { .. }) => {
                "repository_password_required"
            }
            Self::Repository(RepositoryError::InvalidPassword { .. }) => {
                "invalid_repository_password"
            }
            Self::Repository(RepositoryError::AuthenticationFailed { .. }) => {
                "repository_authentication_failed"
            }
            Self::Repository(RepositoryError::ProtectionConflict { .. }) => {
                "repository_protection_conflict"
            }
            Self::Repository(_) => "repository_error",
            Self::InvalidAuthor(_) => "invalid_backup_author",
            Self::InvalidTuning(_) => "invalid_backup_tuning",
            Self::Io { .. } => "snapshot_io_error",
            Self::UnsupportedStorage(_) => "unsupported_snapshot_storage",
            Self::UnverifiedPublication { .. } => "storage_publication_unverified",
            Self::OverlappingRoots { .. } => "overlapping_backup_roots",
            Self::UnsupportedSourceEntry(_) => "unsupported_source_entry",
            Self::InvalidRelativePath(_) => "invalid_snapshot_path",
            Self::Integrity(_) => "snapshot_integrity_error",
            Self::Catalog(_) => "historical_catalog_error",
            Self::PublicationConflict { .. } => "publication_conflict",
            Self::PublicationUncertain { .. } => "publication_uncertain",
            Self::BackupCanceled { .. } => "backup_canceled",
            Self::BackupBusy(_) => "backup_busy",
            Self::PendingBackupNotFound(_) => "pending_backup_not_found",
            Self::AmbiguousPendingBackup(_) => "ambiguous_pending_backup",
            Self::ConflictingBackupOption(_) => "conflicting_backup_option",
            Self::BackupSourceChanged(_) => "backup_source_changed",
            Self::SnapshotNotFound(_) => "snapshot_not_found",
            Self::AmbiguousSnapshot(_) => "ambiguous_snapshot",
            Self::PathNotFound(_) => "snapshot_path_not_found",
        }
    }
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Repository(error) => error.fmt(formatter),
            Self::InvalidAuthor(error) => error.fmt(formatter),
            Self::InvalidTuning(error) => error.fmt(formatter),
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
            Self::Catalog(message) => write!(formatter, "Historical catalog: {message}"),
            Self::PublicationConflict { operation_id } => write!(
                formatter,
                "Another backup published a newer repository generation. Continue with --continue {operation_id}"
            ),
            Self::PublicationUncertain {
                operation_id,
                source,
            } => write!(
                formatter,
                "Could not confirm publication for backup {operation_id}: {source}. Check with --continue {operation_id}"
            ),
            Self::BackupCanceled { operation_id } => {
                formatter.write_str("Backup canceled before publication")?;
                if let Some(id) = operation_id {
                    write!(formatter, ". Continue with --continue {id}")?;
                }
                Ok(())
            }
            Self::BackupBusy(id) => write!(formatter, "Backup {id} is already active"),
            Self::PendingBackupNotFound(reference) => {
                write!(formatter, "No pending backup matches '{reference}'")
            }
            Self::AmbiguousPendingBackup(reference) => {
                write!(
                    formatter,
                    "More than one pending backup matches '{reference}'"
                )
            }
            Self::ConflictingBackupOption(option) => {
                write!(
                    formatter,
                    "{option} conflicts with the saved backup settings"
                )
            }
            Self::BackupSourceChanged(path) => write!(
                formatter,
                "Could not verify {} as the original backup source",
                path.display()
            ),
            Self::SnapshotNotFound(reference) => {
                write!(formatter, "No committed snapshot matches '{reference}'")
            }
            Self::AmbiguousSnapshot(reference) => {
                write!(
                    formatter,
                    "More than one committed snapshot matches '{reference}'"
                )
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
            Self::InvalidTuning(error) => Some(error),
            Self::Io { source, .. } | Self::UnverifiedPublication { source, .. } => Some(source),
            Self::PublicationUncertain { source, .. } => Some(source.as_ref()),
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
    backup_with_progress(request, |_| {}).await
}

/// Reads and publishes a complete snapshot, reporting progress before completion.
pub async fn backup_with_progress(
    request: BackupRequest,
    report: impl FnMut(BackupProgress),
) -> Result<BackupOutcome, SnapshotError> {
    let start = Instant::now();
    let limits = request
        .tuning
        .limits(request.access.create_encrypted)
        .map_err(SnapshotError::InvalidTuning)?;
    if let Some(author) = &request.author {
        validate_author(author).map_err(SnapshotError::InvalidAuthor)?;
    }
    let storage = checked_local_storage(&request.storage)?;
    check_storage(&storage)?;
    let source = source::resolve_root(&storage, &request.source)?;
    let mut random = [0; 16];
    getrandom::fill(&mut random)
        .map_err(|error| SnapshotError::io(storage.location(), error.into()))?;
    let id = BackupOperationId(uuid::Builder::from_random_bytes(random).into_uuid());
    let progress = preparing(id, start, report);
    request.cancellation.check(None)?;
    // The user-supplied progress callback runs after initial source validation.
    // Check that the resolved physical Local path still names the same location.
    if let Some(path) = storage.backend.local_root()
        && at(path, source::resolve_location(path))? != path
    {
        return Err(SnapshotError::io(
            path,
            io::Error::other("Local repository path changed"),
        ));
    }
    let (verified, opened) = tokio::join!(verify_publication(&storage), async {
        let prepared = Repository::prepare_init(&storage, &request.access).await?;
        let previous = match &prepared {
            RepositoryInit::Open(repository) => {
                Some(backup_predecessor(&repository.storage, repository.id()).await)
            }
            RepositoryInit::Create { .. } => None,
        };
        Ok::<_, RepositoryError>((prepared, previous))
    },);
    verified?;
    request.cancellation.check(None)?;
    let (prepared, previous) = opened?;
    let previous = previous.transpose()?;
    let repository = Repository::finish_init(storage, &request.access, prepared).await?;
    let storage = &repository.storage;
    let limits = if repository.is_encrypted() && !request.access.create_encrypted {
        request
            .tuning
            .limits(true)
            .map_err(SnapshotError::InvalidTuning)?
    } else {
        limits
    };
    request.cancellation.check(None)?;
    let checkpoint = pending::Checkpoint::new(repository.id(), id, &source, &request)?;
    let (started, previous) = tokio::join!(
        async {
            let ownership = pending::lock(storage, id).await?;
            let saved = match request.cancellation.check(Some(id)) {
                Ok(()) => checkpoint.save(storage).await,
                Err(error) => Err(error),
            };
            Ok::<_, SnapshotError>((ownership, saved))
        },
        async {
            match previous {
                Some(previous) => Ok(previous),
                // A concurrent initializer may already have published while this
                // operation waited for capability verification and initialization.
                None => backup_predecessor(storage, repository.id()).await,
            }
        },
    );
    let (ownership, saved) = started?;
    let mut ownership = Some(ownership);
    let result = async {
        let previous = match (previous, saved) {
            (Ok(previous), Ok(())) => previous,
            (_, Err(error @ SnapshotError::BackupCanceled { .. })) => return Err(error),
            (Err(error), Ok(())) => {
                // Nothing was scanned. Avoid leaving a checkpoint just because
                // this read-only prerequisite finished after the header write.
                let _ = pending::Work::new(storage, id).finish(id).await;
                return Err(error);
            }
            (Err(error), Err(_)) | (Ok(_), Err(error)) => return Err(error),
        };
        run_backup(
            storage,
            repository.id(),
            checkpoint,
            source,
            request.cancellation,
            request.reuse_cache,
            limits,
            false,
            previous,
            publication::Journal::default(),
            &mut ownership,
            progress,
            start,
        )
        .await
    }
    .await;
    pending::unlock(storage, id, ownership, result).await
}

async fn resume(
    request: ContinueBackupRequest,
    report: impl FnMut(BackupProgress),
) -> Result<BackupOutcome, SnapshotError> {
    let start = Instant::now();
    let storage = checked_local_storage(&request.storage)?;
    check_storage(&storage)?;
    let repository = Repository::open_with_access(storage, &request.access).await?;
    let storage = &repository.storage;
    let id = pending::resolve(storage, &request.reference).await?;
    let repository_id = repository.id();
    let mut progress = preparing(id, start, report);
    let inspect = || publication::inspect(storage, repository_id, id);
    if let publication::Recovery::Committed(outcome) = inspect().await? {
        let cleanup = pending::finish_committed(storage, id).await;
        return Ok(backup_outcome(repository_id, id, outcome, cleanup, start));
    }
    let checkpoint = match pending::Checkpoint::load(storage, repository_id, id).await {
        Ok(checkpoint) => checkpoint,
        Err(SnapshotError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            // The first check can race with another owner committing and
            // cleaning up the pending work.
            if let publication::Recovery::Committed(outcome) = inspect().await? {
                let cleanup = pending::finish_committed(storage, id).await;
                return Ok(backup_outcome(repository_id, id, outcome, cleanup, start));
            }
            return Err(SnapshotError::PendingBackupNotFound(request.reference));
        }
        Err(error) => return Err(error),
    };
    // Reject invalid invocation settings while the repository is still read-only.
    resume_limits(&checkpoint, &request, repository.is_encrypted())?;
    verify_publication(storage).await?;
    let mut ownership = Some(pending::lock(storage, id).await?);
    let result = async {
        let recovery = inspect().await?;
        if let publication::Recovery::Committed(outcome) = recovery {
            let cleanup = pending::Work::new(storage, id)
                .finish_published(id, ownership.take().expect("claimed operation"), true)
                .await;
            return Ok(backup_outcome(repository_id, id, outcome, cleanup, start));
        }
        let checkpoint = pending::Checkpoint::load(storage, repository_id, id).await?;
        let limits = resume_limits(&checkpoint, &request, repository.is_encrypted())?;
        let journal = match recovery {
            publication::Recovery::Committed(_) => unreachable!("handled above"),
            publication::Recovery::Awaiting(proposal) => {
                progress.phase(BackupPhase::Publishing);
                request
                    .cancellation
                    .check(Some(id))
                    .map_err(|source| proposal.uncertain(source))?;
                let outcome = proposal.recovered(proposal.commit(storage).await?);
                let cleanup = pending::Work::new(storage, id)
                    .finish_published(id, ownership.take().expect("claimed operation"), true)
                    .await;
                return Ok(backup_outcome(repository_id, id, outcome, cleanup, start));
            }
            publication::Recovery::Ready(journal) => journal,
        };
        request.cancellation.check(Some(id))?;
        let path = checkpoint.source_path()?;
        let source = source::resolve_root(storage, request.source.as_deref().unwrap_or(&path))?;
        checkpoint.verify_source(&source)?;
        let previous = backup_predecessor(storage, repository.id()).await?;
        run_backup(
            storage,
            repository.id(),
            checkpoint,
            source,
            request.cancellation,
            request.reuse_cache,
            limits,
            true,
            previous,
            journal,
            &mut ownership,
            progress,
            start,
        )
        .await
    }
    .await;
    pending::unlock(storage, id, ownership, result).await
}

fn resume_limits(
    checkpoint: &pending::Checkpoint,
    request: &ContinueBackupRequest,
    encrypted: bool,
) -> Result<tuning::Limits, SnapshotError> {
    pending::require_match(
        request.author.as_ref(),
        checkpoint.author.as_ref(),
        "author",
    )?;
    pending::require_match(
        request.message.as_ref(),
        checkpoint.message.as_ref(),
        "--comment",
    )?;
    if let Some(exclusions) = &request.exclusions
        && !exclusions.is_subset(&checkpoint.exclusions()?)
    {
        return Err(SnapshotError::ConflictingBackupOption("--ignore"));
    }
    checkpoint
        .resume_tuning(request.tuning)?
        .limits(encrypted)
        .map_err(SnapshotError::InvalidTuning)
}

fn checked_local_storage(storage: &Storage) -> Result<Storage, SnapshotError> {
    let Some(path) = storage.backend.local_root() else {
        return Ok(storage.clone());
    };
    let resolved = at(path, source::resolve_location(path))?;
    at(&resolved, storage.with_resolved_local_root(&resolved))
}

async fn verify_publication(storage: &Storage) -> Result<(), SnapshotError> {
    storage
        .backend
        .verify_snapshot_publication()
        .await
        .map_err(|source| SnapshotError::UnverifiedPublication {
            location: storage.location().to_owned(),
            source,
        })
}

fn preparing<F: FnMut(BackupProgress)>(
    id: BackupOperationId,
    start: Instant,
    report: F,
) -> Progress<F> {
    let mut progress = Progress {
        report,
        emitted: start,
        live_emitted: start,
        event: BackupProgress {
            operation_id: id,
            phase: BackupPhase::Preparing,
            file_count: 0,
            logical_bytes: 0,
            uploaded_bytes: 0,
            source_bytes_read: 0,
            stored_work_bytes: 0,
            total_work_bytes: 0,
            activity_only: false,
        },
    };
    progress.phase(BackupPhase::Preparing);
    progress
}

async fn backup_predecessor(
    storage: &Storage,
    repository_id: RepositoryId,
) -> Result<Option<(publication::Generation, format::Manifest)>, SnapshotError> {
    let Some(generation) = publication::current_generation(storage, repository_id).await? else {
        return Ok(None);
    };
    let snapshot = publication::load_snapshot(storage, &generation).await?;
    Ok(Some((generation, snapshot)))
}

#[allow(clippy::too_many_arguments)]
async fn run_backup(
    storage: &Storage,
    repository_id: RepositoryId,
    checkpoint: pending::Checkpoint,
    source: source::SourceRoot,
    cancellation: BackupCancellation,
    reuse_cache: bool,
    limits: tuning::Limits,
    continuing: bool,
    previous: Option<(publication::Generation, format::Manifest)>,
    journal: publication::Journal,
    ownership: &mut Option<OperationLock>,
    mut progress: Progress<impl FnMut(BackupProgress)>,
    start: Instant,
) -> Result<BackupOutcome, SnapshotError> {
    let operation_id = checkpoint.operation_id;
    cancellation.check(Some(operation_id))?;
    let (previous, previous_snapshot) = previous.unzip();
    let limits = if !continuing && previous.is_none() && storage.backend.local_root().is_some() {
        limits.for_initial_local_backup()
    } else {
        limits
    };
    let exclusions = checkpoint.exclusions()?;
    let local_storage_roots = checkpoint.storage_roots()?;
    let cache_directory = checkpoint.cache_directory()?;
    let predecessor = previous_snapshot
        .as_ref()
        .and_then(|manifest| manifest.source_inventory);
    let mut work = pending::Work::new(storage, operation_id);
    let reusable = if continuing {
        let root = previous_snapshot.as_ref().map(|manifest| manifest.locator);
        work.load(root, &cancellation, operation_id).await?
    } else {
        pending::Reusable::default()
    };
    let mut writer = pack::PackWriter::new(
        storage,
        previous_snapshot.as_ref().map(|manifest| manifest.locator),
        reusable.records,
        !reusable.damaged_packs.is_empty(),
        limits,
        &cancellation,
        operation_id,
        &mut work,
    )?;
    let scan_cancellation = cancellation.clone();
    let encryption = storage.encryption.clone();
    progress.phase(BackupPhase::Scanning);
    let previous_tree = previous_snapshot
        .as_ref()
        .filter(|manifest| manifest.source_inventory.is_none())
        .map(|manifest| manifest.tree);
    let (source, fallback_reuse) = if let (true, Some(directory), Some(tree)) =
        (reuse_cache, cache_directory.as_ref(), previous_tree)
    {
        let directory = directory.clone();
        let encryption = encryption.clone();
        let exclusions = exclusions.clone();
        let storage_roots = local_storage_roots.clone();
        let (source, cached) = tokio::task::spawn_blocking(move || {
            let cached = source::load_fingerprint_cache(
                &source,
                &directory,
                repository_id,
                encryption,
                &exclusions,
                &storage_roots,
                tree,
            );
            (source, cached)
        })
        .await
        .map_err(|error| SnapshotError::io(storage.location(), error.into()))?;
        let reuse = if let Some((scope, fingerprints)) = cached {
            tree::load(storage, tree).await.ok().map(|mut tree| {
                tree.entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
                source::Reuse {
                    scope,
                    fingerprints,
                    tree,
                }
            })
        } else {
            None
        };
        (source, reuse)
    } else {
        (source, None)
    };
    cancellation.check(Some(operation_id))?;
    let (scan_updates, mut reports) = tokio::sync::watch::channel(source::ScanActivity::default());
    let (windows, mut pending_window) = tokio::sync::mpsc::channel(1);
    let mut scan = tokio::task::spawn_blocking(move || {
        let mut in_flight: Option<tokio::sync::oneshot::Receiver<()>> = None;
        let stopped =
            || SnapshotError::io("Backup pack writer", io::Error::other("staging stopped"));
        let captured = source::capture(
            &source,
            source::ScanOptions {
                encryption,
                exclusions: &exclusions,
                local_storage_roots: &local_storage_roots,
                cache_directory: cache_directory.as_deref(),
                reuse_cache,
                repository_id,
                predecessor,
                fallback_reuse,
                limits,
                cancellation: &scan_cancellation,
                operation_id,
                pending_files: reusable.files,
                report: Some(source::ScanReport::new(scan_updates)),
            },
            |window| {
                if let Some(previous) = in_flight.take() {
                    previous.blocking_recv().map_err(|_| stopped())?;
                }
                let (release, staged) = tokio::sync::oneshot::channel();
                windows
                    .blocking_send((window, release))
                    .map_err(|_| stopped())?;
                if limits.overlap {
                    in_flight = Some(staged);
                } else {
                    staged.blocking_recv().map_err(|_| stopped())?;
                }
                Ok(())
            },
        )?;
        if let Some(staged) = in_flight {
            staged.blocking_recv().map_err(|_| stopped())?;
        }
        Ok(captured)
    });
    let mut reports_open = true;
    let scanned = loop {
        tokio::select! {
            result = &mut scan => break result,
            Some((window, release)) = pending_window.recv() => {
                let result = writer.store(window, false, |bytes, written| {
                    progress.event.stored_work_bytes += bytes;
                    progress.event.uploaded_bytes = written;
                }).await;
                if let Err(error) = result {
                    drop(release);
                    let _ = scan.await;
                    if matches!(error, SnapshotError::BackupCanceled { .. }) {
                        writer.flush_pack_checkpoints().await?;
                    }
                    return Err(error);
                }
                progress.activity();
                let _ = release.send(());
            }
            report = reports.changed(), if reports_open => {
                if report.is_err() {
                    reports_open = false;
                    continue;
                }
                let activity = *reports.borrow_and_update();
                progress.event.file_count = activity.file_count;
                progress.event.logical_bytes = activity.logical_bytes;
                progress.event.source_bytes_read = activity.source_bytes_read;
                progress.activity();
            }
        }
    }
    .map_err(|error| SnapshotError::io(storage.location(), error.into()))?;
    let mut captured = match scanned.and_then(|captured| {
        cancellation.check(Some(operation_id))?;
        Ok(captured)
    }) {
        Err(error @ SnapshotError::BackupCanceled { .. }) => {
            writer.flush_pack_checkpoints().await?;
            return Err(error);
        }
        scanned => scanned?,
    };
    progress.event.file_count = captured.file_count;
    progress.event.logical_bytes = captured.logical_bytes;
    progress.event.source_bytes_read = captured.source_bytes_read;
    progress.event.total_work_bytes =
        progress.event.stored_work_bytes + writer.pending_bytes() + captured.pack.work_bytes();
    progress.phase(BackupPhase::Storing);
    let stored = captured
        .pack
        .seal(&mut writer, |bytes, written| {
            progress.stored(bytes, written)
        })
        .await;
    if matches!(stored, Err(SnapshotError::BackupCanceled { .. })) {
        writer.flush_pack_checkpoints().await?;
    }
    stored?;
    let (records, transfer, index) = writer.finish();
    let outcome = publication::publish(
        storage,
        repository_id,
        previous,
        previous_snapshot,
        captured,
        Provenance {
            operation: operation_id,
            author: checkpoint.author,
            message: checkpoint.message,
        },
        &mut progress,
        &mut work,
        index,
        records,
        transfer,
        &cancellation,
        journal,
    )
    .await?;
    let cleanup = work
        .finish_published(
            operation_id,
            ownership.take().expect("claimed operation"),
            false,
        )
        .await;
    Ok(backup_outcome(
        repository_id,
        operation_id,
        outcome,
        cleanup,
        start,
    ))
}

fn backup_outcome(
    repository_id: RepositoryId,
    operation_id: BackupOperationId,
    outcome: publication::Published,
    cleanup_warnings: Vec<String>,
    start: Instant,
) -> BackupOutcome {
    BackupOutcome {
        repository_id,
        operation_id,
        snapshot_id: outcome.id,
        file_count: outcome.file_count,
        logical_bytes: outcome.logical_bytes,
        uploaded_bytes: outcome.transfer.uploaded_bytes,
        data_pack_bytes_uploaded: outcome.transfer.data_pack_bytes_uploaded,
        peak_reserved_bytes: outcome.transfer.peak_reserved_bytes,
        peak_processing_workers: outcome.transfer.peak_processing_workers,
        source_bytes_read: outcome.source_bytes_read,
        reused_logical_bytes: outcome.reused_logical_bytes,
        warnings: outcome.warnings,
        cleanup_warnings,
        elapsed: start.elapsed(),
    }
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

#[cfg(all(test, any(unix, windows)))]
mod restore_tests;
