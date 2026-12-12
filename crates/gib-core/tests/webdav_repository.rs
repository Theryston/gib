#![cfg(feature = "webdav")]

use std::fs;

use gib_core::storage::{StorageRegistration, StorageSettings, ValidatedStorage, WebDavSettings};
use gib_core::{Repository, RepositoryError};

#[path = "support/webdav.rs"]
mod webdav;
use webdav::{PASSWORD, Reply, Server, USERNAME, collection_xml};

#[path = "support/webdav_snapshots.rs"]
mod webdav_snapshots;
use webdav_snapshots::SnapshotEndpoint;

#[tokio::test]
async fn read_only_validation_leaves_a_missing_collection_untouched() {
    let server = Server::start(|request| {
        assert_eq!(request.method, "PROPFIND");
        Reply::new("404 Not Found", [])
    });
    let settings = WebDavSettings::new(&server.url("/missing/"), USERNAME, PASSWORD).unwrap();
    assert!(ValidatedStorage::webdav(settings).await.is_err());
    assert_eq!(server.stop().len(), 1);
}

#[tokio::test]
async fn initializes_and_reopens_independent_repositories_under_a_webdav_collection() {
    let source = tempfile::tempdir().unwrap();
    let source_file = source.path().join("source.txt");
    fs::write(&source_file, "original source").unwrap();

    let endpoint = SnapshotEndpoint::start("/vault/");
    let server = endpoint.server;
    let root = server.url("/vault/");
    let settings = WebDavSettings::new(&root, USERNAME, PASSWORD).unwrap();
    let registration =
        StorageRegistration::from_config("Casa", StorageSettings::WebDav(settings)).unwrap();
    let reports = registration.repository_storage("reports #1").unwrap();
    let photos = registration.repository_storage("photos").unwrap();

    assert_eq!(reports.location(), server.url("/vault/reports%20%231/"));
    assert!(matches!(
        Repository::open(reports.clone()).await,
        Err(RepositoryError::NotInitialized { .. })
    ));
    let (first, second) = tokio::join!(
        Repository::init(reports.clone()),
        Repository::init(reports.clone()),
    );
    let reports_id = first.unwrap().id();
    assert_eq!(second.unwrap().id(), reports_id);
    let photos_id = Repository::init(photos.clone()).await.unwrap().id();

    assert_ne!(reports_id, photos_id);
    assert_eq!(Repository::open(reports).await.unwrap().id(), reports_id);
    assert_eq!(Repository::open(photos).await.unwrap().id(), photos_id);
    assert_eq!(fs::read_to_string(source_file).unwrap(), "original source");
    let requests = server.stop();
    assert!(
        requests
            .iter()
            .filter(|request| request.method == "MOVE")
            .all(|request| { request.path.starts_with("/vault/.gib-staging/") })
    );
    let state = endpoint.state.lock().unwrap();
    assert_eq!(
        state.objects.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "/vault/photos/.gib-repository",
            "/vault/reports%20%231/.gib-repository"
        ],
    );
}

#[tokio::test]
async fn rejects_backup_and_direct_initialization_on_an_unverified_webdav_provider() {
    let server = Server::start(|request| match request.method.as_str() {
        "PROPFIND" => Reply::new("207 Multi-Status", collection_xml(&request.path)),
        "OPTIONS" => Reply::new("200 OK", []),
        "GET" => Reply::new("404 Not Found", []),
        _ => panic!("incompatible provider received a write: {request:?}"),
    });
    let registration = StorageRegistration::from_config(
        "Casa",
        StorageSettings::WebDav(
            WebDavSettings::new(&server.url("/vault/"), USERNAME, PASSWORD).unwrap(),
        ),
    )
    .unwrap();
    let storage = registration.repository_storage("reports").unwrap();
    let source = tempfile::tempdir().unwrap();
    fs::write(source.path().join("report"), "a report").unwrap();

    let failure = gib_core::backup(gib_core::BackupRequest::new(storage.clone(), source.path()))
        .await
        .unwrap_err();
    assert_eq!(failure.code(), "storage_publication_unverified");
    assert!(Repository::init(storage.clone()).await.is_err());
    assert!(matches!(
        Repository::open(storage).await,
        Err(RepositoryError::NotInitialized { .. })
    ));
    assert!(
        server
            .stop()
            .iter()
            .all(|request| { matches!(request.method.as_str(), "PROPFIND" | "OPTIONS" | "GET") })
    );
}

