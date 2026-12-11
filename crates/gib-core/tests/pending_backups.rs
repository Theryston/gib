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
