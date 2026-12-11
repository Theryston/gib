//! Rust interface for Gib repositories.
//!
//! Select the destination [`Storage`] before initializing or opening a
//! [`Repository`]. Each repository has a persistent ID available to callers
//! without inspecting its metadata format.

mod author;
mod repository;
mod snapshot;
pub mod storage;

pub use author::{AuthorError, validate_author};
pub use repository::{Repository, RepositoryError, RepositoryId, RepositoryKey};
pub use snapshot::{
    BackupOutcome, BackupRequest, RestoreOutcome, RestoreRequest, SnapshotError, SnapshotId,
    backup, restore,
};
pub use storage::Storage;
