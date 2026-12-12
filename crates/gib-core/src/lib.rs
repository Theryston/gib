//! Rust interface for Gib repositories.
//!
//! Select the destination [`Storage`] before initializing or opening a
//! [`Repository`]. Each repository has a persistent ID available to callers
//! without inspecting its metadata format.

mod author;
mod encryption;
mod exclusion;
mod project;
mod repository;
mod snapshot;
pub mod storage;
#[cfg(windows)]
mod windows_directory;

pub use author::{AuthorError, validate_author};
pub use encryption::RepositoryAccess;
pub use exclusion::{BackupExclusion, BackupExclusionError};
pub use project::{BackupOverrides, BackupSelection, ProjectConfig, ProjectConfigError};
pub use repository::{
    Repository, RepositoryError, RepositoryId, RepositoryKey, RepositoryProtection,
};
pub use snapshot::{
    BackupCancellation, BackupOperationId, BackupOutcome, BackupPhase, BackupProgress,
    BackupRequest, BackupSize, BackupTuning, BackupTuningError, BackupTuningOverrides,
    BackupWarning, CatalogCoverage, CatalogPage, ContinueBackupRequest, DirectoryEntry,
    HistoricalCatalog, PathEntryType, PathRevision, PendingBackupEntry, PendingBackupStatus,
    PendingBackups, RestoreFailure, RestoreOutcome, RestorePhase, RestorePlan, RestoreProgress,
    RestoreReference, RestoreRequest, RestoreSnapshot, RestoreWarning, RestoreWarningKind,
    SnapshotDirectory, SnapshotDirectoryPage, SnapshotError, SnapshotId, SnapshotSummary,
    UnsupportedSourceType, backup, backup_with_progress, committed_snapshots, continue_backup,
    continue_backup_with_progress, list_directory, list_directory_page, pending_backups,
    pending_backups_with_access, plan_restore, restore,
};
pub use storage::Storage;
