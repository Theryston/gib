use std::fs;

use gib_core::Repository;
use gib_core::storage::StorageRegistry;

#[tokio::test]
async fn selects_distinct_repositories_under_a_destination_separate_from_the_source() {
    let source = tempfile::tempdir().unwrap();
    fs::write(source.path().join("source.txt"), "file to back up").unwrap();
    let destination = tempfile::tempdir().unwrap();
    let mut document = format!(
        "[storage.Casa]\ntype = 'local'\npath = {:?}\n",
        destination.path(),
    )
    .parse()
    .unwrap();
    let registration = StorageRegistry::new(&mut document).get("CASA").unwrap();
    let reports = registration.repository_storage("reports").unwrap();
    let photos = registration.repository_storage("photos").unwrap();

    assert!(Repository::open(reports.clone()).await.is_err());
    assert!(Repository::open(photos.clone()).await.is_err());
    assert_eq!(fs::read_dir(destination.path()).unwrap().count(), 0);
    let reports_id = Repository::init(reports.clone()).await.unwrap().id();
    let photos_id = Repository::init(photos.clone()).await.unwrap().id();

    assert_ne!(reports_id, photos_id);
    assert_eq!(Repository::open(reports).await.unwrap().id(), reports_id);
    assert_eq!(Repository::open(photos).await.unwrap().id(), photos_id);
    assert_eq!(fs::read_dir(source.path()).unwrap().count(), 1);
    assert_eq!(
        fs::read_to_string(source.path().join("source.txt")).unwrap(),
        "file to back up"
    );
    for child in ["", ".", "..", "../source", "reports/photos"] {
        assert!(registration.repository_storage(child).is_err());
    }
}
