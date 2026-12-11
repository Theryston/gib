mod index;
mod replay;

use std::collections::BTreeSet;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use super::format::{ChangedEntry, EntryKind, Manifest, RelativePath, TreeChange};
use super::{SnapshotError, SnapshotId, check_storage, publication, tree};
use crate::{Repository, RepositoryId, Storage};

use self::index::Index;
use self::replay::Cursor;

/// The kind of a restorable path in a snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PathEntryType {
    Directory,
    File,
    Symlink,
}

impl From<&EntryKind> for PathEntryType {
    fn from(kind: &EntryKind) -> Self {
        match kind {
            EntryKind::Directory => Self::Directory,
            EntryKind::File { .. } => Self::File,
            EntryKind::Symlink { .. } => Self::Symlink,
        }
    }
}

impl From<&ChangedEntry> for PathEntryType {
    fn from(kind: &ChangedEntry) -> Self {
        match kind {
            ChangedEntry::Directory { .. } => Self::Directory,
            ChangedEntry::File => Self::File,
            ChangedEntry::Symlink => Self::Symlink,
        }
    }
}

/// An exact selection for the snapshot restore operation.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct RestoreReference {
    pub snapshot_id: SnapshotId,
    pub path: PathBuf,
}

/// A period of consecutive snapshots containing the same restorable entry.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct PathRevision {
    pub first_snapshot: SnapshotId,
    pub last_snapshot: SnapshotId,
    pub entry_type: PathEntryType,
    pub restore: RestoreReference,
}

/// An immediate child of a directory in a snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct DirectoryEntry {
    pub path: PathBuf,
    pub entry_type: PathEntryType,
}

/// The ordered children of a directory in one committed snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct SnapshotDirectory {
    pub snapshot_id: SnapshotId,
    pub entries: Vec<DirectoryEntry>,
}

/// A page of immediate children of a directory in one committed snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct SnapshotDirectoryPage {
    pub snapshot_id: SnapshotId,
    pub entries: Vec<DirectoryEntry>,
    pub next: Option<PathBuf>,
}

/// Lists the immediate children of a directory in a committed snapshot.
///
/// An empty directory path selects the snapshot root.
pub async fn list_directory(
    storage: Storage,
    reference: &str,
    directory: impl AsRef<Path>,
) -> Result<SnapshotDirectory, SnapshotError> {
    check_storage(&storage)?;
    let repository = Repository::open(storage).await?;
    let page = directory_page(&repository, reference, directory.as_ref(), None, usize::MAX).await?;
    Ok(SnapshotDirectory {
        snapshot_id: page.snapshot_id,
        entries: page.entries,
    })
}

/// Reads a bounded page of children directly from the committed snapshot tree.
///
/// For subsequent pages, pass the returned snapshot ID and `next` as the
/// reference and `after` path respectively. An empty directory selects the root.
pub async fn list_directory_page(
    storage: Storage,
    reference: &str,
    directory: impl AsRef<Path>,
    after: Option<&Path>,
    limit: NonZeroUsize,
) -> Result<SnapshotDirectoryPage, SnapshotError> {
    check_storage(&storage)?;
    let repository = Repository::open(storage).await?;
    repository
        .list_directory_page(reference, directory, after, limit)
        .await
}

impl Repository {
    /// Reads a bounded directory page in this unlocked repository session.
    pub async fn list_directory_page(
        &self,
        reference: &str,
        directory: impl AsRef<Path>,
        after: Option<&Path>,
        limit: NonZeroUsize,
    ) -> Result<SnapshotDirectoryPage, SnapshotError> {
        directory_page(self, reference, directory.as_ref(), after, limit.get()).await
    }
}

async fn directory_page(
    repository: &Repository,
    reference: &str,
    directory: &Path,
    after: Option<&Path>,
    limit: usize,
) -> Result<SnapshotDirectoryPage, SnapshotError> {
    let storage = &repository.storage;
    check_storage(storage)?;
    let manifest = publication::find_snapshot(storage, repository.id(), reference).await?;
    snapshot_directory_page(storage, &manifest, directory, after, limit).await
}

