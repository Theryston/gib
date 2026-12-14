use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;

use super::format::{Manifest, RelativePath};
use super::{
    RestoreOutcome, RestoreRequest, SnapshotDirectoryPage, SnapshotError, SnapshotId,
    check_storage, history, locator, publication, target, tree,
};
use crate::{Repository, RepositoryId, Storage};

/// Identifies a committed snapshot and its available manifest metadata.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SnapshotSummary {
    pub id: SnapshotId,
    pub comment: Option<String>,
    pub author: Option<String>,
    /// The time recorded by the client when it assembled the manifest.
    pub created_at: Option<time::OffsetDateTime>,
    /// Total bytes of regular files counted per path, including reused files.
    pub logical_bytes: Option<u64>,
}

/// A committed snapshot pinned for browsing and restore.
pub struct RestoreSnapshot {
    storage: Storage,
    repository_id: RepositoryId,
    manifest: Manifest,
}

impl RestoreSnapshot {
    /// Resolves an exact ID, unique prefix, or `latest` in the repository's commit order.
    pub async fn open(storage: Storage, reference: &str) -> Result<Self, SnapshotError> {
        check_storage(&storage)?;
        let repository = Repository::open(storage).await?;
        Self::open_with_repository(repository, reference).await
    }

    /// Pins a committed snapshot in the caller's unlocked repository session.
    pub async fn open_with_repository(
        repository: Repository,
        reference: &str,
    ) -> Result<Self, SnapshotError> {
        let repository_id = repository.id();
        let storage = repository.storage;
        check_storage(&storage)?;
        let manifest = publication::find_snapshot(&storage, repository_id, reference).await?;
        Ok(Self {
            storage,
            repository_id,
            manifest,
        })
    }

    /// Returns the exact ID of the pinned snapshot.
    pub fn id(&self) -> SnapshotId {
        self.manifest.id
    }

    /// Reads up to `limit` immediate children of a directory from the pinned snapshot.
    ///
    /// An empty directory path selects the root. Pass a returned `next` to continue.
    pub async fn directory_page(
        &self,
        directory: impl AsRef<Path>,
        after: Option<&Path>,
        limit: NonZeroUsize,
    ) -> Result<SnapshotDirectoryPage, SnapshotError> {
        history::snapshot_directory_page(
            &self.storage,
            &self.manifest,
            directory.as_ref(),
            after,
            limit.get(),
        )
        .await
    }

    /// Inspects the target for the pinned snapshot without writing destination entries.
    ///
    /// With no path list, the plan selects the whole snapshot. A supplied path list must
    /// be nonempty, and each literal snapshot-relative path must exist.
    pub async fn plan(
        self,
        target: impl AsRef<Path>,
        paths: Option<Vec<PathBuf>>,
    ) -> Result<RestorePlan, SnapshotError> {
        let start = Instant::now();
        let (tree, paths) = match paths {
            None => (tree::load(&self.storage, self.manifest.tree).await?, None),
            Some(paths) => {
                if paths.is_empty() {
                    return Err(SnapshotError::InvalidRelativePath(PathBuf::new()));
                }
                let selected = paths
                    .iter()
                    .map(|path| RelativePath::from_path(path))
                    .collect::<Result<_, _>>()?;
                let (tree, selected) =
                    tree::load_selection(&self.storage, self.manifest.tree, selected).await?;
                let paths = selected
                    .iter()
                    .map(RelativePath::to_path)
                    .collect::<Result<_, _>>()?;
                (tree, Some(paths))
            }
        };
        let destination = target::prepare(&self.storage, target.as_ref(), tree)?;
        Ok(RestorePlan {
            snapshot: self,
            paths,
            destination,
            overwrite: false,
            planning_time: start.elapsed(),
        })
    }
}

/// The next restore action before a destination write.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RestorePhase {
    Preparing,
    Directory,
    File,
    SymbolicLink,
    DirectoryMetadata,
}

/// The upcoming action and totals for already installed regular files.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct RestoreProgress<'a> {
    pub phase: RestorePhase,
    /// The selected path relative to the target, when processing an entry.
    pub path: Option<&'a Path>,
    pub file_count: u64,
    pub logical_bytes: u64,
    /// Regular files whose restore attempt has finished, including skipped and failed files.
    pub files_checked: usize,
    /// Regular files in the execution plan.
    pub files_total: usize,
    /// Logical bytes represented by the files checked and by the full file plan.
    pub bytes_checked: u64,
    pub bytes_total: u64,
}

/// A reviewed restore anchored to a committed snapshot and destination observations.
pub struct RestorePlan {
    snapshot: RestoreSnapshot,
    paths: Option<Vec<PathBuf>>,
    destination: target::RestorePlan,
    overwrite: bool,
    planning_time: Duration,
}

