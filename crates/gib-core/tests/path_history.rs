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

#[tokio::test]
async fn a_catalog_resumes_a_wide_subtree_without_publishing_a_partial_generation() {
    use std::num::NonZeroUsize;

    let fixture = tempfile::tempdir().unwrap();
    let repository = fixture.path().join("repository");
    let source = fixture.path().join("source");
    let cache = fixture.path().join("catalog");
    fs::create_dir_all(source.join("wide")).unwrap();
    for number in 0..300 {
        fs::write(source.join(format!("wide/item-{number:03}")), b"payload").unwrap();
    }
    let storage = Storage::local(&repository).unwrap();
    let snapshot = backup(
        BackupRequest::new(storage.clone(), &source)
            .with_source_cache_directory(fixture.path().join("source-cache")),
    )
    .await
    .unwrap()
    .snapshot_id;

    let mut catalog = HistoricalCatalog::open(storage.clone(), &cache)
        .await
        .unwrap();
    let batch = NonZeroUsize::MIN;
    assert_eq!(catalog.coverage().indexed_generation, 0);
    assert_eq!(catalog.coverage().committed_generation, 1);
    assert!(catalog.coverage().is_partial());
    assert!(catalog.catch_up(batch).await.unwrap().is_partial());
    assert!(catalog.revisions("wide/item-099").unwrap().is_empty());
    drop(catalog);

    fs::remove_dir_all(&source).unwrap();
    let mut catalog = HistoricalCatalog::open(storage, &cache).await.unwrap();
    let mut additional_batches = 0;
    while catalog.catch_up(batch).await.unwrap().is_partial() {
        additional_batches += 1;
        assert!(additional_batches < 50, "catalog made no forward progress");
    }
    assert_eq!(catalog.coverage().indexed_generation, 1);
    for number in 0..300 {
        let path = format!("wide/item-{number:03}");
        let revision = &catalog.revisions(&path).unwrap()[0];
        assert_eq!(revision.restore.snapshot_id, snapshot);
        assert_eq!(revision.restore.path, Path::new(&path));
    }
}

