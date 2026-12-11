#[path = "support/s3.rs"]
mod s3;

use gib_core::storage::StorageRegistry;
use gib_core::{Repository, RepositoryError};

use s3::{ACCESS_KEY, BUCKET, REGION, S3Fixture, SECRET_KEY};

#[tokio::test]
async fn opens_two_independent_repositories_under_a_registered_bucket() {
    let server = S3Fixture::start();
    let mut document = config(&server).parse().unwrap();
    let storage = StorageRegistry::new(&mut document).get("CASA").unwrap();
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
    let mut document = config(&server).parse().unwrap();
    let storage = StorageRegistry::new(&mut document).get("casa").unwrap();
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

fn config(server: &S3Fixture) -> String {
    format!(
        "[storage.Casa]\ntype = 's3'\nregion = '{REGION}'\nbucket = '{BUCKET}'\n\
         access_key = '{ACCESS_KEY}'\nsecret_key = '{SECRET_KEY}'\nendpoint = '{}'\n",
        server.endpoint,
    )
}
