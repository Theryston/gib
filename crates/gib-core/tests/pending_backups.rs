use std::fs;

use gib_core::{
    BackupCancellation, BackupPhase, BackupRequest, ContinueBackupRequest, PendingBackupStatus,
    RestoreRequest, SnapshotError, Storage, backup_with_progress, continue_backup, pending_backups,
    restore,
};

#[cfg(target_os = "linux")]
#[tokio::test]
async fn backup_traverses_a_searchable_ancestor_without_requiring_directory_listing() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = tempfile::tempdir().unwrap();
    let ancestor = fixture.path().join("traverse");
    let source = ancestor.join("source-parent/source");
    let repository = ancestor.join("storage-parent/repository");
    let target = fixture.path().join("restored");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("file"), b"first contents").unwrap();
    let storage = Storage::local(&repository).unwrap();
    let first = gib_core::backup(BackupRequest::new(storage.clone(), &source))
        .await
        .unwrap();
    fs::write(source.join("file"), b"replacement contents").unwrap();

    fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o100)).unwrap();
    // A privileged test process can list even when the fixture denies listing.
    if fs::read_dir(&ancestor).is_ok() {
        fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    assert!(repository.is_dir());
    let result = gib_core::backup(BackupRequest::new(storage.clone(), &source)).await;
    let fresh_storage = Storage::local(ancestor.join("storage-parent/new-repository")).unwrap();
    let fresh = gib_core::backup(BackupRequest::new(fresh_storage, &source)).await;
    fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o700)).unwrap();
    fresh.unwrap();
    let updated = result.unwrap();

    let restored = restore(RestoreRequest::new(storage.clone(), "latest", &target))
        .await
        .unwrap();
    assert_eq!(restored.snapshot_id, updated.snapshot_id);
    assert_eq!(
        fs::read(target.join("file")).unwrap(),
        b"replacement contents"
    );

    let retained = fixture.path().join("retained");
    restore(RestoreRequest::new(
        storage,
        first.snapshot_id.to_string(),
        &retained,
    ))
    .await
    .unwrap();
    assert_eq!(fs::read(retained.join("file")).unwrap(), b"first contents");
}

#[cfg(unix)]
#[tokio::test]
async fn backup_refuses_repository_replacement_after_scanning_and_preserves_the_snapshot() {
    use std::os::unix::fs::symlink;

    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let repository = fixture.path().join("repository");
    let original_repository = fixture.path().join("original");
    let destination = fixture.path().join("restored");
    let redirected = source.join("redirected");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file"), b"committed").unwrap();
    let storage = Storage::local(&repository).unwrap();
    let previous = gib_core::backup(BackupRequest::new(storage.clone(), &source))
        .await
        .unwrap();
    fs::write(source.join("file"), b"new file contents").unwrap();

    let mut copied = 0;
    let result = backup_with_progress(BackupRequest::new(storage, &source), |progress| {
        if matches!(progress.phase, BackupPhase::Storing) && !original_repository.exists() {
            fs::rename(&repository, &original_repository).unwrap();
            fs::create_dir(&redirected).unwrap();
            for entry in fs::read_dir(&original_repository).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_file() {
                    fs::copy(entry.path(), redirected.join(entry.file_name())).unwrap();
                    copied += 1;
                }
            }
            symlink(&redirected, &repository).unwrap();
        }
    })
    .await;
    assert_eq!(fs::read_dir(&redirected).unwrap().count(), copied);
    assert_eq!(fs::read(source.join("file")).unwrap(), b"new file contents");
    assert!(result.is_err(), "{result:?}");

    let storage = Storage::local(original_repository).unwrap();
    let restored = restore(RestoreRequest::new(storage, "latest", &destination))
        .await
        .unwrap();
    assert_eq!(restored.snapshot_id, previous.snapshot_id);
    assert_eq!(fs::read(destination.join("file")).unwrap(), b"committed");
}

