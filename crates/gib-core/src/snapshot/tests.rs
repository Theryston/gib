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

#[cfg(unix)]
#[tokio::test]
async fn a_warm_scan_publishes_without_writing_data_packs_or_the_same_tree() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Writes {
        packs: AtomicUsize,
        trees: AtomicUsize,
    }

    struct ObserveWrites(Storage, Arc<Writes>);

    #[async_trait]
    impl StorageBackend for ObserveWrites {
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
            if key.starts_with("tree-") {
                self.1.trees.fetch_add(1, Ordering::Relaxed);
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
            if key.starts_with("pack-") {
                self.1.packs.fetch_add(1, Ordering::Relaxed);
            }
            self.0
                .backend
                .create_file_if_absent(key, file, length, checksum)
                .await
        }
    }

    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let repository = fixture.path().join("repository");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("report"), b"immutable contents").unwrap();
    let counts = Arc::new(Writes::default());
    let local = Storage::local(repository).unwrap();
    let storage = Storage::new(ObserveWrites(local.clone(), Arc::clone(&counts)));
    let request = || {
        BackupRequest::new(storage.clone(), &source)
            .with_source_cache_directory(fixture.path().join("scan-cache"))
    };

    let first = backup(request()).await.unwrap();
    let warm = backup(request()).await.unwrap();
    let forced = backup(request().without_cache()).await.unwrap();
    assert_ne!(first.snapshot_id, warm.snapshot_id);
    assert_ne!(warm.snapshot_id, forced.snapshot_id);
    assert_eq!(warm.source_bytes_read, 0);
    assert_eq!(forced.source_bytes_read, 18);
    assert_eq!(counts.packs.load(Ordering::Relaxed), 1);
    assert_eq!(counts.trees.load(Ordering::Relaxed), 1);
    let target = fixture.path().join("restore");
    let restored = restore(RestoreRequest::new(
        local,
        warm.snapshot_id.to_string(),
        &target,
    ))
    .await
    .unwrap();
    assert_eq!(restored.snapshot_id, warm.snapshot_id);
    assert_eq!(
        fs::read(target.join("report")).unwrap(),
        b"immutable contents"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_persistently_unstable_source_does_not_publish() {
    // procfs presents a generated regular file with reported size zero and nonempty bytes.
    let generated = Path::new("/proc/self/status");
    assert_eq!(fs::metadata(generated).unwrap().len(), 0);
    assert!(!fs::read(generated).unwrap().is_empty());
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let repository = fixture.path().join("repository");
    let cache = fixture.path().join("cache");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("report"), b"committed before failure").unwrap();
    let storage = Storage::local(repository).unwrap();
    let original =
        backup(BackupRequest::new(storage.clone(), source).with_source_cache_directory(&cache))
            .await
            .unwrap();
    let source = generated.parent().unwrap();
    let exclusions: Vec<_> = fs::read_dir(source)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name != "status")
        .map(|name| {
            name.to_str()
                .unwrap()
                .parse::<crate::BackupExclusion>()
                .unwrap()
        })
        .collect();

    let error = backup(
        BackupRequest::new(storage.clone(), source)
            .with_exclusions(exclusions)
            .with_source_cache_directory(&cache),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, SnapshotError::Io { path, source } if path.ends_with("status") && source.to_string().contains("Source changed"))
    );
    let target = fixture.path().join("target");
    let restored = restore(RestoreRequest::new(storage, "latest", &target))
        .await
        .unwrap();
    assert_eq!(restored.snapshot_id, original.snapshot_id);
    assert_eq!(
        fs::read(target.join("report")).unwrap(),
        b"committed before failure"
    );
}
