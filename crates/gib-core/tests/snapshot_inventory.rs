#[path = "support/clear_snapshot.rs"]
mod clear_snapshot;

use std::fs;

use gib_core::{BackupRequest, Repository, Storage, backup};

#[tokio::test]
async fn records_creation_time_and_logical_bytes_for_reused_files_per_path() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("first"), b"same bytes").unwrap();
    fs::write(source.join("second"), b"same bytes").unwrap();
    let storage = Storage::local(fixture.path().join("repository")).unwrap();
    let request = || {
        BackupRequest::new(storage.clone(), &source)
            .with_source_cache_directory(fixture.path().join("source-cache"))
            .with_author("Inventory Author <hello@example.com>")
            .with_message("Inventory note")
    };

    backup(request()).await.unwrap();
    let before = std::time::SystemTime::now();
    let saved = backup(request()).await.unwrap();
    let after = std::time::SystemTime::now();
    assert_eq!(saved.reused_logical_bytes, 20);
    fs::remove_dir_all(source).unwrap();

    let repository = Repository::open(storage).await.unwrap();
    let snapshots = repository.snapshot_summaries().await.unwrap();
    let latest = &snapshots[0];
    assert_eq!(latest.id, saved.snapshot_id);
    assert_eq!(latest.comment.as_deref(), Some("Inventory note"));
    assert_eq!(
        latest.author.as_deref(),
        Some("Inventory Author <hello@example.com>")
    );
    assert_eq!(latest.logical_bytes, Some(20));
    let recorded: std::time::SystemTime = latest.created_at.unwrap().into();
    assert!((before..=after).contains(&recorded));
}

#[tokio::test]
async fn lists_mixed_retained_manifests_by_commit_order_without_reading_snapshot_trees() {
    use gib_core::RestoreSnapshot;
    use serde_json::json;

    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let root = fixture.path().join("repository");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("file"), b"contents").unwrap();
    let storage = Storage::local(&root).unwrap();
    let commit = || backup(BackupRequest::new(storage.clone(), &source));
    let legacy = commit().await.unwrap().snapshot_id;
    let future = commit().await.unwrap().snapshot_id;
    fs::remove_file(source.join("file")).unwrap();
    let empty = commit().await.unwrap().snapshot_id;
    let removed = commit().await.unwrap().snapshot_id;

    // Assemble a pre-metadata manifest, an out-of-order clock, and a retention update.
    clear_snapshot::edit_manifest(&root, 1, |manifest| {
        let fields = manifest.as_object_mut().unwrap();
        fields.remove("created_at");
        fields.remove("logical_bytes");
    });
    clear_snapshot::edit_manifest(&root, 2, |manifest| {
        manifest["created_at"] = json!("9999-01-01T00:00:00Z");
    });
    clear_snapshot::edit_generation(&root, 4, |generation| {
        generation["removed_snapshots"] = json!([removed]);
    });
    fs::remove_dir_all(source).unwrap();
    for file in fs::read_dir(&root).unwrap().map(Result::unwrap) {
        let name = file.file_name();
        let name = name.to_str().unwrap();
        if file.file_type().unwrap().is_file()
            && name != ".gib-repository"
            && !name.starts_with("generation-")
            && !name.starts_with("snapshot-")
        {
            fs::remove_file(file.path()).unwrap();
        }
    }

    let repository = Repository::open(storage.clone()).await.unwrap();
    let snapshots = repository.snapshot_summaries().await.unwrap();
    assert_eq!(
        snapshots.iter().map(|entry| entry.id).collect::<Vec<_>>(),
        [empty, future, legacy]
    );
    assert_eq!(snapshots[0].logical_bytes, Some(0));
    assert!(snapshots[0].created_at < snapshots[1].created_at);
    assert_eq!(snapshots[1].logical_bytes, Some(8));
    assert_eq!(snapshots[2].created_at, None);
    assert_eq!(snapshots[2].logical_bytes, None);
    assert_eq!(
        RestoreSnapshot::open(storage, "latest").await.unwrap().id(),
        snapshots[0].id,
    );
}