#[tokio::test]
async fn pages_follow_the_same_literal_order_for_wide_snapshot_directories_and_history() {
    use gib_core::list_directory_page;
    use std::num::NonZeroUsize;
    use std::path::PathBuf;

    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let storage = Storage::local(fixture.path().join("repository")).unwrap();
    fs::create_dir_all(source.join("wide")).unwrap();
    let mut expected = Vec::new();
    for number in 0..300 {
        let path = PathBuf::from(format!("wide/item-{number:03}"));
        fs::write(source.join(&path), b"payload").unwrap();
        expected.push(path);
    }
    let snapshot = backup(
        BackupRequest::new(storage.clone(), &source)
            .with_source_cache_directory(fixture.path().join("source-cache")),
    )
    .await
    .unwrap()
    .snapshot_id;
    let catalog = HistoricalCatalog::rebuild(storage.clone()).await.unwrap();
    let limit = NonZeroUsize::new(37).unwrap();
    let mut cursor = None;
    let mut actual = Vec::new();
    loop {
        let page = list_directory_page(
            storage.clone(),
            &snapshot.to_string(),
            "wide",
            cursor.as_deref(),
            limit,
        )
        .await
        .unwrap();
        let paths = catalog
            .paths_page("wide", cursor.as_deref(), limit)
            .unwrap();
        assert_eq!(page.snapshot_id, snapshot);
        assert_eq!(
            page.entries
                .into_iter()
                .map(|entry| entry.path)
                .collect::<Vec<_>>(),
            paths.entries
        );
        assert_eq!(page.next, paths.next);
        actual.extend(paths.entries);
        cursor = page.next;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn a_removed_snapshot_reference_moves_to_the_surviving_part_of_its_revision() {
    use sha2::{Digest, Sha256};
    use std::num::NonZeroUsize;

    let fixture = tempfile::tempdir().unwrap();
    let repository = fixture.path().join("repository");
    let storage = Storage::local(&repository).unwrap();
    let source = fixture.path().join("source");
    let other = fixture.path().join("other");
    let target = fixture.path().join("target");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&other).unwrap();
    fs::write(source.join("record"), b"original").unwrap();
    let request = |source: &Path| {
        BackupRequest::new(storage.clone(), source)
            .with_source_cache_directory(fixture.path().join("source-cache"))
    };
    let first = backup(request(&source)).await.unwrap().snapshot_id;
    let second = backup(request(&source)).await.unwrap().snapshot_id;
    let absent = backup(request(&other)).await.unwrap().snapshot_id;
    let mut catalog = HistoricalCatalog::open(storage.clone(), fixture.path().join("catalog"))
        .await
        .unwrap();
    while catalog
        .catch_up(NonZeroUsize::MIN)
        .await
        .unwrap()
        .is_partial()
    {}
    assert_eq!(
        catalog.revisions("record").unwrap()[0].restore.snapshot_id,
        second
    );

    // The fixture publishes a retained inventory without adding a deletion command.
    let head = repository.join("generation-00000000000000000003");
    let old = fs::read(&head).unwrap();
    let mut generation: serde_json::Value = serde_json::from_slice(&old[32..]).unwrap();
    let remove = |generation: &mut serde_json::Value, ids: &[gib_core::SnapshotId]| {
        generation["removed_snapshots"] = serde_json::to_value(ids).unwrap();
        let payload = serde_json::to_vec(generation).unwrap();
        fs::write(
            &head,
            [Sha256::digest(&payload).as_slice(), &payload].concat(),
        )
        .unwrap();
    };
    remove(&mut generation, &[second]);
    catalog.refresh().await.unwrap();
    assert_eq!(catalog.snapshots(), &[first, absent]);
    let revision = &catalog.revisions("record").unwrap()[0];
    assert_eq!(revision.restore.snapshot_id, first);
    let removed = restore(RestoreRequest::new(
        storage.clone(),
        second.to_string(),
        &target,
    ))
    .await;
    assert_eq!(removed.unwrap_err().code(), "snapshot_not_found");
    restore(
        RestoreRequest::new(storage.clone(), first.to_string(), &target)
            .only(&revision.restore.path),
    )
    .await
    .unwrap();
    assert_eq!(fs::read(target.join("record")).unwrap(), b"original");

    remove(&mut generation, &[first, second]);
    catalog.refresh().await.unwrap();
    assert!(catalog.revisions("record").unwrap().is_empty());
    assert!(
        catalog
            .paths_page("", None, NonZeroUsize::MIN)
            .unwrap()
            .entries
            .is_empty()
    );
    assert_eq!(catalog.snapshots(), &[absent]);
}

#[tokio::test]
async fn corrupted_cache_and_deltas_rebuild_from_trees_without_packs() {
    use std::num::NonZeroUsize;
    use std::process::Command;

    let fixture = tempfile::tempdir().unwrap();
    let repository = fixture.path().join("repository");
    let cache = fixture.path().join("catalog");
    let source = fixture.path().join("source");
    let another_origin = fixture.path().join("other");
    let target = fixture.path().join("target");
    let storage = Storage::local(&repository).unwrap();
    fs::create_dir_all(source.join("wide")).unwrap();
    fs::create_dir(&another_origin).unwrap();
    for index in 0..300 {
        fs::write(source.join(format!("wide/item-{index:03}")), b"original").unwrap();
    }
    let request = |source: &Path| {
        BackupRequest::new(storage.clone(), source)
            .with_source_cache_directory(fixture.path().join("source-cache"))
    };
    let first = backup(request(&source)).await.unwrap().snapshot_id;
    let old_changes = object_names(&repository, "changes-");
    let mut catalog = HistoricalCatalog::open(storage.clone(), &cache)
        .await
        .unwrap();
    while catalog
        .catch_up(NonZeroUsize::MIN)
        .await
        .unwrap()
        .is_partial()
    {}
    fs::write(another_origin.join("wide"), b"replacement").unwrap();
    let second = backup(request(&another_origin)).await.unwrap().snapshot_id;
    assert!(
        catalog
            .catch_up(NonZeroUsize::MIN)
            .await
            .unwrap()
            .is_partial()
    );
    assert_eq!(
        catalog.revisions("wide/item-000").unwrap()[0]
            .restore
            .snapshot_id,
        first
    );
    assert_eq!(catalog.coverage().indexed_generation, 1);
    drop(catalog);

    let verified = restore(
        RestoreRequest::new(storage.clone(), first.to_string(), &target).only("wide/item-000"),
    )
    .await
    .unwrap();
    assert_eq!(verified.snapshot_id, first);
    let latest = list_directory(storage.clone(), &second.to_string(), "")
        .await
        .unwrap();
    assert_eq!(latest.entries.len(), 1);
    assert_eq!(latest.entries[0].entry_type, gib_core::PathEntryType::File);
    let original = list_directory(storage, &first.to_string(), "wide")
        .await
        .unwrap();
    assert_eq!(original.entries.len(), 300);

    let new_changes = object_names(&repository, "changes-");
    let change = new_changes.difference(&old_changes).next().unwrap();
    fs::write(repository.join(change), b"bad checksum").unwrap();
    for pack in object_names(&repository, "pack-") {
        fs::remove_file(repository.join(pack)).unwrap();
    }
    fs::remove_dir_all(&source).unwrap();
    fs::remove_dir_all(&another_origin).unwrap();

    let resume = |mode: &str| {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "catalog_recovery_process", "--nocapture"])
            .env("GIB_TEST_CATALOG_REPOSITORY", &repository)
            .env("GIB_TEST_CATALOG_CACHE", &cache)
            .env("GIB_TEST_CATALOG_MODE", mode)
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
    };
    resume("continue");
    let database = object_names(&cache, "catalog-v1-")
        .into_iter()
        .find(|name| name.ends_with(".sqlite3"))
        .unwrap();
    fs::write(cache.join(database), b"unreadable index").unwrap();
    resume("rebuild");
}

