use std::fs;

use gib_core::{
    BackupCancellation, BackupPhase, BackupRequest, ContinueBackupRequest, PendingBackupStatus,
    RestoreRequest, SnapshotError, Storage, backup_with_progress, continue_backup, pending_backups,
    restore,
};

#[tokio::test]
async fn canceled_backup_continues_with_current_source_and_reuses_verified_work() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("same"), b"already staged").unwrap();
    fs::write(source.join("changed"), b"old contents").unwrap();
    let storage = Storage::local(fixture.path().join("repository")).unwrap();

    let cancellation = BackupCancellation::default();
    let error = backup_with_progress(
        BackupRequest::new(storage.clone(), &source)
            .with_message("saved message")
            .without_cache()
            .with_cancellation(cancellation.clone()),
        |progress| {
            if matches!(progress.phase, BackupPhase::Publishing) {
                cancellation.cancel();
            }
        },
    )
    .await
    .unwrap_err();
    let SnapshotError::BackupCanceled {
        operation_id: Some(operation_id),
    } = error
    else {
        panic!("{error}");
    };

    let pending = pending_backups(storage.clone()).await.unwrap();
    assert_eq!(pending.entries.len(), 1);
    assert_eq!(pending.entries[0].operation_id, Some(operation_id));
    assert_eq!(pending.entries[0].status, PendingBackupStatus::Resumable);

    fs::write(source.join("changed"), b"current contents").unwrap();
    let reference = operation_id.to_string();
    let resumed = continue_backup(ContinueBackupRequest::new(
        storage.clone(),
        &reference[..12],
    ))
    .await
    .unwrap();
    assert_eq!(resumed.operation_id, operation_id);
    assert_ne!(resumed.snapshot_id.to_string(), reference);
    #[cfg(unix)]
    assert_eq!(resumed.source_bytes_read, b"current contents".len() as u64);

    let output = fixture.path().join("output");
    let restored = restore(RestoreRequest::new(storage.clone(), "latest", &output))
        .await
        .unwrap();
    assert_eq!(restored.message.as_deref(), Some("saved message"));
    assert_eq!(fs::read(output.join("same")).unwrap(), b"already staged");
    assert_eq!(
        fs::read(output.join("changed")).unwrap(),
        b"current contents"
    );
    assert!(pending_backups(storage).await.unwrap().entries.is_empty());
}

#[tokio::test]
async fn damaged_staged_pack_is_rebuilt_from_the_verified_source() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let path = fixture.path().join("repository");
    fs::create_dir(&source).unwrap();
    let payload = b"must reread after staged pack damage";
    fs::write(source.join("payload"), payload).unwrap();
    let storage = Storage::local(&path).unwrap();
    let cancellation = BackupCancellation::default();
    let result = backup_with_progress(
        BackupRequest::new(storage.clone(), &source).with_cancellation(cancellation.clone()),
        |progress| {
            if matches!(progress.phase, BackupPhase::Publishing) {
                cancellation.cancel();
            }
        },
    )
    .await;
    let Err(SnapshotError::BackupCanceled {
        operation_id: Some(id),
    }) = result
    else {
        panic!("{result:?}");
    };

    let pack = fs::read_dir(path)
        .unwrap()
        .map(Result::unwrap)
        .find(|entry| entry.file_name().to_string_lossy().starts_with("pack-"))
        .unwrap();
    fs::write(pack.path(), b"broken").unwrap();

    let resumed = continue_backup(ContinueBackupRequest::new(storage.clone(), id.to_string()))
        .await
        .unwrap();
    assert_eq!(resumed.source_bytes_read, payload.len() as u64);
    let target = fixture.path().join("output");
    restore(RestoreRequest::new(storage, "latest", &target))
        .await
        .unwrap();
    assert_eq!(fs::read(target.join("payload")).unwrap(), payload);
}

