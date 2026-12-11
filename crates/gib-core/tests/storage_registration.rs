use std::fs;

use gib_core::Repository;
use gib_core::storage::{StorageRegistration, StorageRegistry, StorageSettings, ValidatedStorage};

#[tokio::test]
async fn selects_distinct_repositories_under_a_destination_separate_from_the_source() {
    let source = tempfile::tempdir().unwrap();
    fs::write(source.path().join("source.txt"), "file to back up").unwrap();
    let destination = tempfile::tempdir().unwrap();
    let registry = StorageRegistry::new(["Casa"]).unwrap();
    let registration = StorageRegistration::from_config(
        registry.get("CASA").unwrap(),
        StorageSettings::Local {
            path: destination.path().to_str().unwrap().to_owned(),
        },
    )
    .unwrap();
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

#[test]
fn stages_a_validated_candidate_and_warns_using_its_canonical_name() {
    let destination = tempfile::tempdir().unwrap();
    let mut registry = StorageRegistry::new(["Casa"]).unwrap();
    let missing = destination.path().join("missing");
    assert!(ValidatedStorage::local(missing.to_str().unwrap()).is_err());
    assert!(!missing.exists());
    let candidate = ValidatedStorage::local(destination.path().to_str().unwrap()).unwrap();
    let mut warned = false;
    let (registration, previous_key) = registry
        .add("CASA", candidate, |name| {
            assert_eq!(name, "casa");
            warned = true;
        })
        .unwrap();

    assert!(warned);
    assert_eq!(previous_key.as_deref(), Some("Casa"));
    assert_eq!(registration.name(), "casa");
    assert_eq!(registry.get("CASA").unwrap(), "casa");
}

#[test]
fn renaming_only_replaces_the_selected_registration() {
    let destination = tempfile::tempdir().unwrap();
    let candidate = || ValidatedStorage::local(destination.path().to_str().unwrap()).unwrap();
    let mut registry = StorageRegistry::new(["Casa", "archive"]).unwrap();
    assert!(registry.save(Some("casa"), "ARCHIVE", candidate()).is_err());
    assert_eq!(registry.get("casa").unwrap(), "Casa");
    assert_eq!(registry.get("archive").unwrap(), "archive");

    let (saved, previous) = registry.save(Some("CASA"), "Nightly", candidate()).unwrap();
    assert_eq!(saved.name(), "nightly");
    assert_eq!(previous.as_deref(), Some("Casa"));
    assert!(registry.get("casa").is_err());
    assert_eq!(registry.get("archive").unwrap(), "archive");
}