fn object_names(directory: &Path, prefix: &str) -> std::collections::BTreeSet<String> {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with(prefix))
        .collect()
}

#[tokio::test]
async fn catalog_recovery_process() {
    use std::num::NonZeroUsize;

    let Some(repository) = std::env::var_os("GIB_TEST_CATALOG_REPOSITORY") else {
        return;
    };
    let cache = std::env::var_os("GIB_TEST_CATALOG_CACHE").unwrap();
    let mode = std::env::var("GIB_TEST_CATALOG_MODE").unwrap();
    let storage = Storage::local(repository).unwrap();
    let mut catalog = HistoricalCatalog::open(storage.clone(), cache)
        .await
        .unwrap();
    assert_eq!(
        catalog.coverage().indexed_generation,
        u64::from(mode == "continue")
    );
    assert_eq!(catalog.coverage().committed_generation, 2);
    while catalog
        .catch_up(NonZeroUsize::MIN)
        .await
        .unwrap()
        .is_partial()
    {}
    let [first, second] = catalog.snapshots() else {
        panic!("expected both snapshots");
    };
    let former = list_directory(storage, &first.to_string(), "wide")
        .await
        .unwrap();
    for entry in former.entries {
        let revisions = catalog.revisions(&entry.path).unwrap();
        assert_eq!(revisions.len(), 1);
        assert_eq!(revisions[0].entry_type, entry.entry_type);
        assert_eq!(revisions[0].restore.snapshot_id, *first);
    }
    let wide = catalog
        .revisions_page("wide", None, NonZeroUsize::MIN)
        .unwrap();
    let next = catalog
        .revisions_page("wide", wide.next, NonZeroUsize::MIN)
        .unwrap();
    assert_eq!(
        wide.entries[0].entry_type,
        gib_core::PathEntryType::Directory
    );
    assert_eq!(next.entries[0].entry_type, gib_core::PathEntryType::File);
    assert_eq!(next.entries[0].restore.snapshot_id, *second);
    assert!(next.next.is_none());
}
