use std::collections::{HashMap, hash_map::Entry};
use std::fs;
use std::sync::Mutex;

use async_trait::async_trait;

use super::*;
use crate::storage::StorageBackend;

#[derive(Default)]
struct MemoryStorage {
    objects: Mutex<HashMap<String, Vec<u8>>>,
}

#[async_trait]
impl StorageBackend for MemoryStorage {
    fn location(&self) -> &str {
        "memory://repository"
    }

    async fn read_prefix(&self, key: &str, limit: usize) -> io::Result<Option<Vec<u8>>> {
        Ok(self
            .objects
            .lock()
            .unwrap()
            .get(key)
            .map(|bytes| bytes[..bytes.len().min(limit)].to_vec()))
    }

    async fn create_if_absent(&self, key: &str, bytes: &[u8]) -> io::Result<CreateOutcome> {
        match self.objects.lock().unwrap().entry(key.to_owned()) {
            Entry::Occupied(_) => Ok(CreateOutcome::AlreadyExists),
            Entry::Vacant(entry) => {
                entry.insert(bytes.to_vec());
                Ok(CreateOutcome::Created)
            }
        }
    }
}

async fn check_initialization(storage: Storage) {
    assert!(matches!(
        Repository::open(storage.clone()).await,
        Err(RepositoryError::NotInitialized { .. })
    ));

    let (first, second) = tokio::join!(
        Repository::init(storage.clone()),
        Repository::init(storage.clone())
    );
    let first = first.unwrap();
    assert_eq!(first.id(), second.unwrap().id());
    assert_eq!(
        first.id(),
        Repository::open(storage.clone()).await.unwrap().id()
    );
    assert_eq!(first.id(), Repository::init(storage).await.unwrap().id());
}

#[tokio::test]
async fn initializes_local_storage() {
    let directory = tempfile::tempdir().unwrap();
    check_initialization(Storage::local(directory.path().join("repository")).unwrap()).await;
}

#[tokio::test]
async fn initializes_a_storage_without_a_filesystem_path() {
    check_initialization(Storage::new(MemoryStorage::default())).await;
}

#[tokio::test]
async fn opens_a_marker_from_the_previous_local_initializer() {
    let directory = tempfile::tempdir().unwrap();
    let id = Uuid::parse_str("67e55044-10b1-426f-9247-bb680e5fe0c8").unwrap();
    let marker = [b"GIBREPO\0\x01\0\0\0".as_slice(), id.as_bytes()].concat();
    let path = directory.path().join(".gib-repository");
    fs::write(&path, &marker).unwrap();

    let repository = Repository::init(Storage::local(directory.path()).unwrap())
        .await
        .unwrap();
    assert_eq!(repository.id(), RepositoryId(id));
    assert_eq!(fs::read(path).unwrap(), marker);
}

#[tokio::test]
async fn refuses_to_replace_invalid_or_unsupported_metadata() {
    let directory = tempfile::tempdir().unwrap();
    let storage = Storage::local(directory.path()).unwrap();
    let marker = directory.path().join(MARKER_KEY);

    let invalid = b"GIBREPO\0";
    fs::write(&marker, invalid).unwrap();
    assert!(matches!(
        Repository::init(storage.clone()).await,
        Err(RepositoryError::InvalidMetadata { .. })
    ));
    assert_eq!(fs::read(&marker).unwrap(), invalid);

    let future_version = FORMAT_VERSION + 1;
    let mut unsupported = [MAGIC.as_slice(), &future_version.to_le_bytes()].concat();
    unsupported.resize(MARKER_SIZE + 64, 0);
    fs::write(&marker, &unsupported).unwrap();
    assert!(matches!(
        Repository::init(storage).await,
        Err(RepositoryError::UnsupportedFormat { version, .. }) if version == future_version
    ));
    assert_eq!(fs::read(&marker).unwrap(), unsupported);
}
