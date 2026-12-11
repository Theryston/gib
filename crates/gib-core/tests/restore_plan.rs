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

#[cfg(unix)]
#[tokio::test]
async fn restores_each_reviewed_hardlink_name_without_updating_unselected_names() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let target = temp.path().join("target");
    let storage = Storage::local(temp.path().join("repository")).unwrap();
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(source.join("a"), b"saved first").unwrap();
    fs::write(source.join("b"), b"old contents").unwrap();
    fs::set_permissions(source.join("b"), fs::Permissions::from_mode(0o600)).unwrap();

    fs::write(target.join("a"), b"old contents").unwrap();
    fs::set_permissions(target.join("a"), fs::Permissions::from_mode(0o644)).unwrap();
    fs::hard_link(target.join("a"), target.join("b")).unwrap();
    fs::hard_link(target.join("a"), target.join("unselected")).unwrap();

    backup(BackupRequest::new(storage.clone(), &source))
        .await
        .unwrap();
    let plan = plan_restore(RestoreRequest::new(storage, "latest", &target))
        .await
        .unwrap();
    assert_eq!(plan.collisions().len(), 2);
    let outcome = plan.with_overwrite().execute().await.unwrap();
    assert!(outcome.failures.is_empty(), "{outcome:?}");
    assert_eq!(outcome.file_count, 2);
    assert_eq!(fs::read(target.join("a")).unwrap(), b"saved first");
    assert_eq!(fs::read(target.join("b")).unwrap(), b"old contents");
    assert_eq!(
        fs::metadata(target.join("b")).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::read(target.join("unselected")).unwrap(),
        b"old contents"
    );
    assert_eq!(
        fs::metadata(target.join("unselected"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
}

#[tokio::test]
async fn canceling_restore_preserves_unstarted_entries_and_reports_installed_files() {
    use std::ops::ControlFlow;
    use std::path::Path;

    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let target = temp.path().join("target");
    let untouched = temp.path().join("untouched");
    let storage = Storage::local(temp.path().join("repository")).unwrap();
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(source.join("a"), b"saved first").unwrap();
    fs::write(source.join("b"), b"saved second").unwrap();
    fs::write(target.join("a"), b"original first").unwrap();
    fs::write(target.join("b"), b"original second").unwrap();
    let snapshot = backup(BackupRequest::new(storage.clone(), &source))
        .await
        .unwrap();

    let plan = plan_restore(RestoreRequest::new(storage.clone(), "latest", &untouched))
        .await
        .unwrap();
    let canceled = plan
        .execute_with_progress(|_| ControlFlow::Break(()))
        .await
        .unwrap();
    assert!(canceled.canceled);
    assert!(canceled.restored_paths.is_empty());
    assert!(!untouched.exists());

    let plan = plan_restore(RestoreRequest::new(storage, "latest", &target))
        .await
        .unwrap();
    let canceled = plan
        .with_overwrite()
        .execute_with_progress(|event| {
            if event.path == Some(Path::new("b")) {
                assert_eq!(event.file_count, 1);
                assert_eq!(fs::read(target.join("a")).unwrap(), b"saved first");
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .await
        .unwrap();
    assert!(canceled.canceled);
    assert_eq!(canceled.snapshot_id, snapshot.snapshot_id);
    assert_eq!(canceled.restored_paths, &[Path::new("a")]);
    assert_eq!(canceled.file_count, 1);
    assert!(canceled.failures.is_empty());
    assert_eq!(fs::read(target.join("b")).unwrap(), b"original second");
}

#[cfg(unix)]
#[tokio::test]
async fn cancellation_reports_a_created_directory_before_its_saved_mode_is_applied() {
    use gib_core::RestorePhase;
    use std::ops::ControlFlow;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let target = temp.path().join("target");
    let storage = Storage::local(temp.path().join("repository")).unwrap();
    fs::create_dir_all(source.join("created")).unwrap();
    fs::create_dir(source.join("existing")).unwrap();
    fs::create_dir_all(target.join("existing")).unwrap();
    for name in ["created", "existing"] {
        fs::set_permissions(source.join(name), fs::Permissions::from_mode(0o555)).unwrap();
    }
    fs::set_permissions(target.join("existing"), fs::Permissions::from_mode(0o700)).unwrap();
    backup(BackupRequest::new(storage.clone(), &source))
        .await
        .unwrap();

    let plan = plan_restore(RestoreRequest::new(storage, "latest", &target))
        .await
        .unwrap()
        .with_overwrite();
    let mut initial_mode = None;
    let result = plan
        .execute_with_progress(|event| {
            if event.phase == RestorePhase::DirectoryMetadata {
                initial_mode = Some(
                    fs::metadata(target.join("created"))
                        .unwrap()
                        .permissions()
                        .mode(),
                );
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .await
        .unwrap();

    assert!(result.canceled);
    assert_eq!(result.created_directories, &[Path::new("created")]);
    assert!(result.restored_paths.is_empty());
    assert!(result.unchanged_paths.is_empty());
    assert_eq!(
        fs::metadata(target.join("created"))
            .unwrap()
            .permissions()
            .mode(),
        initial_mode.unwrap()
    );
    assert_eq!(
        fs::metadata(target.join("existing"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
}

#[tokio::test]
async fn cancellation_reports_implicit_directories_created_for_unstarted_files() {
    use gib_core::RestorePhase;
    use std::ops::ControlFlow;
    use std::path::Path;

    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let target = temp.path().join("target");
    let storage = Storage::local(temp.path().join("repository")).unwrap();
    fs::create_dir_all(source.join("parent/child")).unwrap();
    fs::write(source.join("parent/child/file"), b"saved bytes").unwrap();
    backup(BackupRequest::new(storage.clone(), &source))
        .await
        .unwrap();

    let plan =
        plan_restore(RestoreRequest::new(storage, "latest", &target).only("parent/child/file"))
            .await
            .unwrap();
    let result = plan
        .execute_with_progress(|event| {
            if event.phase == RestorePhase::File {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .await
        .unwrap();

    assert!(result.canceled);
    assert_eq!(
        result.created_directories,
        &[Path::new("parent"), Path::new("parent/child")]
    );
    assert!(result.restored_paths.is_empty());
    assert!(target.join("parent/child").is_dir());
    assert!(!target.join("parent/child/file").exists());
}