pub(super) async fn snapshot_directory_page(
    storage: &Storage,
    snapshot: &Manifest,
    directory: &Path,
    after: Option<&Path>,
    limit: usize,
) -> Result<SnapshotDirectoryPage, SnapshotError> {
    let selected = directory_path(directory)?;
    let after = after
        .map(|path| {
            let (parent, name) = RelativePath::from_path(path)?.split_parent()?;
            if parent != selected {
                return Err(SnapshotError::InvalidRelativePath(path.to_owned()));
            }
            Ok(name)
        })
        .transpose()?;
    let mut entries = tree::directory_entries(
        storage,
        snapshot.tree,
        &selected,
        after.as_ref(),
        limit.saturating_add(1),
    )
    .await?
    .into_iter()
    .map(|entry| {
        Ok(DirectoryEntry {
            path: entry.path.to_path()?,
            entry_type: (&entry.kind).into(),
        })
    })
    .collect::<Result<Vec<_>, SnapshotError>>()?;
    let next = if entries.len() > limit {
        entries.pop();
        entries.last().map(|entry| entry.path.clone())
    } else {
        None
    };
    Ok(SnapshotDirectoryPage {
        snapshot_id: snapshot.id,
        entries,
        next,
    })
}

/// Coverage of a local historical query relative to the observed repository head.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct CatalogCoverage {
    pub indexed_generation: u64,
    pub committed_generation: u64,
}

impl CatalogCoverage {
    /// True when one or more committed generations are still being indexed.
    pub fn is_partial(self) -> bool {
        self.indexed_generation < self.committed_generation
    }
}

/// A page of history as of the indexed and committed generations in `coverage`.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct CatalogPage<T, C> {
    pub entries: Vec<T>,
    pub next: Option<C>,
    pub coverage: CatalogCoverage,
}

/// A disposable local projection of committed path changes.
///
/// Opening a catalog observes the committed head without indexing past its last
/// completed generation. Call `catch_up` to advance coverage. Queries use the
/// indexed generation and retained inventory from the most recent open or
/// refresh. Restore independently verifies that its snapshot is still retained.
pub struct HistoricalCatalog {
    storage: Storage,
    repository: RepositoryId,
    index: Index,
    coverage: CatalogCoverage,
    removed: BTreeSet<SnapshotId>,
    snapshots: Vec<SnapshotId>,
    active_replay: Option<ReplaySource>,
}

struct ReplaySource {
    generation: u64,
    snapshot: SnapshotId,
    change: TreeChange,
}

impl std::fmt::Debug for HistoricalCatalog {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HistoricalCatalog")
            .field("repository", &self.repository)
            .field("coverage", &self.coverage)
            .finish_non_exhaustive()
    }
}

impl HistoricalCatalog {
    /// Opens a persistent projection in the given local cache directory.
    ///
    /// Repository access is read-only. An absent or invalid index begins with
    /// zero coverage and can be caught up from the committed metadata.
    pub async fn open(
        storage: Storage,
        directory: impl AsRef<Path>,
    ) -> Result<Self, SnapshotError> {
        check_storage(&storage)?;
        let repository = Repository::open(storage).await?;
        Self::open_with_repository(repository, directory).await
    }

    /// Opens a local persistent projection for an unlocked clear repository.
    pub async fn open_with_repository(
        repository: Repository,
        directory: impl AsRef<Path>,
    ) -> Result<Self, SnapshotError> {
        check_storage(&repository.storage)?;
        if repository.is_encrypted() {
            return Err(SnapshotError::Catalog(
                "Encrypted repositories require an in-memory historical catalog".into(),
            ));
        }
        let id = repository.id();
        let index = Index::open(directory.as_ref(), id)?;
        Self::new(repository.storage, id, index).await
    }