#[cfg(unix)]
#[tokio::test]
async fn backup_refuses_an_operation_directory_redirected_into_the_source() {
    use std::os::unix::fs::symlink;

    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let repository = fixture.path().join("repository");
    let redirected = source.join("redirected");
    let target = fixture.path().join("restored");
    fs::create_dir_all(&redirected).unwrap();
    fs::write(source.join("file"), b"committed").unwrap();
    let storage = Storage::local(&repository).unwrap();
    let previous = gib_core::backup(BackupRequest::new(storage.clone(), &source))
        .await
        .unwrap();
    fs::write(source.join("file"), b"changed bytes").unwrap();

    let mut replaced = false;
    let result = backup_with_progress(BackupRequest::new(storage.clone(), &source), |progress| {
        if matches!(progress.phase, BackupPhase::Storing) && !replaced {
            fs::rename(
                repository.join("pending-work"),
                repository.join("original-work"),
            )
            .unwrap();
            symlink(&redirected, repository.join("pending-work")).unwrap();
            replaced = true;
        }
    })
    .await;
    assert!(replaced);
    assert_eq!(fs::read_dir(&redirected).unwrap().count(), 0);
    assert!(result.is_err(), "{result:?}");

    let restored = restore(RestoreRequest::new(storage, "latest", &target))
        .await
        .unwrap();
    assert_eq!(restored.snapshot_id, previous.snapshot_id);
    assert_eq!(fs::read(target.join("file")).unwrap(), b"committed");
}

#[cfg(windows)]
#[tokio::test]
async fn checked_windows_local_repository_stays_bound_through_storage() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let parent = fixture.path().join("initially-missing");
    let moved = fixture.path().join("moved");
    let target = fixture.path().join("restored");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file"), b"committed").unwrap();
    let storage = Storage::local(parent.join("repository")).unwrap();
    let previous = gib_core::backup(BackupRequest::new(storage.clone(), &source))
        .await
        .unwrap();
    fs::write(source.join("file"), b"new data").unwrap();

    let cancellation = BackupCancellation::default();
    let mut attempted = false;
    let result = backup_with_progress(
        BackupRequest::new(storage.clone(), &source).with_cancellation(cancellation.clone()),
        |progress| {
            if matches!(progress.phase, BackupPhase::Storing) && !attempted {
                attempted = true;
                let result = fs::rename(&parent, &moved);
                assert!(result.is_err(), "repository ancestor was moved: {result:?}");
                cancellation.cancel();
            }
        },
    )
    .await;
    assert!(attempted);
    assert!(matches!(result, Err(SnapshotError::BackupCanceled { .. })));
    assert!(!moved.exists());

    let restored = restore(RestoreRequest::new(storage, "latest", &target))
        .await
        .unwrap();
    assert_eq!(restored.snapshot_id, previous.snapshot_id);
    assert_eq!(fs::read(target.join("file")).unwrap(), b"committed");
}

#[cfg(windows)]
#[tokio::test]
async fn windows_source_root_cannot_be_replaced_while_scanning() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let moved = fixture.path().join("moved");
    let target = fixture.path().join("restored");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file"), b"committed").unwrap();
    let storage = Storage::local(fixture.path().join("repository")).unwrap();
    let previous = gib_core::backup(BackupRequest::new(storage.clone(), &source))
        .await
        .unwrap();

    let cancellation = BackupCancellation::default();
    let mut attempted = false;
    let error = backup_with_progress(
        BackupRequest::new(storage.clone(), &source).with_cancellation(cancellation.clone()),
        |progress| {
            if matches!(progress.phase, BackupPhase::Scanning) {
                attempted = true;
                let result = fs::rename(&source, &moved);
                assert!(result.is_err(), "source was moved: {result:?}");
                cancellation.cancel();
            }
        },
    )
    .await
    .unwrap_err();
    assert!(attempted);
    assert!(matches!(error, SnapshotError::BackupCanceled { .. }));
    assert!(!moved.exists());

    let restored = restore(RestoreRequest::new(storage, "latest", &target))
        .await
        .unwrap();
    assert_eq!(restored.snapshot_id, previous.snapshot_id);
    assert_eq!(fs::read(target.join("file")).unwrap(), b"committed");
}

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
