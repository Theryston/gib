use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;

use gib_core::{Repository, RestoreSnapshot, SnapshotDirectoryPage, SnapshotError, SnapshotId};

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