    /// Opens a transient projection without persisting paths or replay state.
    pub async fn transient(storage: Storage) -> Result<Self, SnapshotError> {
        check_storage(&storage)?;
        let repository = Repository::open(storage).await?;
        Self::transient_with_repository(repository).await
    }

    /// Opens a transient projection in an unlocked repository session.
    pub async fn transient_with_repository(repository: Repository) -> Result<Self, SnapshotError> {
        check_storage(&repository.storage)?;
        let id = repository.id();
        Self::new(repository.storage, id, Index::transient()?).await
    }

    async fn new(
        storage: Storage,
        repository: RepositoryId,
        index: Index,
    ) -> Result<Self, SnapshotError> {
        let mut catalog = Self {
            storage,
            repository,
            index,
            coverage: CatalogCoverage::default(),
            removed: BTreeSet::new(),
            snapshots: Vec::new(),
            active_replay: None,
        };
        catalog.refresh().await?;
        Ok(catalog)
    }

    /// Rebuilds a transient projection from committed metadata without reading file contents.
    pub async fn rebuild(storage: Storage) -> Result<Self, SnapshotError> {
        check_storage(&storage)?;
        let repository = Repository::open(storage).await?;
        Self::rebuild_with_repository(repository).await
    }

    /// Rebuilds a transient projection in an unlocked repository session.
    pub async fn rebuild_with_repository(repository: Repository) -> Result<Self, SnapshotError> {
        let mut catalog = Self::transient_with_repository(repository).await?;
        while catalog
            .catch_up(NonZeroUsize::new(128).unwrap())
            .await?
            .is_partial()
        {}
        Ok(catalog)
    }

    /// The local indexed generation and the committed generation last observed.
    pub fn coverage(&self) -> CatalogCoverage {
        self.coverage
    }

    /// Observes newer commits and retention without indexing additional paths.
    pub async fn refresh(&mut self) -> Result<CatalogCoverage, SnapshotError> {
        let head = publication::current_generation(&self.storage, self.repository).await?;
        let committed = head.as_ref().map_or(0, |head| head.sequence);
        let removed = head.map(|head| head.removed_snapshots).unwrap_or_default();
        let indexed = self.index.state()?.indexed.min(committed);
        let inventory_changed = removed != self.removed;
        if inventory_changed {
            self.index.retain(&removed)?;
        }
        let rebuild_timeline = inventory_changed || indexed < self.coverage.indexed_generation;
        let after = if rebuild_timeline {
            0
        } else {
            self.coverage.indexed_generation
        };
        let appended = self.index.snapshots(after, indexed)?;
        if rebuild_timeline {
            self.snapshots.clear();
        }
        self.snapshots.extend(appended);
        self.removed = removed;
        self.coverage = CatalogCoverage {
            indexed_generation: indexed,
            committed_generation: committed,
        };
        Ok(self.coverage)
    }

    /// Applies at most `batches` bounded local transactions.
    ///
    /// A batch may stop in the middle of a generation. Reopening resumes from
    /// the last saved cursor. Queries continue serving the previous indexed
    /// generation until every path in the new generation is ready.
    pub async fn catch_up(
        &mut self,
        batches: NonZeroUsize,
    ) -> Result<CatalogCoverage, SnapshotError> {
        self.refresh().await?;
        let committed = self.coverage.committed_generation;
        for _ in 0..batches.get() {
            let state = self.index.state()?;
            if state.indexed >= committed {
                break;
            }
            let sequence = state.indexed + 1;
            if self
                .active_replay
                .as_ref()
                .is_none_or(|source| source.generation != sequence)
            {
                let generation =
                    publication::load_generation(&self.storage, self.repository, sequence).await?;
                let snapshot = publication::load_snapshot(&self.storage, &generation).await?;
                let previous = if state.indexed == 0 {
                    None
                } else {
                    let previous =
                        publication::load_generation(&self.storage, self.repository, state.indexed)
                            .await?;
                    Some(publication::load_snapshot(&self.storage, &previous).await?)
                };
                let change =
                    replay::committed_change(&self.storage, previous.as_ref(), &snapshot).await?;
                self.active_replay = Some(ReplaySource {
                    generation: sequence,
                    snapshot: snapshot.id,
                    change,
                });
            }
            let source = self
                .active_replay
                .as_ref()
                .expect("loaded the replay source");
            let mut cursor = state.cursor()?;
            let discard_pending = !cursor.matches(&source.change);
            if discard_pending {
                cursor = Cursor::default();
            }
            let (mutations, complete) = cursor.batch(&self.storage, &source.change).await?;
            if self.index.apply(
                &state,
                source.snapshot,
                mutations,
                (!complete).then_some(&cursor),
                discard_pending,
            )? && complete
            {
                self.active_replay = None;
            }
        }
        let indexed = self.index.state()?.indexed.min(committed);
        self.snapshots.extend(
            self.index
                .snapshots(self.coverage.indexed_generation, indexed)?,
        );
        self.coverage.indexed_generation = indexed;
        Ok(self.coverage)
    }

