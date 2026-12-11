use std::fs;
use std::path::Path;

use gib_core::{
    BackupRequest, HistoricalCatalog, RestoreRequest, Storage, backup, list_directory, restore,
};

#[tokio::test]
async fn a_fresh_consumer_finds_and_restores_a_deleted_revision() {
    let fixture = tempfile::tempdir().unwrap();
    let repository = fixture.path().join("repository");
    let source = fixture.path().join("source");
    let other_source = fixture.path().join("other");
    let target = fixture.path().join("target");
    let path = Path::new("reports/quarter.txt");
    fs::create_dir_all(source.join("reports")).unwrap();
    fs::write(source.join(path), "past quarter").unwrap();
    fs::create_dir(&other_source).unwrap();

    let capture = |source: &Path| {
        BackupRequest::new(Storage::local(&repository).unwrap(), source)
            .with_source_cache_directory(fixture.path().join("cache"))
    };
    let first = backup(capture(&source)).await.unwrap().snapshot_id;
    let unchanged = backup(capture(&source)).await.unwrap().snapshot_id;
    let absent = backup(capture(&other_source)).await.unwrap().snapshot_id;

    fs::remove_dir_all(&source).unwrap();
    let storage = Storage::local(&repository).unwrap();
    let catalog = HistoricalCatalog::rebuild(storage.clone()).await.unwrap();
    assert_eq!(catalog.snapshots(), &[first, unchanged, absent]);
    let latest = list_directory(storage.clone(), "latest", "").await.unwrap();
    assert_eq!(latest.snapshot_id, absent);
    assert!(latest.entries.is_empty());
    let previous = list_directory(storage.clone(), &first.to_string(), "reports")
        .await
        .unwrap();
    assert_eq!(previous.entries.len(), 1);
    assert_eq!(previous.entries[0].path, path);

    let revisions = catalog.revisions(path).unwrap();
    assert_eq!(revisions.len(), 1);
    assert_eq!(revisions[0].first_snapshot, first);
    assert_eq!(revisions[0].last_snapshot, unchanged);
    let reference = &revisions[0].restore;
    assert_eq!(reference.snapshot_id, unchanged);
    assert_eq!(reference.path, path);
    let restored = restore(
        RestoreRequest::new(storage, reference.snapshot_id.to_string(), &target)
            .only(&reference.path),
    )
    .await
    .unwrap();
    assert_eq!(restored.snapshot_id, unchanged);
    assert_eq!(
        fs::read_to_string(target.join(path)).unwrap(),
        "past quarter"
    );
}

#[tokio::test]
async fn a_wide_directory_shares_unchanged_tree_pages_between_snapshots() {
    let fixture = tempfile::tempdir().unwrap();
    let repository = fixture.path().join("repository");
    let source = fixture.path().join("source");
    fs::create_dir(&source).unwrap();
    let request = || {
        BackupRequest::new(Storage::local(&repository).unwrap(), &source)
            .with_source_cache_directory(fixture.path().join("cache"))
    };
    let objects = |prefix: &str| {
        fs::read_dir(&repository)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with(prefix))
            .collect::<std::collections::BTreeSet<_>>()
    };
    for index in 0..256 {
        fs::write(source.join(format!("file-{index:03}")), b"shared").unwrap();
    }
    let first = backup(request()).await.unwrap().snapshot_id;
    let original_pages = objects("tree-");
    let original_changes = objects("changes-");
    assert!(original_pages.len() > 2);

    fs::write(source.join("a-new-file"), b"shared").unwrap();
    let second = backup(request()).await.unwrap().snapshot_id;
    let new_tree_pages = objects("tree-");
    let changed = new_tree_pages.difference(&original_pages).count();
    assert!((1..=3).contains(&changed), "wrote {changed} tree pages");
    let new_changes = objects("changes-");
    let change = new_changes.difference(&original_changes).next().unwrap();
    assert!(fs::metadata(repository.join(change)).unwrap().len() < 1024);

    let storage = Storage::local(&repository).unwrap();
    let catalog = HistoricalCatalog::rebuild(storage.clone()).await.unwrap();
    let old = catalog.revisions("file-001").unwrap();
    assert_eq!(old.len(), 1);
    assert_eq!(
        (old[0].first_snapshot, old[0].last_snapshot),
        (first, second)
    );
    let new = catalog.revisions("a-new-file").unwrap();
    assert_eq!(new.len(), 1);
    assert_eq!(
        (new[0].first_snapshot, new[0].last_snapshot),
        (second, second)
    );
    let latest = list_directory(storage, "latest", "").await.unwrap();
    assert_eq!(latest.entries.len(), 257);
}

#[tokio::test]
async fn subtree_changes_track_type_metadata_and_reappearance_in_commit_order() {
    use std::fs::{File, FileTimes};
    use std::time::{Duration, SystemTime};

    use gib_core::PathEntryType;

    let fixture = tempfile::tempdir().unwrap();
    let repository = fixture.path().join("repository");
    let source = fixture.path().join("source");
    let other_source = fixture.path().join("other");
    let path = Path::new("branch/subdir/record");
    fs::create_dir_all(source.join("branch/subdir")).unwrap();
    fs::write(source.join(path), b"shared").unwrap();
    fs::create_dir(&other_source).unwrap();
    fs::write(other_source.join("branch"), b"replacement").unwrap();

    let storage = Storage::local(&repository).unwrap();
    let capture = |source: &Path| {
        BackupRequest::new(storage.clone(), source)
            .with_source_cache_directory(fixture.path().join("cache"))
    };

    let first = backup(capture(&source)).await.unwrap().snapshot_id;
    File::open(source.join(path))
        .unwrap()
        .set_times(FileTimes::new().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1)))
        .unwrap();
    let metadata = backup(capture(&source)).await.unwrap().snapshot_id;
    let replacement = backup(capture(&other_source)).await.unwrap().snapshot_id;
    let reappeared = backup(capture(&source)).await.unwrap().snapshot_id;
    let stable = backup(capture(&source)).await.unwrap().snapshot_id;

    let catalog = HistoricalCatalog::rebuild(storage.clone()).await.unwrap();
    let branches = catalog.revisions("branch").unwrap();
    assert_eq!(branches.len(), 3);
    assert_eq!(branches[0].entry_type, PathEntryType::Directory);
    assert_eq!(branches[0].last_snapshot, metadata);
    assert_eq!(branches[1].entry_type, PathEntryType::File);
    assert_eq!(branches[1].last_snapshot, replacement);
    assert_eq!(branches[2].entry_type, PathEntryType::Directory);
    assert_eq!(branches[2].first_snapshot, reappeared);
    let leaf = catalog.revisions(path).unwrap();
    let endpoints: Vec<_> = leaf
        .iter()
        .map(|revision| (revision.first_snapshot, revision.last_snapshot))
        .collect();
    assert_eq!(
        endpoints,
        [(first, first), (metadata, metadata), (reappeared, stable)]
    );
    for revision in leaf {
        let listing = list_directory(
            storage.clone(),
            &revision.restore.snapshot_id.to_string(),
            "branch/subdir",
        )
        .await
        .unwrap();
        assert_eq!(listing.entries[0].path, revision.restore.path);
    }
}
