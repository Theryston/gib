use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use super::format::Tree;
use super::native::{EntryMetadata, Permissions, Timestamp};
use super::{BackupCancellation, pending, publication, source};
use super::{BackupOperationId, BackupPhase, BackupProgress, BackupTuning, Progress, Provenance};
use super::{RestoreRequest, restore};
use crate::{Repository, Storage};

async fn commit_fixture(source_path: &Path, storage: &Storage, configure: impl FnOnce(&mut Tree)) {
    let root = source::resolve_root(storage, source_path).unwrap();
    let repository = Repository::init(storage.clone()).await.unwrap();
    let operation = BackupOperationId(uuid::Uuid::nil());
    let cancellation = BackupCancellation::default();
    let limits = BackupTuning::default().limits(false).unwrap();
    let mut captured = source::capture(
        &root,
        source::ScanOptions {
            exclusions: &BTreeSet::new(),
            local_storage_roots: &[],
            cache_directory: None,
            reuse_cache: false,
            repository_id: repository.id(),
            predecessor: None,
            fallback_reuse: None,
            encryption: None,
            limits,
            cancellation: &cancellation,
            operation_id: operation,
            pending_files: Default::default(),
            report: None,
        },
        |_| panic!("fixture exceeds one backup window"),
    )
    .unwrap();
    configure(&mut captured.tree);
    let mut progress = Progress {
        report: |_| {},
        emitted: Instant::now(),
        live_emitted: Instant::now(),
        event: BackupProgress {
            operation_id: operation,
            phase: BackupPhase::Publishing,
            file_count: captured.file_count,
            logical_bytes: captured.logical_bytes,
            uploaded_bytes: 0,
            source_bytes_read: captured.source_bytes_read,
            stored_work_bytes: 0,
            total_work_bytes: captured.pack.work_bytes(),
            activity_only: false,
        },
    };
    let mut work = pending::Work::new(storage, operation);
    let mut writer = super::pack::PackWriter::new(
        storage,
        None,
        Default::default(),
        false,
        limits,
        &cancellation,
        operation,
        &mut work,
    )
    .unwrap();
    captured.pack.seal(&mut writer, |_, _| {}).await.unwrap();
    let (records, transfer, index) = writer.finish();
    publication::publish(
        storage,
        repository.id(),
        None,
        None,
        captured,
        Provenance {
            operation,
            author: None,
            message: None,
        },
        &mut progress,
        &mut work,
        index,
        records,
        transfer,
        &cancellation,
        Default::default(),
    )
    .await
    .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn restores_windows_and_legacy_file_permissions_under_unix() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let target = fixture.path().join("target");
    let storage = Storage::local(fixture.path().join("repository")).unwrap();
    fs::create_dir(&source).unwrap();
    let entries = [
        (
            "writable",
            Permissions::Windows {
                readonly: false,
                executable: false,
            },
            0o644,
        ),
        (
            "readonly",
            Permissions::Windows {
                readonly: true,
                executable: false,
            },
            0o444,
        ),
        (
            "writable-script",
            Permissions::Windows {
                readonly: false,
                executable: true,
            },
            0o755,
        ),
        (
            "readonly-script",
            Permissions::Windows {
                readonly: true,
                executable: true,
            },
            0o555,
        ),
        ("legacy", Permissions::Legacy(0o751), 0o751),
    ];
    for (path, _, _) in entries {
        fs::write(source.join(path), b"portable").unwrap();
    }
    let timestamp = Timestamp {
        seconds: 1_650_000_000,
        nanos: 614,
    };
    commit_fixture(&source, &storage, |tree| {
        for entry in &mut tree.entries {
            let path = entry.path.to_path().unwrap();
            let (_, permissions, _) = entries
                .iter()
                .find(|(name, _, _)| path == Path::new(name))
                .unwrap();
            entry.metadata = EntryMetadata {
                permissions: Some(*permissions),
                modified: Some(timestamp),
            };
        }
    })
    .await;

    let outcome = restore(RestoreRequest::new(storage, "latest", &target))
        .await
        .unwrap();
    assert!(outcome.failures.is_empty(), "{outcome:?}");
    assert!(outcome.warnings.is_empty(), "{outcome:?}");
    for (name, _, mode) in entries {
        let path = target.join(name);
        assert_eq!(fs::read(&path).unwrap(), b"portable");
        let metadata = fs::metadata(path).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o777, mode);
        assert_eq!(
            metadata.modified().unwrap(),
            SystemTime::UNIX_EPOCH + Duration::new(1_650_000_000, 614)
        );
    }
}

