use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::format::{
    self, ChangeRecord, ChangedEntry, EntryKind, Manifest, RelativePath, TreeChange,
};
use super::{SnapshotError, SnapshotId, check_storage, publication, tree};
use crate::{Repository, Storage};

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

/// Lists the immediate children of a directory in a committed snapshot.
///
/// An empty directory path selects the snapshot root.
pub async fn list_directory(
    storage: Storage,
    reference: &str,
    directory: impl AsRef<Path>,
) -> Result<SnapshotDirectory, SnapshotError> {
    let directory = directory.as_ref();
    let selected = if directory.as_os_str().is_empty() {
        RelativePath::default()
    } else {
        RelativePath::from_path(directory)?
    };
    check_storage(&storage)?;
    let repository = Repository::open(storage.clone()).await?;
    let manifest = publication::find_snapshot(&storage, repository.id(), reference).await?;
    let entries = tree::directory_entries(&storage, manifest.tree, &selected)
        .await?
        .into_iter()
        .map(|entry| {
            Ok(DirectoryEntry {
                path: entry.path.to_path()?,
                entry_type: (&entry.kind).into(),
            })
        })
        .collect::<Result<Vec<_>, SnapshotError>>()?;
    Ok(SnapshotDirectory {
        snapshot_id: manifest.id,
        entries,
    })
}

/// A read-only projection of the history through one committed repository generation.
#[derive(Debug, Default)]
pub struct HistoricalCatalog {
    snapshots: Vec<SnapshotId>,
    periods: BTreeMap<RelativePath, Vec<Period>>,
}

#[derive(Debug)]
struct Period {
    start: usize,
    end: Option<usize>,
    entry_type: PathEntryType,
}

impl HistoricalCatalog {
    /// Rebuilds history from committed repository metadata without reading file contents.
    pub async fn rebuild(storage: Storage) -> Result<Self, SnapshotError> {
        check_storage(&storage)?;
        let repository = Repository::open(storage.clone()).await?;
        let repository_id = repository.id();
        let mut catalog = Self::default();
        let Some(latest) = publication::current_generation(&storage, repository_id).await? else {
            return Ok(catalog);
        };
        let mut previous = None;
        for sequence in 1..=latest.sequence {
            let generation =
                publication::load_generation(&storage, repository_id, sequence).await?;
            let snapshot = publication::load_snapshot(&storage, &generation).await?;
            catalog
                .replay(&storage, previous.as_ref(), &snapshot)
                .await?;
            catalog.snapshots.push(snapshot.id);
            previous = Some(snapshot);
        }
        Ok(catalog)
    }

    /// The committed snapshot timeline, ordered by publication.
    pub fn snapshots(&self) -> &[SnapshotId] {
        &self.snapshots
    }

    /// Returns the restorable revisions of an exact relative path, oldest first.
    pub fn revisions(&self, path: impl AsRef<Path>) -> Result<Vec<PathRevision>, SnapshotError> {
        let path = RelativePath::from_path(path.as_ref())?;
        let Some(periods) = self.periods.get(&path) else {
            return Ok(Vec::new());
        };
        let path = path.to_path()?;
        Ok(periods
            .iter()
            .map(|period| {
                let last = period.end.unwrap_or(self.snapshots.len()) - 1;
                PathRevision {
                    first_snapshot: self.snapshots[period.start],
                    last_snapshot: self.snapshots[last],
                    entry_type: period.entry_type,
                    restore: RestoreReference {
                        snapshot_id: self.snapshots[last],
                        path: path.clone(),
                    },
                }
            })
            .collect())
    }

    async fn replay(
        &mut self,
        storage: &Storage,
        previous: Option<&Manifest>,
        snapshot: &Manifest,
    ) -> Result<(), SnapshotError> {
        let record: ChangeRecord =
            format::load_object(storage, format::CHANGES, snapshot.changes).await?;
        let invalid = || {
            SnapshotError::Integrity(format!(
                "path changes do not match snapshot {}",
                snapshot.id
            ))
        };
        if record.snapshot != snapshot.id || record.predecessor != previous.map(|item| item.id) {
            return Err(invalid());
        }
        match record.change {
            TreeChange::Initial { tree } if previous.is_none() && tree == snapshot.tree => {
                tree::visit(storage, tree, RelativePath::default(), |entry| {
                    self.add(entry.path, (&entry.kind).into())
                })
                .await?;
            }
            TreeChange::Unchanged if previous.is_some_and(|item| item.tree == snapshot.tree) => {}
            TreeChange::Delta {
                before,
                after,
                paths,
            } if previous.is_some_and(|item| item.tree == before) && after == snapshot.tree => {
                for change in paths {
                    if let Some(before) = change.before {
                        self.remove(&change.path)?;
                        if let Some(tree) = before.children() {
                            tree::visit(storage, tree, change.path.clone(), |entry| {
                                self.remove(&entry.path)
                            })
                            .await?;
                        }
                    }
                    if let Some(after) = change.after {
                        if let Some(tree) = after.children() {
                            tree::visit(storage, tree, change.path.clone(), |entry| {
                                self.add(entry.path, (&entry.kind).into())
                            })
                            .await?;
                        }
                        self.add(change.path, (&after).into())?;
                    }
                }
            }
            TreeChange::Compare { before, after }
                if previous.is_some_and(|item| item.tree == before) && after == snapshot.tree =>
            {
                let before = tree::load(storage, before).await?;
                let after = tree::load(storage, after).await?;
                let mut previous: BTreeMap<_, _> = before
                    .entries
                    .into_iter()
                    .map(|entry| (entry.path, (entry.kind, entry.metadata)))
                    .collect();
                for entry in after.entries {
                    if let Some((kind, metadata)) = previous.remove(&entry.path) {
                        if entry.metadata == metadata && entry.kind.same_revision(&kind) {
                            continue;
                        }
                        self.remove(&entry.path)?;
                    }
                    self.add(entry.path, (&entry.kind).into())?;
                }
                for path in previous.into_keys() {
                    self.remove(&path)?;
                }
            }
            _ => return Err(invalid()),
        }
        Ok(())
    }

    fn add(&mut self, path: RelativePath, entry_type: PathEntryType) -> Result<(), SnapshotError> {
        let periods = self.periods.entry(path).or_default();
        if periods.last().is_some_and(|period| period.end.is_none()) {
            return Err(SnapshotError::Integrity(
                "path change adds an active revision".to_owned(),
            ));
        }
        periods.push(Period {
            start: self.snapshots.len(),
            end: None,
            entry_type,
        });
        Ok(())
    }

    fn remove(&mut self, path: &RelativePath) -> Result<(), SnapshotError> {
        let period = self
            .periods
            .get_mut(path)
            .and_then(|periods| periods.last_mut())
            .filter(|period| period.end.is_none())
            .ok_or_else(|| {
                SnapshotError::Integrity("path change has no prior revision".to_owned())
            })?;
        period.end = Some(self.snapshots.len());
        Ok(())
    }
}
