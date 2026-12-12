use std::fs;
use std::path::Path;

use gib_core::{
    BackupRequest, BackupTuning, HistoricalCatalog, Repository, RepositoryAccess, RepositoryError,
    RestoreRequest, SnapshotError, Storage, backup, restore,
};

fn access() -> RepositoryAccess {
    RepositoryAccess::default().with_password(b"fixture-only password".to_vec())
}

fn object(root: &Path, prefix: &str) -> std::path::PathBuf {
    fs::read_dir(root)
        .unwrap()
        .map(Result::unwrap)
        .find(|entry| entry.file_name().to_string_lossy().starts_with(prefix))
        .expect("backup created the expected object")
        .path()
}

fn change_byte(path: &Path) {
    let mut bytes = fs::read(path).unwrap();
    *bytes.last_mut().unwrap() ^= 0x80;
    fs::write(path, bytes).unwrap();
}

#[tokio::test]
async fn opens_compatible_markers_and_keeps_the_first_policy() {
    let fixture = tempfile::tempdir().unwrap();
    let storage = Storage::local(fixture.path()).unwrap();
    let legacy_id = [
        0x67, 0xe5, 0x50, 0x44, 0x10, 0xb1, 0x42, 0x6f, 0x92, 0x47, 0xbb, 0x68, 0x0e, 0x5f, 0xe0,
        0xc8,
    ];
    let marker = fixture.path().join(".gib-repository");
    fs::write(
        &marker,
        [b"GIBREPO\0\x01\0\0\0".as_slice(), &legacy_id].concat(),
    )
    .unwrap();
    let encrypted = access().encrypt_on_creation();
    let first = Repository::init_with_access(storage.clone(), &encrypted)
        .await
        .unwrap();
    assert!(first.is_encrypted());
    assert_eq!(
        first.id().to_string(),
        "67e55044-10b1-426f-9247-bb680e5fe0c8"
    );
    assert!(matches!(
        Repository::init(storage.clone()).await,
        Err(RepositoryError::PasswordRequired { .. })
    ));
    let reopened = Repository::open_with_access(storage.clone(), &access())
        .await
        .unwrap();
    assert_eq!(reopened.id(), first.id());

    change_byte(&fixture.path().join(".gib-protection"));
    assert!(matches!(
        Repository::open_with_access(storage, &access()).await,
        Err(RepositoryError::AuthenticationFailed { .. })
    ));
}

#[tokio::test]
async fn a_concurrent_clear_and_encrypted_initializer_agree_on_one_policy() {
    let fixture = tempfile::tempdir().unwrap();
    let storage = Storage::local(fixture.path().join("repository")).unwrap();
    let encrypted = access().encrypt_on_creation();
    let (clear, protected) = tokio::join!(
        Repository::init(storage.clone()),
        Repository::init_with_access(storage.clone(), &encrypted),
    );
    match (clear, protected) {
        (Ok(clear), Err(RepositoryError::ProtectionConflict { .. })) => {
            assert!(!clear.is_encrypted());
            assert_eq!(Repository::open(storage).await.unwrap().id(), clear.id());
        }
        (Err(RepositoryError::PasswordRequired { .. }), Ok(protected)) => {
            assert!(protected.is_encrypted());
            assert_eq!(
                Repository::open_with_access(storage, &access())
                    .await
                    .unwrap()
                    .id(),
                protected.id()
            );
        }
        (clear, protected) => panic!("inconsistent policy: {clear:?}, {protected:?}"),
    }
}

