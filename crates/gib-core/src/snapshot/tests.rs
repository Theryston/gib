use std::fs;
use std::io;
use std::path::Path;

use async_trait::async_trait;

use super::{BackupRequest, RestoreRequest, SnapshotError, backup, restore};
use crate::Storage;
use crate::storage::{CreateOutcome, StorageBackend};

struct RejectPathChanges(Storage);

#[async_trait]
impl StorageBackend for RejectPathChanges {
    fn location(&self) -> &str {
        self.0.location()
    }

    fn local_root(&self) -> Option<&Path> {
        self.0.backend.local_root()
    }

    fn supports_snapshot_publication(&self) -> bool {
        true
    }

    async fn verify_snapshot_publication(&self) -> io::Result<()> {
        self.0.backend.verify_snapshot_publication().await
    }

    async fn read_prefix(&self, key: &str, limit: usize) -> io::Result<Option<Vec<u8>>> {
        self.0.backend.read_prefix(key, limit).await
    }

    async fn create_if_absent(&self, key: &str, bytes: &[u8]) -> io::Result<CreateOutcome> {
        if key.starts_with("changes-") {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Injected path change write failure",
            ));
        }
        self.0.backend.create_if_absent(key, bytes).await
    }
    async fn create_file_if_absent(
        &self,
        key: &str,
        file: &fs::File,
        length: u64,
        checksum: &str,
    ) -> io::Result<CreateOutcome> {
        self.0
            .backend
            .create_file_if_absent(key, file, length, checksum)
            .await
    }
}

#[tokio::test]
async fn a_required_write_failure_keeps_the_previous_snapshot_committed() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let repository = fixture.path().join("repository");
    let target = fixture.path().join("target");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("report"), b"committed").unwrap();
    let storage = Storage::local(&repository).unwrap();

    let original = backup(BackupRequest::new(storage.clone(), &source))
        .await
        .unwrap();
    fs::write(source.join("report"), b"interrupted").unwrap();
    let fault = Storage::new(RejectPathChanges(storage));
    let failure = backup(BackupRequest::new(fault, &source))
        .await
        .unwrap_err();
    assert!(
        matches!(failure, SnapshotError::Io { source, .. } if source.kind() == io::ErrorKind::PermissionDenied)
    );

    let reopened = Storage::local(repository).unwrap();
    let outcome = restore(RestoreRequest::new(reopened, "latest", &target))
        .await
        .unwrap();
    assert_eq!(outcome.snapshot_id, original.snapshot_id);
    assert_eq!(outcome.repository_id, original.repository_id);
    assert_eq!(fs::read(target.join("report")).unwrap(), b"committed");
}