#[cfg(windows)]
#[tokio::test]
async fn restores_unix_and_legacy_permissions_and_reports_windows_timestamp_precision() {
    use super::RestoreWarningKind;

    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let target = fixture.path().join("target");
    let storage = Storage::local(fixture.path().join("repository")).unwrap();
    fs::create_dir(&source).unwrap();
    fs::write(source.join("unix"), b"writable").unwrap();
    fs::write(source.join("legacy"), b"read-only").unwrap();
    commit_fixture(&source, &storage, |tree| {
        for entry in &mut tree.entries {
            entry.metadata = EntryMetadata {
                permissions: Some(if entry.path.to_path().unwrap() == Path::new("unix") {
                    Permissions::Unix(0o020)
                } else {
                    Permissions::Legacy(0o551)
                }),
                modified: Some(Timestamp {
                    seconds: 1_650_000_000,
                    nanos: 614,
                }),
            };
        }
    })
    .await;

    let outcome = restore(RestoreRequest::new(storage, "latest", &target))
        .await
        .unwrap();
    assert!(outcome.failures.is_empty(), "{outcome:?}");
    for (name, readonly) in [("unix", false), ("legacy", true)] {
        let path = target.join(name);
        let metadata = fs::metadata(&path).unwrap();
        assert_eq!(metadata.permissions().readonly(), readonly);
        assert_eq!(
            metadata.modified().unwrap(),
            SystemTime::UNIX_EPOCH + Duration::new(1_650_000_000, 600)
        );
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.path == Path::new(name)
                    && warning.kind == RestoreWarningKind::ReadonlyProjection)
        );
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.path == Path::new(name)
                    && warning.kind
                        == RestoreWarningKind::TimestampPrecision {
                            precision_nanos: 100
                        })
        );
        if readonly {
            let mut permissions = metadata.permissions();
            permissions.set_readonly(false);
            fs::set_permissions(path, permissions).unwrap();
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn invalid_metadata_preserves_the_existing_file_and_installed_children() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let target = fixture.path().join("target");
    let storage = Storage::local(fixture.path().join("repository")).unwrap();
    fs::create_dir_all(source.join("group")).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(source.join("group/child"), b"child bytes").unwrap();
    fs::write(source.join("report"), b"replacement").unwrap();
    fs::write(target.join("report"), b"original only").unwrap();
    fs::set_permissions(target.join("report"), fs::Permissions::from_mode(0o444)).unwrap();
    commit_fixture(&source, &storage, |tree| {
        for entry in &mut tree.entries {
            let path = entry.path.to_path().unwrap();
            if path == Path::new("report") {
                entry.metadata.modified = Some(Timestamp {
                    seconds: 1_650_000_000,
                    nanos: 1_000_000_000,
                });
            }
            if path == Path::new("group") {
                entry.metadata.permissions = Some(Permissions::Unix(0o1000));
            }
        }
    })
    .await;

    let outcome = restore(RestoreRequest::new(storage, "latest", &target).with_overwrite())
        .await
        .unwrap();
    assert_eq!(outcome.restored_paths, [Path::new("group/child")]);
    assert_eq!(outcome.failures.len(), 2, "{outcome:?}");
    assert_eq!(outcome.failures[0].path, Path::new("report"));
    assert_eq!(outcome.failures[1].path, Path::new("group"));
    assert_eq!(fs::read(target.join("report")).unwrap(), b"original only");
    assert_eq!(
        fs::metadata(target.join("report"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o444
    );
    assert_eq!(
        fs::read(target.join("group/child")).unwrap(),
        b"child bytes"
    );
    assert_eq!(fs::read_dir(target).unwrap().count(), 2);
}