#[tokio::test]
async fn pending_listing_never_initializes_and_source_identity_survives_path_replacement() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("repository");
    let source = fixture.path().join("source");
    fs::create_dir(&source).unwrap();
    let storage = Storage::local(&root).unwrap();
    assert!(pending_backups(storage.clone()).await.is_err());
    assert!(!root.exists());

    let cancellation = BackupCancellation::default();
    cancellation.cancel();
    let result = backup_with_progress(
        BackupRequest::new(storage.clone(), &source).with_cancellation(cancellation),
        |_| {},
    )
    .await;
    assert!(matches!(
        result,
        Err(SnapshotError::BackupCanceled { operation_id: None })
    ));
    assert!(!root.exists());

    let cancellation = BackupCancellation::default();
    let result = backup_with_progress(
        BackupRequest::new(storage.clone(), &source).with_cancellation(cancellation.clone()),
        |progress| {
            if matches!(progress.phase, BackupPhase::Scanning) {
                cancellation.cancel();
            }
        },
    )
    .await;
    let Err(SnapshotError::BackupCanceled {
        operation_id: Some(id),
    }) = result
    else {
        panic!("{result:?}");
    };

    fs::rename(&source, fixture.path().join("original_source")).unwrap();
    fs::create_dir(&source).unwrap();
    let result = continue_backup(ContinueBackupRequest::new(storage, id.to_string())).await;
    assert!(matches!(result, Err(SnapshotError::BackupSourceChanged(_))));
}

#[tokio::test]
async fn a_local_publication_conflict_continues_from_the_winning_generation() {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    let fixture = tempfile::tempdir().unwrap();
    let first = fixture.path().join("first");
    let second = fixture.path().join("second");
    for directory in [&first, &second] {
        fs::create_dir(directory).unwrap();
    }
    fs::write(first.join("first-only"), b"initial").unwrap();
    fs::write(second.join("second-only"), b"separate source").unwrap();
    let storage = Storage::local(fixture.path().join("repository")).unwrap();
    let original = gib_core::backup(BackupRequest::new(storage.clone(), &first))
        .await
        .unwrap();

    let (entered, ready) = mpsc::sync_channel(0);
    let (release, held) = mpsc::channel();
    fs::write(first.join("first-only"), b"stale candidate").unwrap();
    let stale_request = BackupRequest::new(storage.clone(), &first);
    let stale = thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(backup_with_progress(stale_request, |progress| {
                if matches!(progress.phase, BackupPhase::Publishing) {
                    entered.send(()).unwrap();
                    held.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            }))
    });
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    let winning = gib_core::backup(BackupRequest::new(storage.clone(), &second))
        .await
        .unwrap();
    release.send(()).unwrap();
    let Err(SnapshotError::PublicationConflict { operation_id }) = stale.join().unwrap() else {
        panic!("the older generation should lose");
    };
    let listings = pending_backups(storage.clone()).await.unwrap();
    let [entry] = listings.entries.as_slice() else {
        panic!("expected one pending operation: {listings:?}");
    };
    assert_eq!(entry.operation_id, Some(operation_id));
    assert_eq!(entry.status, PendingBackupStatus::Resumable);

    fs::write(first.join("first-only"), b"current contents").unwrap();
    let continued = continue_backup(ContinueBackupRequest::new(
        storage.clone(),
        operation_id.to_string(),
    ))
    .await
    .unwrap();
    assert_eq!(continued.operation_id, operation_id);

    let catalog = gib_core::HistoricalCatalog::rebuild(storage.clone())
        .await
        .unwrap();
    assert_eq!(
        catalog.snapshots(),
        &[
            original.snapshot_id,
            winning.snapshot_id,
            continued.snapshot_id
        ]
    );
    let revisions = catalog.revisions("second-only").unwrap();
    assert_eq!(revisions.len(), 1);
    assert_eq!(revisions[0].first_snapshot, winning.snapshot_id);
    assert_eq!(revisions[0].last_snapshot, winning.snapshot_id);
    let output = fixture.path().join("latest");
    let latest = restore(RestoreRequest::new(storage, "latest", &output))
        .await
        .unwrap();
    assert_eq!(latest.snapshot_id, continued.snapshot_id);
    assert_eq!(
        fs::read(output.join("first-only")).unwrap(),
        b"current contents"
    );
    assert!(!output.join("second-only").exists());
}