    /// The retained snapshot timeline through the indexed generation, in publication order.
    pub fn snapshots(&self) -> &[SnapshotId] {
        &self.snapshots
    }

    /// Returns the restorable revisions of an exact relative path, oldest first.
    pub fn revisions(&self, path: impl AsRef<Path>) -> Result<Vec<PathRevision>, SnapshotError> {
        let path = RelativePath::from_path(path.as_ref())?;
        Ok(self
            .index
            .revisions(&path, 0, self.coverage.indexed_generation, i64::MAX)?
            .into_iter()
            .map(|(_, revision)| revision)
            .collect())
    }

    /// Returns one page of restorable revisions for an exact relative path.
    /// Pass a previous page's `next` to continue from its last revision.
    pub fn revisions_page(
        &self,
        path: impl AsRef<Path>,
        after: Option<u64>,
        limit: NonZeroUsize,
    ) -> Result<CatalogPage<PathRevision, u64>, SnapshotError> {
        let path = RelativePath::from_path(path.as_ref())?;
        let mut entries = self.index.revisions(
            &path,
            after.unwrap_or(0),
            self.coverage.indexed_generation,
            query_limit(limit),
        )?;
        let next = if entries.len() > limit.get() {
            entries.pop();
            entries.last().map(|(sequence, _)| *sequence)
        } else {
            None
        };
        Ok(CatalogPage {
            entries: entries.into_iter().map(|(_, revision)| revision).collect(),
            next,
            coverage: self.coverage,
        })
    }

    /// Returns a page of paths with a restorable revision below a subtree.
    /// Use an empty subtree to browse all historical paths, including deleted paths.
    pub fn paths_page(
        &self,
        subtree: impl AsRef<Path>,
        after: Option<&Path>,
        limit: NonZeroUsize,
    ) -> Result<CatalogPage<PathBuf, PathBuf>, SnapshotError> {
        let prefix = directory_path(subtree.as_ref())?;
        let after = after.map(RelativePath::from_path).transpose()?;
        if let Some(after) = &after
            && !after.starts_with(&prefix)
        {
            return Err(SnapshotError::InvalidRelativePath(after.to_path()?));
        }
        let mut entries = self.index.paths(
            &prefix,
            after.as_ref(),
            self.coverage.indexed_generation,
            query_limit(limit),
        )?;
        let next = if entries.len() > limit.get() {
            entries.pop();
            entries.last().cloned()
        } else {
            None
        };
        Ok(CatalogPage {
            entries,
            next,
            coverage: self.coverage,
        })
    }
}

fn query_limit(limit: NonZeroUsize) -> i64 {
    i64::try_from(limit.get().saturating_add(1)).unwrap_or(i64::MAX)
}

fn directory_path(path: &Path) -> Result<RelativePath, SnapshotError> {
    if path.as_os_str().is_empty() {
        Ok(RelativePath::default())
    } else {
        RelativePath::from_path(path)
    }
}
