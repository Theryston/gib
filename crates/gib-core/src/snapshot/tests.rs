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
    async fn create_pack_if_absent(
        &self,
        key: &str,
        body: Vec<bytes::Bytes>,
        length: u64,
        checksum: &str,
    ) -> io::Result<CreateOutcome> {
        self.0
            .backend
            .create_pack_if_absent(key, body, length, checksum)
            .await
    }
}

#[cfg(unix)]
#[tokio::test]
async fn backup_cannot_follow_a_retargeted_local_storage_alias_into_the_source() {
    use std::os::unix::fs::symlink;

    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let outside = fixture.path().join("outside");
    let alias = fixture.path().join("alias");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&outside).unwrap();
    symlink(&outside, &alias).unwrap();
    fs::write(source.join("report"), b"ordinary source file").unwrap();
    let storage = Storage::local(alias.join("repository")).unwrap();
    let mut switched = false;

    let backup = super::backup_with_progress(BackupRequest::new(storage, &source), |_| {
        if !switched {
            fs::remove_file(&alias).unwrap();
            symlink(&source, &alias).unwrap();
            switched = true;
        }
    })
    .await;
    assert!(switched);
    assert!(!source.join("repository").exists());
    if backup.is_ok() {
        assert!(outside.join("repository/.gib-repository").is_file());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn backup_refuses_a_replaced_physical_local_repository_ancestor() {
    use std::os::unix::fs::symlink;

    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let outside = fixture.path().join("outside");
    let moved = fixture.path().join("moved");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(source.join("report"), b"ordinary source file").unwrap();
    let storage = Storage::local(outside.join("repository")).unwrap();
    let mut switched = false;

    let backup = super::backup_with_progress(BackupRequest::new(storage, &source), |_| {
        if !switched {
            fs::rename(&outside, &moved).unwrap();
            symlink(&source, &outside).unwrap();
            switched = true;
        }
    })
    .await;
    assert!(switched);
    assert!(backup.is_err(), "{backup:?}");
    assert!(!source.join("repository").exists());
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
            if key.starts_with("pack-") {
                self.1.packs.fetch_add(1, Ordering::Relaxed);
            }
            self.0.backend.create_if_absent(key, bytes).await
        }
        async fn create_pack_if_absent(
            &self,
            key: &str,
            body: Vec<bytes::Bytes>,
            length: u64,
            checksum: &str,
        ) -> io::Result<CreateOutcome> {
            if key.starts_with("pack-") {
                self.1.packs.fetch_add(1, Ordering::Relaxed);
            }
            self.0
                .backend
                .create_pack_if_absent(key, body, length, checksum)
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
    // Keep the fingerprint block and its checksum valid, but substitute a
    // different inventory in the local cache. Only the committed digest counts.
    let cache_file = fs::read_dir(fixture.path().join("scan-cache"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut cache = fs::read(&cache_file).unwrap();
    let name = cache
        .windows(6)
        .rposition(|bytes| bytes == b"report")
        .unwrap();
    cache[name..name + 6].copy_from_slice(b"forged");
    fs::write(cache_file, cache).unwrap();
    let repaired = backup(request()).await.unwrap();
    assert_eq!(repaired.source_bytes_read, 18);
    assert_eq!(backup(request()).await.unwrap().source_bytes_read, 0);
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

#[tokio::test]
async fn oversized_inventory_reuses_fingerprints_only_for_its_committed_tree() {
    struct InventoryLimit(usize);
    impl Drop for InventoryLimit {
        fn drop(&mut self) {
            super::publication::SOURCE_INVENTORY_LIMIT.with(|limit| limit.set(self.0));
        }
    }
    let _limit =
        InventoryLimit(super::publication::SOURCE_INVENTORY_LIMIT.with(|limit| limit.replace(1)));

    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let other_source = fixture.path().join("another-source");
    let cache = fixture.path().join("source-cache");
    let storage = Storage::local(fixture.path().join("repository")).unwrap();
    for (root, content) in [(&source, b"first"), (&other_source, b"other")] {
        fs::create_dir_all(root.join("a")).unwrap();
        fs::write(root.join("a").join("child"), content).unwrap();
        fs::write(root.join("b"), b"keep").unwrap();
    }
    let request =
        |root: &Path| BackupRequest::new(storage.clone(), root).with_source_cache_directory(&cache);
    assert_eq!(backup(request(&source)).await.unwrap().source_bytes_read, 9);
    let fingerprint_file = fs::read_dir(&cache)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let fingerprints = fs::read(&fingerprint_file).unwrap();
    let state_length = u32::from_le_bytes(fingerprints[32..36].try_into().unwrap()) as usize;
    assert_eq!(fingerprints.len(), 36 + state_length);
    assert_eq!(backup(request(&source)).await.unwrap().source_bytes_read, 0);
    assert_eq!(
        backup(request(&source).without_cache())
            .await
            .unwrap()
            .source_bytes_read,
        9
    );
    assert_eq!(fs::read(&fingerprint_file).unwrap(), fingerprints);

    fs::write(&fingerprint_file, b"corrupt cache").unwrap();
    assert_eq!(backup(request(&source)).await.unwrap().source_bytes_read, 9);
    assert_eq!(backup(request(&source)).await.unwrap().source_bytes_read, 0);

    // The same source's old fingerprints are ineligible for a newer tree.
    fs::write(source.join("a").join("child"), b"edited").unwrap();
    assert_eq!(backup(request(&source)).await.unwrap().source_bytes_read, 6);
    fs::write(&fingerprint_file, &fingerprints).unwrap();
    assert_eq!(
        backup(request(&source)).await.unwrap().source_bytes_read,
        10
    );

    assert_eq!(
        backup(request(&other_source))
            .await
            .unwrap()
            .source_bytes_read,
        9
    );
    let other_cache = fs::read_dir(&cache)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path != &fingerprint_file)
        .unwrap();
    fs::write(other_cache, &fingerprints).unwrap();
    assert_eq!(
        backup(request(&other_source))
            .await
            .unwrap()
            .source_bytes_read,
        9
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

mod pipeline {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
    use std::time::Duration;

    use super::*;
    use crate::BackupTuning;

    #[derive(Default)]
    struct Traffic {
        largest_pack: AtomicU64,
        packs: AtomicUsize,
        partition_reads: AtomicUsize,
        partition_writes: AtomicUsize,
    }

    struct MeasuredStorage {
        local: Storage,
        traffic: Arc<Traffic>,
        delay: Duration,
        metadata_failure: Option<Arc<MetadataFailure>>,
    }

    #[derive(Default)]
    struct MetadataFailure {
        prefix: &'static str,
        started: AtomicUsize,
        completed: AtomicUsize,
        released: AtomicBool,
    }

    #[async_trait]
    impl StorageBackend for MeasuredStorage {
        fn location(&self) -> &str {
            self.local.location()
        }

        fn local_root(&self) -> Option<&Path> {
            self.local.backend.local_root()
        }

        fn supports_snapshot_publication(&self) -> bool {
            true
        }

        async fn verify_snapshot_publication(&self) -> io::Result<()> {
            self.local.backend.verify_snapshot_publication().await
        }

        async fn try_lock_operation(
            &self,
            id: &str,
            encryption: Option<&crate::encryption::Encryption>,
        ) -> io::Result<crate::storage::OperationLock> {
            self.local.backend.try_lock_operation(id, encryption).await
        }

        async fn read_prefix(&self, key: &str, limit: usize) -> io::Result<Option<Vec<u8>>> {
            if key.starts_with("locator-partition-") {
                self.traffic.partition_reads.fetch_add(1, Relaxed);
            }
            self.local.backend.read_prefix(key, limit).await
        }

        async fn create_if_absent(&self, key: &str, bytes: &[u8]) -> io::Result<CreateOutcome> {
            if key.starts_with("pack-") {
                self.traffic.packs.fetch_add(1, Relaxed);
                self.traffic
                    .largest_pack
                    .fetch_max(bytes.len() as u64, Relaxed);
            }
            if key.starts_with("locator-partition-") {
                self.traffic.partition_writes.fetch_add(1, Relaxed);
            }
            if let Some(fault) = &self.metadata_failure
                && key.starts_with(fault.prefix)
            {
                if fault.started.fetch_add(1, Relaxed) == 0 {
                    // Let the current-thread runtime enter the other scheduled writes.
                    for _ in 0..16 {
                        tokio::task::yield_now().await;
                    }
                    fault.released.store(true, Relaxed);
                    fault.completed.fetch_add(1, Relaxed);
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "metadata write failed",
                    ));
                }
                while !fault.released.load(Relaxed) {
                    tokio::task::yield_now().await;
                }
                let result = self.local.backend.create_if_absent(key, bytes).await;
                fault.completed.fetch_add(1, Relaxed);
                return result;
            }
            self.local.backend.create_if_absent(key, bytes).await
        }

        async fn create_pack_if_absent(
            &self,
            key: &str,
            body: Vec<bytes::Bytes>,
            length: u64,
            checksum: &str,
        ) -> io::Result<CreateOutcome> {
            if key.starts_with("pack-") {
                self.traffic.packs.fetch_add(1, Relaxed);
                self.traffic.largest_pack.fetch_max(length, Relaxed);
                let delay = self.delay;
                tokio::task::spawn_blocking(move || std::thread::sleep(delay))
                    .await
                    .map_err(io::Error::other)?;
            }
            self.local
                .backend
                .create_pack_if_absent(key, body, length, checksum)
                .await
        }
        async fn create_batch_if_absent(
            &self,
            objects: &[(String, Vec<bytes::Bytes>)],
        ) -> io::Result<Option<Vec<CreateOutcome>>> {
            if let Some(fault) = &self.metadata_failure
                && fault.prefix == "pack-"
                && let Some((key, body)) = objects.first()
                && key.starts_with(fault.prefix)
                && !fault.released.swap(true, Relaxed)
            {
                fault.started.store(objects.len(), Relaxed);
                let length = body.iter().map(|part| part.len() as u64).sum();
                self.create_pack_if_absent(key, body.clone(), length, &key[5..])
                    .await?;
                fault.completed.store(1, Relaxed);
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "pack batch failed",
                ));
            }
            Ok(None)
        }
    }

    #[tokio::test]
    async fn waits_for_started_metadata_writes_when_a_required_write_fails() {
        for prefix in ["tree-", "locator-partition-"] {
            let fixture = tempfile::tempdir().unwrap();
            let source = fixture.path().join("source");
            fs::create_dir(&source).unwrap();
            fs::write(source.join("report"), b"committed").unwrap();
            let local = Storage::local(fixture.path().join("repository")).unwrap();
            let original = backup(BackupRequest::new(local.clone(), &source).without_cache())
                .await
                .unwrap();

            // Cross the compact locator threshold to exercise partial partition writes.
            for index in 0..=super::super::locator::INLINE_RECORDS as u32 {
                fs::write(source.join(format!("file-{index:03}")), index.to_le_bytes()).unwrap();
            }
            let failure = Arc::new(MetadataFailure {
                prefix,
                ..MetadataFailure::default()
            });
            let storage = Storage::new(MeasuredStorage {
                local: local.clone(),
                traffic: Arc::default(),
                delay: Duration::ZERO,
                metadata_failure: Some(failure.clone()),
            });
            let error = backup(BackupRequest::new(storage, &source).without_cache())
                .await
                .unwrap_err();
            assert!(
                matches!(error, SnapshotError::Io { source, .. } if source.kind() == io::ErrorKind::PermissionDenied)
            );
            let started = failure.started.load(Relaxed);
            assert!(
                (2..=8).contains(&started),
                "{prefix}: {started} writes started"
            );
            assert_eq!(failure.completed.load(Relaxed), started, "{prefix}");

            let target = fixture.path().join("target");
            let restored = restore(RestoreRequest::new(local, "latest", &target))
                .await
                .unwrap();
            assert_eq!(restored.snapshot_id, original.snapshot_id);
            assert_eq!(fs::read(target.join("report")).unwrap(), b"committed");
        }
    }

    fn content(length: usize) -> Vec<u8> {
        let mut seed = 0x3fu64;
        (0..length)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mixed_pack_batch_failure_leaves_no_generation_and_can_resume() {
        use crate::{ContinueBackupRequest, backup_with_progress, continue_backup};

        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("source");
        let repository = fixture.path().join("repository");
        fs::create_dir(&source).unwrap();
        let payload = content(49 * 1024 * 1024);
        fs::write(source.join("payload"), &payload).unwrap();
        let local = Storage::local(&repository).unwrap();
        let failure = Arc::new(MetadataFailure {
            prefix: "pack-",
            ..MetadataFailure::default()
        });
        let storage = Storage::new(MeasuredStorage {
            local: local.clone(),
            traffic: Arc::default(),
            delay: Duration::ZERO,
            metadata_failure: Some(failure.clone()),
        });
        let mut operation = None;
        let error = backup_with_progress(
            BackupRequest::new(storage, &source)
                .with_tuning(BackupTuning {
                    compress: 0,
                    ..Default::default()
                })
                .without_cache(),
            |progress| operation = Some(progress.operation_id),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, SnapshotError::Io { source, .. } if source.kind() == io::ErrorKind::PermissionDenied)
        );
        assert!(failure.started.load(Relaxed) >= 2);
        assert_eq!(failure.completed.load(Relaxed), 1);
        assert!(fs::read_dir(&repository).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("generation-")
        }));

        let outcome = continue_backup(ContinueBackupRequest::new(
            local.clone(),
            operation.unwrap().to_string(),
        ))
        .await
        .unwrap();
        let target = fixture.path().join("restored");
        let restored = restore(RestoreRequest::new(local, "latest", &target))
            .await
            .unwrap();
        assert_eq!(restored.snapshot_id, outcome.snapshot_id);
        assert_eq!(fs::read(target.join("payload")).unwrap(), payload);
    }

    #[tokio::test]
    async fn reuses_packs_staged_during_an_interrupted_scan_without_publishing() {
        use crate::{
            BackupCancellation, BackupPhase, ContinueBackupRequest, backup_with_progress,
            continue_backup,
        };

        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("existing"), b"previous version").unwrap();
        let storage = Storage::local(fixture.path().join("repository")).unwrap();
        let previous = backup(BackupRequest::new(storage.clone(), &source))
            .await
            .unwrap();

        let data = content(20 * 1024 * 1024);
        fs::write(source.join("payload"), &data).unwrap();
        let cancellation = BackupCancellation::default();
        let interrupted = backup_with_progress(
            BackupRequest::new(storage.clone(), &source)
                .with_tuning(BackupTuning {
                    compress: 0,
                    ..BackupTuning::default()
                })
                .with_cancellation(cancellation.clone()),
            |event| {
                if event.phase == BackupPhase::Scanning && event.uploaded_bytes > 0 {
                    cancellation.cancel();
                }
            },
        )
        .await;
        let Err(SnapshotError::BackupCanceled {
            operation_id: Some(operation),
        }) = interrupted
        else {
            panic!("{interrupted:?}");
        };
        let old = fixture.path().join("old");
        let restored = restore(RestoreRequest::new(storage.clone(), "latest", &old))
            .await
            .unwrap();
        assert_eq!(restored.snapshot_id, previous.snapshot_id);
        assert!(!old.join("payload").exists());

        let resumed = continue_backup(ContinueBackupRequest::new(
            storage.clone(),
            operation.to_string(),
        ))
        .await
        .unwrap();
        assert!(resumed.data_pack_bytes_uploaded < data.len() as u64);
        let target = fixture.path().join("restored");
        restore(RestoreRequest::new(storage, "latest", &target))
            .await
            .unwrap();
        assert_eq!(fs::read(target.join("payload")).unwrap(), data);
    }

    #[tokio::test]
    async fn writes_smaller_packs_to_fit_the_buffer_budget() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("source");
        fs::create_dir(&source).unwrap();
        let data = content(2 * 1024 * 1024);
        fs::write(source.join("data"), &data).unwrap();

        for (index, (memory_budget, expected_workers)) in [(768 * 1024, 1), (4 * 1024 * 1024, 3)]
            .into_iter()
            .enumerate()
        {
            let local = Storage::local(temporary.path().join(format!("backup-{index}"))).unwrap();
            let traffic = Arc::new(Traffic::default());
            let storage = Storage::new(MeasuredStorage {
                local: local.clone(),
                traffic: traffic.clone(),
                delay: Duration::from_millis(75),
                metadata_failure: None,
            });
            let tuning = BackupTuning {
                compress: 0,
                chunk_size: 256 * 1024,
                concurrency: 3,
                memory_budget,
            };
            let backup = backup(
                BackupRequest::new(storage, &source)
                    .without_cache()
                    .with_tuning(tuning),
            )
            .await
            .unwrap();
            assert_eq!(backup.peak_processing_workers, expected_workers);
            assert!(backup.peak_reserved_bytes <= memory_budget);
            assert!(traffic.largest_pack.load(Relaxed) <= memory_budget as u64);
            if index == 0 {
                assert!(traffic.packs.load(Relaxed) > 1);
            }
            let target = temporary.path().join(format!("restore-{index}"));
            restore(RestoreRequest::new(local, "latest", &target))
                .await
                .unwrap();
            assert_eq!(fs::read(target.join("data")).unwrap(), data);
        }
    }

    #[tokio::test]
    async fn deduplicates_many_candidate_chunks_with_batched_index_reads() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("source");
        fs::create_dir(&source).unwrap();
        let data = content(2 * 1024 * 1024);
        fs::write(source.join("data"), &data).unwrap();

        let local = Storage::local(temporary.path().join("backup")).unwrap();
        let traffic = Arc::new(Traffic::default());
        let storage = Storage::new(MeasuredStorage {
            local,
            traffic: traffic.clone(),
            delay: Duration::ZERO,
            metadata_failure: None,
        });
        let request = || {
            BackupRequest::new(storage.clone(), &source)
                .without_cache()
                .with_tuning(BackupTuning {
                    compress: 0,
                    chunk_size: 1024,
                    ..BackupTuning::default()
                })
        };

        backup(request()).await.unwrap();
        let written = traffic.partition_writes.load(Relaxed);
        let packs = traffic.packs.load(Relaxed);
        let second = backup(request()).await.unwrap();
        assert_eq!(second.source_bytes_read, data.len() as u64);
        assert_eq!(second.data_pack_bytes_uploaded, 0);
        let reads = traffic.partition_reads.load(Relaxed);
        assert!(reads > 0 && reads <= 256, "{reads} partition requests");
        assert_eq!(traffic.packs.load(Relaxed), packs);
        assert_eq!(traffic.partition_writes.load(Relaxed), written);

        fs::write(source.join("added"), b"one new chunk").unwrap();
        backup(request()).await.unwrap();
        assert_eq!(traffic.partition_writes.load(Relaxed), written + 1);
        assert_eq!(traffic.packs.load(Relaxed), packs + 1);
    }
}