#[tokio::test]
async fn rebuilds_encrypted_path_history_in_memory_and_rejects_tampered_ranges() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("repository");
    let source = fixture.path().join("source");
    let source_cache = fixture.path().join("source-cache");
    let history_cache = fixture.path().join("history-cache");
    fs::create_dir(&source).unwrap();
    let path = "previous-name";
    let payload = vec![b'q'; 512 * 1024];
    fs::write(source.join(path), &payload).unwrap();

    let storage = Storage::local(&root).unwrap();
    let first = backup(
        BackupRequest::new(storage.clone(), &source)
            .with_access(access().encrypt_on_creation())
            .with_source_cache_directory(&source_cache),
    )
    .await
    .unwrap();
    assert!(first.data_pack_bytes_uploaded < first.logical_bytes);
    let bytes = fs::read(object(&source_cache, "")).unwrap();
    assert!(bytes.starts_with(b"GIBAEAD\x01"));
    assert!(
        !bytes
            .windows(path.len())
            .any(|window| window == path.as_bytes())
    );

    fs::rename(source.join(path), source.join("new-name")).unwrap();
    let second = backup(BackupRequest::new(storage.clone(), &source).with_access(access()))
        .await
        .unwrap();
    assert_eq!(second.data_pack_bytes_uploaded, 0);

    let repository = Repository::open_with_access(storage.clone(), &access())
        .await
        .unwrap();
    assert!(
        HistoricalCatalog::open_with_repository(repository.clone(), &history_cache)
            .await
            .is_err()
    );
    assert!(!history_cache.exists());
    let catalog = HistoricalCatalog::rebuild_with_repository(repository)
        .await
        .unwrap();
    let revisions = catalog.revisions(path).unwrap();
    assert_eq!(revisions[0].restore.snapshot_id, first.snapshot_id);
    assert_eq!(revisions[0].restore.path, Path::new(path));

    change_byte(&object(&root, "pack-"));
    let target = fixture.path().join("target");
    let restore =
        restore(RestoreRequest::new(storage.clone(), "latest", &target).with_access(access()))
            .await
            .unwrap();
    assert_eq!(restore.failures.len(), 1);
    assert!(
        restore.failures[0]
            .error
            .to_string()
            .contains("authentication failed")
    );
    assert!(!target.join("new-name").exists());

    let generation = root.join("generation-00000000000000000002");
    fs::copy(root.join("generation-00000000000000000001"), &generation).unwrap();
    let repository = Repository::open_with_access(storage, &access())
        .await
        .unwrap();
    assert!(matches!(
        repository.committed_snapshots().await,
        Err(SnapshotError::Integrity(message)) if message.contains("authentication failed")
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn an_encrypted_backup_reuses_only_an_authenticated_source_cache() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("repository");
    let source = fixture.path().join("source");
    let cache = fixture.path().join("source-cache");
    fs::create_dir(&source).unwrap();
    let filename = "concealed-inventory-report";
    let contents = b"encrypted cache fixture";
    fs::write(source.join(filename), contents).unwrap();
    let storage = Storage::local(root).unwrap();
    let request = || {
        BackupRequest::new(storage.clone(), &source)
            .with_access(access())
            .with_source_cache_directory(&cache)
    };
    backup(request().with_access(access().encrypt_on_creation()))
        .await
        .unwrap();
    let cache_file = object(&cache, "");
    let cache_bytes = fs::read(&cache_file).unwrap();
    assert!(cache_bytes.starts_with(b"GIBAEAD\x01"));
    for secret in [
        filename.as_bytes(),
        contents.as_slice(),
        b"fixture-only password",
    ] {
        assert!(
            !cache_bytes
                .windows(secret.len())
                .any(|window| window == secret)
        );
    }

    let warm = backup(request()).await.unwrap();
    assert_eq!(warm.source_bytes_read, 0);
    assert_eq!(warm.reused_logical_bytes, contents.len() as u64);
    assert_eq!(warm.data_pack_bytes_uploaded, 0);

    let bypassed = backup(request().without_cache()).await.unwrap();
    assert_eq!(bypassed.source_bytes_read, contents.len() as u64);
    assert_eq!(fs::read(&cache_file).unwrap(), cache_bytes);

    backup(request()).await.unwrap();
    change_byte(&cache_file);
    let rescanned = backup(request()).await.unwrap();
    assert_eq!(rescanned.source_bytes_read, contents.len() as u64);
    assert_eq!(rescanned.data_pack_bytes_uploaded, 0);
    assert_eq!(backup(request()).await.unwrap().source_bytes_read, 0);
}

#[tokio::test]
async fn rejects_passwords_for_a_committed_clear_history() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("repository");
    let source = fixture.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("public-name"), b"clear tree content").unwrap();
    let storage = Storage::local(&root).unwrap();
    let request = || {
        BackupRequest::new(storage.clone(), &source)
            .with_source_cache_directory(fixture.path().join("cache"))
            .with_tuning(BackupTuning {
                compress: 0,
                ..BackupTuning::default()
            })
    };
    let first = backup(request()).await.unwrap();
    // A repository created before the policy field had the same clear history
    // format and a version 1 identity marker.
    let marker = root.join(".gib-repository");
    let mut bytes = fs::read(&marker).unwrap();
    bytes[8..12].copy_from_slice(&1_u32.to_le_bytes());
    bytes.truncate(28);
    fs::write(marker, bytes).unwrap();
    for access in [access(), access().encrypt_on_creation()] {
        assert!(matches!(
            backup(request().with_access(access)).await,
            Err(SnapshotError::Repository(
                RepositoryError::ProtectionConflict { .. }
            ))
        ));
    }
    assert!(
        fs::read(object(&root, "pack-"))
            .unwrap()
            .ends_with(b"clear tree content")
    );
    assert_eq!(
        gib_core::committed_snapshots(storage).await.unwrap(),
        vec![first.snapshot_id]
    );
}
