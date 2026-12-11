use std::fs;

use gib_core::{BackupRequest, RestoreRequest, Storage, backup, plan_restore};

#[tokio::test]
async fn reviewing_a_restore_pins_the_snapshot_and_rejects_destination_drift() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let target = temp.path().join("target");
    let storage = Storage::local(temp.path().join("repository")).unwrap();
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&target).unwrap();
    fs::write(source.join("replace"), "saved bytes").unwrap();
    fs::write(source.join("new"), "another file").unwrap();
    fs::write(target.join("replace"), "current bytes").unwrap();
    let snapshot = backup(BackupRequest::new(storage.clone(), &source))
        .await
        .unwrap();

    let reviewed = plan_restore(RestoreRequest::new(storage.clone(), "latest", &target))
        .await
        .unwrap();
    assert_eq!(reviewed.snapshot_id(), snapshot.snapshot_id);
    assert_eq!(
        reviewed.collisions(),
        &[std::path::PathBuf::from("replace")]
    );
    assert_eq!(
        fs::read_to_string(target.join("replace")).unwrap(),
        "current bytes"
    );
    assert!(!target.join("new").exists());

    fs::write(target.join("replace"), "changed after review").unwrap();
    assert!(reviewed.with_overwrite().execute().await.is_err());
    assert!(!target.join("new").exists());
    assert_eq!(
        fs::read_to_string(target.join("replace")).unwrap(),
        "changed after review"
    );

    let reviewed = plan_restore(RestoreRequest::new(storage.clone(), "latest", &target))
        .await
        .unwrap();
    fs::write(source.join("replace"), "newer snapshot").unwrap();
    backup(BackupRequest::new(storage, &source)).await.unwrap();
    let restored = reviewed.with_overwrite().execute().await.unwrap();
    assert_eq!(restored.snapshot_id, snapshot.snapshot_id);
    assert_eq!(
        fs::read_to_string(target.join("replace")).unwrap(),
        "saved bytes"
    );
}