#[tokio::test]
async fn restores_verified_webdav_pack_ranges_through_public_core() {
    let endpoint = SnapshotEndpoint::start("/vault/with%20space/");
    let storage = snapshot_storage(&endpoint.server, "/vault/with%20space/");
    let source = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    fs::write(source.path().join("report"), b"the report\x00\xff").unwrap();
    fs::write(source.path().join("other"), b"another file").unwrap();
    let outcome = gib_core::backup(gib_core::BackupRequest::new(storage.clone(), source.path()))
        .await
        .unwrap();

    let restored = gib_core::restore(
        gib_core::RestoreRequest::new(storage, "latest", target.path()).only("report"),
    )
    .await
    .unwrap();
    assert_eq!(restored.snapshot_id, outcome.snapshot_id);
    assert_eq!(
        fs::read(target.path().join("report")).unwrap(),
        b"the report\x00\xff"
    );
    assert!(!target.path().join("other").exists());
    let state = endpoint.state.lock().unwrap();
    assert!(
        matches!(state.pack_requests.as_slice(), [Some(range)] if !range.starts_with("bytes=0-"))
    );
}

#[tokio::test]
async fn rejected_move_capability_leaves_the_previous_snapshot_recoverable() {
    let endpoint = SnapshotEndpoint::start("/vault/");
    let storage = snapshot_storage(&endpoint.server, "/vault/");
    let source = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    fs::write(source.path().join("report"), b"original report").unwrap();
    let first = gib_core::backup(gib_core::BackupRequest::new(storage.clone(), source.path()))
        .await
        .unwrap();
    let previous = endpoint.state.lock().unwrap().objects.clone();

    endpoint.state.lock().unwrap().overwrite = true;
    fs::write(source.path().join("report"), b"candidate report").unwrap();
    let failure = gib_core::backup(gib_core::BackupRequest::new(storage.clone(), source.path()))
        .await
        .unwrap_err();
    assert_eq!(failure.code(), "storage_publication_unverified");
    assert!(
        failure
            .to_string()
            .contains("exactly one winning staged MOVE")
    );
    assert_eq!(endpoint.state.lock().unwrap().objects, previous);

    let restored = gib_core::restore(gib_core::RestoreRequest::new(
        storage,
        "latest",
        target.path(),
    ))
    .await
    .unwrap();
    assert_eq!(restored.snapshot_id, first.snapshot_id);
    assert_eq!(
        fs::read(target.path().join("report")).unwrap(),
        b"original report"
    );
}

#[tokio::test]
async fn a_backup_rechecks_a_cached_collection_when_the_server_removes_it() {
    let endpoint = SnapshotEndpoint::start("/vault/");
    let storage = snapshot_storage(&endpoint.server, "/vault/");
    let source = tempfile::tempdir().unwrap();
    fs::write(source.path().join("report"), b"a report").unwrap();
    let request = || gib_core::BackupRequest::new(storage.clone(), source.path());
    let first = gib_core::backup(request()).await.unwrap();

    let pending = "/vault/work/pending/";
    {
        let mut endpoint = endpoint.state.lock().unwrap();
        assert!(
            !endpoint
                .objects
                .keys()
                .any(|name| name.starts_with(pending))
        );
        assert!(endpoint.collections.remove(pending));
    }

    let second = gib_core::backup(request()).await.unwrap();
    assert_ne!(first.snapshot_id, second.snapshot_id);
    assert_eq!(second.data_pack_bytes_uploaded, 0);
    assert!(second.cleanup_warnings.is_empty());
    let endpoint = endpoint.state.lock().unwrap();
    assert!(endpoint.collections.contains(pending));
    assert!(
        endpoint
            .objects
            .keys()
            .all(|name| !name.contains("/.gib-staging/"))
    );
}

