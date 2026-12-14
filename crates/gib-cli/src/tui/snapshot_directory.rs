use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gib_core::{
    DirectoryEntry, PathEntryType, Repository, RestoreSnapshot, SnapshotDirectoryPage,
    SnapshotError, SnapshotId,
};

use super::components::Select;
use crate::terminal::display_path;

#[derive(Clone)]
pub(super) struct DirectoryListing {
    pub(super) path: PathBuf,
    pub(super) entries: Vec<DirectoryEntry>,
    pub(super) next: Option<PathBuf>,
    pub(super) selection: Select,
}

impl DirectoryListing {
    pub(super) fn new(path: PathBuf, page: SnapshotDirectoryPage) -> Self {
        let mut listing = Self {
            path,
            entries: page.entries,
            next: page.next,
            selection: Select::default(),
        };
        if listing.len() > 0 {
            listing.selection.select(Some(0));
        }
        listing
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len() + usize::from(self.next.is_some())
    }

    pub(super) fn append(&mut self, page: SnapshotDirectoryPage) {
        self.entries.extend(page.entries);
        self.next = page.next;
    }
}

pub(super) fn entry_label(entry: &DirectoryEntry, with_path: bool) -> String {
    let name = if with_path {
        &entry.path
    } else {
        entry.path.file_name().map(Path::new).unwrap_or(&entry.path)
    };
    let suffix = match entry.entry_type {
        PathEntryType::Directory => "/",
        PathEntryType::Symlink => " (link)",
        _ => "",
    };
    format!("{}{suffix}", display_path(name))
}

pub(super) const PAGE_SIZE: NonZeroUsize = NonZeroUsize::new(64).expect("a nonempty page");

#[derive(Clone, Default)]
pub(super) struct DirectoryPageRequest {
    pub(super) path: PathBuf,
    pub(super) after: Option<PathBuf>,
}

impl DirectoryPageRequest {
    pub(super) async fn fetch(
        &self,
        snapshot: &RestoreSnapshot,
    ) -> Result<SnapshotDirectoryPage, SnapshotError> {
        snapshot
            .directory_page(&self.path, self.after.as_deref(), PAGE_SIZE)
            .await
    }

    pub(super) async fn open_and_fetch(
        &self,
        repository: Repository,
        id: SnapshotId,
        snapshot: Option<Arc<RestoreSnapshot>>,
    ) -> Result<(Arc<RestoreSnapshot>, SnapshotDirectoryPage), SnapshotError> {
        let snapshot = match snapshot {
            Some(snapshot) => snapshot,
            None => {
                Arc::new(RestoreSnapshot::open_with_repository(repository, &id.to_string()).await?)
            }
        };
        let page = self.fetch(&snapshot).await?;
        Ok((snapshot, page))
    }
}