impl RestorePlan {
    /// The exact snapshot this plan will restore.
    pub fn snapshot_id(&self) -> SnapshotId {
        self.snapshot.id()
    }

    /// Returns the comment recorded in the reviewed snapshot.
    pub fn comment(&self) -> Option<&str> {
        self.snapshot.manifest.message.as_deref()
    }

    /// The absolute restore destination.
    pub fn target(&self) -> &Path {
        self.destination.target()
    }

    /// The disjoint literal selections, or no list for a whole-snapshot restore.
    pub fn selected_paths(&self) -> Option<&[PathBuf]> {
        self.paths.as_deref()
    }

    /// The relative destination paths that differ from their planned entries.
    pub fn collisions(&self) -> &[PathBuf] {
        self.destination.collisions()
    }

    /// Approves differences in the reviewed plan. Unsafe entry types still fail by path.
    pub fn with_overwrite(mut self) -> Self {
        self.overwrite = true;
        self
    }

    /// Revalidates destination observations and applies this plan once.
    ///
    /// Each verified file is installed atomically. Restore does not force the destination
    /// filesystem to persist the installed entries before returning.
    pub async fn execute(self) -> Result<RestoreOutcome, SnapshotError> {
        self.execute_with_progress(|_| ControlFlow::Continue(()))
            .await
    }

    /// Applies the plan with an opportunity to stop before each destination action.
    ///
    /// Returning `ControlFlow::Break(())` stops before that action and returns
    /// a canceled outcome with work already applied. A verified file installation
    /// finishes atomically before the next callback runs.
    pub async fn execute_with_progress(
        self,
        mut report: impl FnMut(RestoreProgress<'_>) -> ControlFlow<()>,
    ) -> Result<RestoreOutcome, SnapshotError> {
        let Self {
            snapshot,
            destination,
            overwrite,
            planning_time,
            ..
        } = self;
        let start = Instant::now();
        let retained = publication::current_generation(&snapshot.storage, snapshot.repository_id)
            .await?
            .is_some_and(|head| !head.removed_snapshots.contains(&snapshot.manifest.id));
        if !retained {
            return Err(SnapshotError::SnapshotNotFound(
                snapshot.manifest.id.to_string(),
            ));
        }
        let mut locator =
            locator::Reader::open(&snapshot.storage, Some(snapshot.manifest.locator)).await?;
        let applied = destination
            .apply(&snapshot.storage, &mut locator, overwrite, &mut report)
            .await?;
        Ok(RestoreOutcome {
            repository_id: snapshot.repository_id,
            snapshot_id: snapshot.manifest.id,
            author: snapshot.manifest.author,
            message: snapshot.manifest.message,
            file_count: applied.file_count,
            logical_bytes: applied.logical_bytes,
            elapsed: planning_time + start.elapsed(),
            canceled: applied.canceled,
            restored_paths: applied.restored_paths,
            created_directories: applied.created_directories,
            unchanged_paths: applied.unchanged_paths,
            failures: applied.failures,
            warnings: applied.warnings,
        })
    }
}

/// Inspects one committed snapshot and its destination without writing.
pub async fn plan_restore(request: RestoreRequest) -> Result<RestorePlan, SnapshotError> {
    check_storage(&request.storage)?;
    let repository = Repository::open_with_access(request.storage, &request.access).await?;
    let snapshot = RestoreSnapshot::open_with_repository(repository, &request.reference).await?;
    let mut plan = snapshot.plan(request.target, request.only).await?;
    plan.overwrite = request.overwrite;
    Ok(plan)
}

/// Restores verified entries from a committed snapshot into the target directory.
pub async fn restore(request: RestoreRequest) -> Result<RestoreOutcome, SnapshotError> {
    plan_restore(request).await?.execute().await
}

/// Returns exact committed snapshot IDs in newest-first commit order.
pub async fn committed_snapshots(storage: Storage) -> Result<Vec<SnapshotId>, SnapshotError> {
    check_storage(&storage)?;
    let repository = Repository::open(storage).await?;
    repository.committed_snapshots().await
}

impl Repository {
    /// Lists exact committed snapshot IDs using this unlocked session.
    pub async fn committed_snapshots(&self) -> Result<Vec<SnapshotId>, SnapshotError> {
        check_storage(&self.storage)?;
        publication::snapshot_ids(&self.storage, self.id()).await
    }

    /// Lists retained snapshots and their manifest metadata in newest-first commit order.
    pub async fn snapshot_summaries(&self) -> Result<Vec<SnapshotSummary>, SnapshotError> {
        check_storage(&self.storage)?;
        publication::snapshot_summaries(&self.storage, self.id()).await
    }
}