#[tokio::test]
async fn a_rejected_move_source_must_survive_for_the_delayed_writer_probe() {
    let endpoint = SnapshotEndpoint::start("/vault/");
    let storage = snapshot_storage(&endpoint.server, "/vault/");
    let source = tempfile::tempdir().unwrap();
    fs::write(source.path().join("report"), b"a report").unwrap();
    let request = || gib_core::BackupRequest::new(storage.clone(), source.path());
    gib_core::backup(request()).await.unwrap();
    let previous = {
        let mut state = endpoint.state.lock().unwrap();
        state.consume_rejected_move_source = true;
        state.objects.clone()
    };

    let error = gib_core::backup(request()).await.unwrap_err();
    assert_eq!(error.code(), "storage_publication_unverified");
    assert!(error.to_string().contains("staged object did not match"));
    assert_eq!(endpoint.state.lock().unwrap().objects, previous);
}

fn snapshot_storage(server: &Server, root: &str) -> gib_core::Storage {
    StorageRegistration::from_config(
        "Casa",
        StorageSettings::WebDav(
            WebDavSettings::new(&server.url(root), USERNAME, PASSWORD).unwrap(),
        ),
    )
    .unwrap()
    .repository_storage("work")
    .unwrap()
}

#[tokio::test]
async fn backs_up_to_a_prepared_collection_when_mkcol_is_denied_on_it() {
    let endpoint = SnapshotEndpoint::start("/vault/");
    {
        let mut state = endpoint.state.lock().unwrap();
        state.collections.insert("/vault/work/".into());
        state.forbid_existing_mkcol = true;
    }
    let source = tempfile::tempdir().unwrap();
    fs::write(source.path().join("item"), "bytes").unwrap();
    let storage = snapshot_storage(&endpoint.server, "/vault/");
    let saved = gib_core::backup(gib_core::BackupRequest::new(storage, source.path()))
        .await
        .unwrap();
    assert_eq!(saved.file_count, 1);
}

