#![cfg(feature = "s3")]

#[path = "support/s3.rs"]
mod s3;

use gib_core::storage::{S3Settings, StorageRegistration, StorageSettings};
use gib_core::{Repository, RepositoryError};

use s3::{ACCESS_KEY, BUCKET, REGION, S3Fixture, SECRET_KEY};

#[tokio::test]
async fn opens_two_independent_repositories_under_a_registered_bucket() {
    let server = S3Fixture::start();
    let storage = configured_registration(&server);
    let photos = storage.repository_storage("photos + #2026").unwrap();
    let reports = storage.repository_storage("reports").unwrap();
    assert!(server.bucket.lock().unwrap().requests.is_empty());
    assert!(matches!(
        Repository::open(photos.clone()).await,
        Err(RepositoryError::NotInitialized { .. }),
    ));

    let (first, second) = tokio::join!(
        Repository::init(photos.clone()),
        Repository::init(photos.clone()),
    );
    let photo_id = first.unwrap().id();
    assert_eq!(second.unwrap().id(), photo_id);
    server.bucket.lock().unwrap().conflict_once = true;
    let report_id = Repository::init(reports.clone()).await.unwrap().id();

    assert_ne!(photo_id, report_id);
    assert_eq!(Repository::open(photos).await.unwrap().id(), photo_id);
    assert_eq!(Repository::open(reports).await.unwrap().id(), report_id);
    let bucket = server.bucket.lock().unwrap();
    assert_eq!(bucket.objects.len(), 3);
    assert!(
        bucket
            .objects
            .keys()
            .any(|key| key.starts_with("/s3/gib-backups/photos%20%2B%20%232026/"))
    );
    assert!(
        bucket
            .objects
            .keys()
            .any(|key| key.starts_with("/s3/gib-backups/reports/"))
    );
}

#[tokio::test]
async fn rejects_unreadable_and_oversized_s3_repository_markers() {
    let server = S3Fixture::start();
    let storage = configured_registration(&server);
    let photos = storage.repository_storage("photos").unwrap();

    server.bucket.lock().unwrap().deny_read = true;
    assert!(matches!(
        Repository::init(photos.clone()).await,
        Err(RepositoryError::Io { source, .. }) if source.kind() == std::io::ErrorKind::PermissionDenied
    ));
    assert_eq!(server.bucket.lock().unwrap().objects.len(), 1);
    server.bucket.lock().unwrap().deny_read = false;

    Repository::init(photos.clone()).await.unwrap();
    let path = "/s3/gib-backups/photos/.gib-repository";
    server
        .bucket
        .lock()
        .unwrap()
        .objects
        .get_mut(path)
        .unwrap()
        .push(0);
    assert!(matches!(
        Repository::open(photos).await,
        Err(RepositoryError::InvalidMetadata { .. }),
    ));
}

fn configured_registration(server: &S3Fixture) -> StorageRegistration {
    let settings = S3Settings::new(
        REGION,
        BUCKET,
        ACCESS_KEY,
        SECRET_KEY,
        Some(&server.endpoint),
    )
    .unwrap();
    StorageRegistration::from_config("Casa", StorageSettings::S3(settings)).unwrap()
}

#[tokio::test]
async fn encrypted_inventory_ignores_pending_work_and_retains_original_manifest_on_replay() {
    use std::fs;

    use gib_core::{
        BackupRequest, ContinueBackupRequest, RepositoryAccess, SnapshotError, backup,
        continue_backup,
    };
    use time::OffsetDateTime;

    let server = S3Fixture::start();
    let storage = configured_registration(&server)
        .repository_storage("inventory")
        .unwrap();
    let source = tempfile::tempdir().unwrap();
    let path = source.path().join("file");
    let access = RepositoryAccess::default().with_password(b"inventory fixture password");
    let request = || BackupRequest::new(storage.clone(), source.path()).with_access(access.clone());

    fs::write(&path, b"previous version").unwrap();
    let previous = backup(request().with_access(access.clone().encrypt_on_creation()))
        .await
        .unwrap();
    let repository = Repository::open_with_access(storage.clone(), &access)
        .await
        .unwrap();

    fs::write(&path, b"pending").unwrap();
    server.bucket.lock().unwrap().generation_fault = s3::GenerationFault::DeliverLate;
    let before = OffsetDateTime::now_utc();
    let outcome = backup(request().with_message("Staged comment")).await;
    let after = OffsetDateTime::now_utc();
    let Err(SnapshotError::PublicationUncertain { operation_id, .. }) = outcome else {
        panic!("{outcome:?}");
    };
    let snapshots = repository.snapshot_summaries().await.unwrap();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].id, previous.snapshot_id);

    fs::write(path, b"changed since the manifest was staged").unwrap();
    let replay = || {
        continue_backup(
            ContinueBackupRequest::new(storage.clone(), operation_id.to_string())
                .with_access(access.clone()),
        )
    };
    let committed = replay().await.unwrap();
    assert!(!server.deliver_late_generation());
    assert_eq!(replay().await.unwrap().snapshot_id, committed.snapshot_id);

    let snapshots = repository.snapshot_summaries().await.unwrap();
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots[0].id, committed.snapshot_id);
    assert_eq!(snapshots[0].logical_bytes, Some(7));
    assert_eq!(snapshots[0].comment.as_deref(), Some("Staged comment"));
    assert!((before..=after).contains(&snapshots[0].created_at.unwrap()));
}