#[tokio::test]
async fn streams_a_slow_range_ignoring_pack_once_per_restore_plan() {
    let endpoint = SnapshotEndpoint::start("/vault/");
    let storage = snapshot_storage(&endpoint.server, "/vault/");
    let source = tempfile::tempdir().unwrap();
    let full = tempfile::tempdir().unwrap();
    let selected = tempfile::tempdir().unwrap();
    fs::create_dir(source.path().join("reports")).unwrap();
    let payload = (0..256 * 1024)
        .scan(1u32, |state, _| {
            *state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            Some((*state >> 24) as u8)
        })
        .collect::<Vec<_>>();
    for name in ["reports/report", "reports/copy"] {
        fs::write(source.path().join(name), &payload).unwrap();
    }
    fs::write(source.path().join("other"), b"distinct data").unwrap();
    let tuning = gib_core::BackupTuning {
        chunk_size: 32 * 1024,
        compress: 0,
        memory_budget: 1024 * 1024,
        ..gib_core::BackupTuning::default()
    };
    gib_core::backup(
        gib_core::BackupRequest::new(storage.clone(), source.path()).with_tuning(tuning),
    )
    .await
    .unwrap();
    {
        let mut state = endpoint.state.lock().unwrap();
        state.ignore_ranges = true;
        state.slow_packs = true;
        state.pack_requests.clear();
        let pack = state
            .objects
            .iter()
            .find(|(key, _)| key.contains("/pack-"))
            .unwrap()
            .1;
        assert!(pack.len() > 128 * 1024);
    }

    let restored = gib_core::restore(gib_core::RestoreRequest::new(
        storage.clone(),
        "latest",
        full.path(),
    ))
    .await
    .unwrap();
    assert_eq!(restored.file_count, 3);
    for name in ["reports/report", "reports/copy"] {
        assert_eq!(fs::read(full.path().join(name)).unwrap(), payload);
    }
    assert_eq!(
        fs::read(full.path().join("other")).unwrap(),
        b"distinct data"
    );
    assert!(matches!(
        endpoint.state.lock().unwrap().pack_requests.as_slice(),
        [Some(_)]
    ));
    assert_eq!(fs::read_dir(full.path()).unwrap().count(), 2);

    let restored = gib_core::restore(
        gib_core::RestoreRequest::new(storage, "latest", selected.path()).only("reports"),
    )
    .await
    .unwrap();
    assert_eq!(restored.file_count, 2);
    assert_eq!(
        fs::read(selected.path().join("reports/copy")).unwrap(),
        payload
    );
    assert_eq!(
        fs::read(selected.path().join("reports/report")).unwrap(),
        payload
    );
    assert!(!selected.path().join("other").exists());
    assert!(matches!(
        endpoint.state.lock().unwrap().pack_requests.as_slice(),
        [Some(_), Some(_)]
    ));
    assert_eq!(fs::read_dir(selected.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn declines_to_install_a_file_from_a_corrupt_webdav_fallback_pack() {
    let endpoint = SnapshotEndpoint::start("/vault/");
    let storage = snapshot_storage(&endpoint.server, "/vault/");
    let source = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    fs::write(source.path().join("report"), b"expected report").unwrap();
    fs::write(source.path().join("copy"), b"expected report").unwrap();
    gib_core::backup(gib_core::BackupRequest::new(storage.clone(), source.path()))
        .await
        .unwrap();
    {
        let mut state = endpoint.state.lock().unwrap();
        state.ignore_ranges = true;
        state.corrupt_pack = true;
    }
    let restored = gib_core::restore(gib_core::RestoreRequest::new(
        storage,
        "latest",
        target.path(),
    ))
    .await
    .unwrap();
    assert_eq!(restored.failures.len(), 2);
    assert!(
        restored
            .failures
            .iter()
            .all(|failure| failure.error.to_string().contains("checksum mismatch"))
    );
    assert!(matches!(
        endpoint.state.lock().unwrap().pack_requests.as_slice(),
        [Some(_)]
    ));
    assert_eq!(fs::read_dir(target.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn resumes_a_pending_webdav_backup_and_cleans_up_its_checkpoint() {
    let endpoint = SnapshotEndpoint::start("/vault/");
    let storage = snapshot_storage(&endpoint.server, "/vault/");
    let source = tempfile::tempdir().unwrap();
    let report = source.path().join("report");
    fs::write(&report, b"checkpointed report").unwrap();
    let cancellation = gib_core::BackupCancellation::default();
    let result = gib_core::backup_with_progress(
        gib_core::BackupRequest::new(storage.clone(), source.path())
            .with_cancellation(cancellation.clone()),
        |progress| {
            if matches!(progress.phase, gib_core::BackupPhase::Publishing) {
                cancellation.cancel();
            }
        },
    )
    .await;
    let Err(gib_core::SnapshotError::BackupCanceled {
        operation_id: Some(operation_id),
    }) = result
    else {
        panic!("{result:?}");
    };

    let reopened = snapshot_storage(&endpoint.server, "/vault/");
    let pending = gib_core::pending_backups(reopened.clone()).await.unwrap();
    let [entry] = pending.entries.as_slice() else {
        panic!("{pending:?}");
    };
    assert_eq!(entry.operation_id, Some(operation_id));
    assert_eq!(entry.status, gib_core::PendingBackupStatus::Resumable);

    let before = endpoint.state.lock().unwrap().write_requests;
    let invalid_tunings = [
        (
            gib_core::BackupTuningOverrides {
                compress: Some(0),
                ..Default::default()
            },
            "conflicting_backup_option",
        ),
        (
            gib_core::BackupTuningOverrides {
                memory_budget: Some(1),
                ..Default::default()
            },
            "invalid_backup_tuning",
        ),
    ];
    for (tuning, code) in invalid_tunings {
        let error = gib_core::continue_backup(
            gib_core::ContinueBackupRequest::new(
                snapshot_storage(&endpoint.server, "/vault/"),
                operation_id.to_string(),
            )
            .with_tuning(tuning),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), code);
        assert_eq!(endpoint.state.lock().unwrap().write_requests, before);
    }

    let resumed = gib_core::continue_backup(gib_core::ContinueBackupRequest::new(
        reopened.clone(),
        &operation_id.to_string()[..12],
    ))
    .await
    .unwrap();
    assert_eq!(resumed.operation_id, operation_id);
    assert!(resumed.cleanup_warnings.is_empty());
    #[cfg(unix)]
    assert_eq!(resumed.source_bytes_read, 0);
    assert!(
        gib_core::pending_backups(reopened.clone())
            .await
            .unwrap()
            .entries
            .is_empty()
    );

    let target = tempfile::tempdir().unwrap();
    let restored = gib_core::restore(gib_core::RestoreRequest::new(
        reopened,
        "latest",
        target.path(),
    ))
    .await
    .unwrap();
    assert_eq!(restored.snapshot_id, resumed.snapshot_id);
    assert_eq!(
        fs::read(target.path().join("report")).unwrap(),
        b"checkpointed report"
    );
}

#[tokio::test]
async fn reconciles_a_lost_move_acknowledgment_and_rejects_a_stale_backup() {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    let endpoint = SnapshotEndpoint::start("/vault/");
    let storage = snapshot_storage(&endpoint.server, "/vault/");
    let source = tempfile::tempdir().unwrap();
    let report = source.path().join("report");
    fs::write(&report, b"original report").unwrap();
    let first = gib_core::backup(gib_core::BackupRequest::new(storage.clone(), source.path()))
        .await
        .unwrap();

    let stale_storage = snapshot_storage(&endpoint.server, "/vault/");
    let stale_source = tempfile::tempdir().unwrap();
    fs::write(stale_source.path().join("report"), b"stale report").unwrap();
    let (entered, ready) = mpsc::channel();
    let (release, proceed) = mpsc::channel();
    let stale = thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(gib_core::backup_with_progress(
            gib_core::BackupRequest::new(stale_storage, stale_source.path()),
            |event| {
                if matches!(event.phase, gib_core::BackupPhase::Publishing) {
                    entered.send(()).unwrap();
                    proceed.recv_timeout(Duration::from_secs(10)).unwrap();
                }
            },
        ))
    });
    ready.recv_timeout(Duration::from_secs(10)).unwrap();

    let previous = tempfile::tempdir().unwrap();
    let during = gib_core::restore(gib_core::RestoreRequest::new(
        storage.clone(),
        "latest",
        previous.path(),
    ))
    .await
    .unwrap();
    assert_eq!(during.snapshot_id, first.snapshot_id);
    assert_eq!(
        fs::read(previous.path().join("report")).unwrap(),
        b"original report"
    );

    {
        let mut state = endpoint.state.lock().unwrap();
        state.lose_generation_ack = true;
        state.lock_generation_once = true;
    }
    fs::write(&report, b"winning report").unwrap();
    let winner = gib_core::backup(gib_core::BackupRequest::new(storage.clone(), source.path()))
        .await
        .unwrap();
    release.send(()).unwrap();
    assert_eq!(
        stale.join().unwrap().unwrap_err().code(),
        "publication_conflict"
    );

    let latest = tempfile::tempdir().unwrap();
    let restored = gib_core::restore(gib_core::RestoreRequest::new(
        storage,
        "latest",
        latest.path(),
    ))
    .await
    .unwrap();
    assert_eq!(restored.snapshot_id, winner.snapshot_id);
    assert_eq!(
        fs::read(latest.path().join("report")).unwrap(),
        b"winning report"
    );
    let state = endpoint.state.lock().unwrap();
    assert_eq!(
        state
            .objects
            .keys()
            .filter(|path| path.contains("/generation-"))
            .count(),
        2
    );
    assert!(
        !state
            .objects
            .keys()
            .any(|path| path.contains("/.gib-staging/"))
    );
}
