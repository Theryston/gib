use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::task::JoinSet;

use super::native::{EntryMetadata, NativeString};
use super::{BackupOperationId, SnapshotError, SnapshotId};
use crate::Storage;
use crate::encryption::METADATA_OVERHEAD;
use crate::storage::CreateOutcome;

pub(super) const TREE: &str = "tree";
pub(super) const LOCATOR: &str = "locator";
pub(super) const LOCATOR_PARTITION: &str = "locator-partition";
pub(super) const CHANGES: &str = "changes";
pub(super) const PACK: &str = "pack";
pub(super) const SNAPSHOT: &str = "snapshot";
pub(super) const METADATA_LIMIT: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub(super) struct Digest([u8; 32]);

impl Digest {
    pub(super) fn of(bytes: &[u8]) -> Self {
        Self(Sha256::digest(bytes).into())
    }

    pub(super) fn object(storage: &Storage, kind: &str, bytes: &[u8]) -> Self {
        match &storage.encryption {
            Some(encryption) => Self(encryption.digest(kind, bytes)),
            None => Self::of(bytes),
        }
    }

    pub(super) fn from_sha256(hash: Sha256) -> Self {
        Self(hash.finalize().into())
    }

    pub(super) fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&hex::encode(self.0))
    }
}

impl TryFrom<String> for Digest {
    type Error = hex::FromHexError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let mut bytes = [0; 32];
        hex::decode_to_slice(text, &mut bytes)?;
        Ok(Self(bytes))
    }
}

impl From<Digest> for String {
    fn from(digest: Digest) -> Self {
        digest.to_string()
    }
}

#[derive(Clone, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct RelativePath(Vec<NativeString>);

impl RelativePath {
    pub(super) fn from_path(path: &Path) -> Result<Self, SnapshotError> {
        let invalid = || SnapshotError::InvalidRelativePath(path.to_owned());
        let parts = path
            .components()
            .map(|component| match component {
                Component::Normal(name) if native_component(name) => {
                    Ok(NativeString::from_os(name))
                }
                _ => Err(invalid()),
            })
            .collect::<Result<Vec<_>, _>>()?;
        if parts.is_empty() {
            return Err(invalid());
        }
        Ok(Self(parts))
    }

    pub(super) fn starts_with(&self, other: &Self) -> bool {
        self.0.starts_with(&other.0)
    }

    pub(super) fn components(&self) -> &[NativeString] {
        &self.0
    }

    pub(super) fn child(&self, name: NativeString) -> Self {
        let mut path = self.clone();
        path.0.push(name);
        path
    }

    pub(super) fn split_parent(mut self) -> Result<(Self, NativeString), SnapshotError> {
        let name = self
            .0
            .pop()
            .ok_or_else(|| SnapshotError::Integrity("empty tree entry path".to_owned()))?;
        Ok((self, name))
    }

    pub(super) fn has_parent(&self, directory: Option<&Self>) -> bool {
        let (_, parent) = self.0.split_last().expect("tree entry paths are nonempty");
        parent == directory.map_or(&[][..], |path| path.0.as_slice())
    }

    pub(super) fn to_path(&self) -> Result<PathBuf, SnapshotError> {
        let mut path = PathBuf::new();
        if self.0.is_empty() {
            return Err(SnapshotError::Integrity("empty tree entry path".to_owned()));
        }
        for name in &self.0 {
            let name = name.to_os()?;
            if !native_component(&name) {
                return Err(SnapshotError::Integrity(format!(
                    "unsafe tree entry component {name:?}"
                )));
            }
            path.push(name);
        }
        Ok(path)
    }

    pub(super) fn diagnostic_path(&self) -> PathBuf {
        self.0.iter().fold(PathBuf::new(), |mut path, name| {
            path.push(name.to_os().unwrap_or_else(|_| format!("{name:?}").into()));
            path
        })
    }
}

pub(super) fn native_component(name: &OsStr) -> bool {
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(Component::Normal(part)) if part == name)
        || components.next().is_some()
        || name.as_encoded_bytes().contains(&0)
    {
        return false;
    }
    #[cfg(windows)]
    {
        let bytes = name.as_encoded_bytes();
        if bytes.iter().any(|&b| b < 32 || b"<>:\"|?*".contains(&b))
            || bytes.last().is_some_and(|&b| b == b'.' || b == b' ')
        {
            return false;
        }
        // Device names remain reserved when followed by an extension.
        let base = name.to_string_lossy();
        let base = base
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end_matches(' ')
            .to_ascii_uppercase();
        if matches!(
            base.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || ["COM", "LPT"].iter().any(|prefix| {
            base.strip_prefix(prefix).is_some_and(|n| {
                matches!(
                    n,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        }) {
            return false;
        }
    }
    true
}

#[derive(Serialize, Deserialize)]
pub(super) struct Tree {
    pub entries: Vec<TreeEntry>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct TreeEntry {
    pub path: RelativePath,
    pub kind: EntryKind,
    #[serde(default, skip_serializing_if = "EntryMetadata::is_empty")]
    pub metadata: EntryMetadata,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub(super) enum EntryKind {
    Directory,
    File {
        content: Digest,
        length: u64,
        chunks: Vec<Digest>,
    },
    Symlink {
        target: NativeString,
        #[serde(default)]
        directory: bool,
    },
}

impl EntryKind {
    pub(super) fn same_revision(&self, previous: &Self) -> bool {
        match (self, previous) {
            (Self::Directory, Self::Directory) => true,
            (
                Self::File {
                    content, length, ..
                },
                Self::File {
                    content: old_content,
                    length: old_length,
                    ..
                },
            ) => content == old_content && length == old_length,
            (
                Self::Symlink { target, directory },
                Self::Symlink {
                    target: old_target,
                    directory: old_directory,
                },
            ) => target == old_target && directory == old_directory,
            _ => false,
        }
    }
}

pub(super) type Locator = BTreeMap<Digest, Record>;

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct Record {
    pub pack: Digest,
    pub offset: u64,
    pub length: u64,
    pub codec: Codec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decoded_length: Option<usize>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Codec {
    Raw,
    Zstandard,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Manifest {
    pub id: SnapshotId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<BackupOperationId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub tree: Digest,
    pub locator: Digest,
    pub changes: Digest,
}

#[derive(Serialize, Deserialize)]
pub(super) struct ChangeRecord {
    pub snapshot: SnapshotId,
    pub predecessor: Option<SnapshotId>,
    pub change: TreeChange,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub(super) enum TreeChange {
    Initial {
        tree: Digest,
    },
    Unchanged,
    Compare {
        before: Digest,
        after: Digest,
    },
    Delta {
        before: Digest,
        after: Digest,
        paths: Vec<PathChange>,
    },
}

#[derive(Serialize, Deserialize)]
pub(super) struct PathChange {
    pub path: RelativePath,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<ChangedEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<ChangedEntry>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub(super) enum ChangedEntry {
    Directory {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        children: Option<Digest>,
    },
    File,
    Symlink,
}

impl ChangedEntry {
    pub(super) fn children(&self) -> Option<Digest> {
        match self {
            Self::Directory { children } => *children,
            _ => None,
        }
    }
}

pub(super) fn object_key(kind: &str, digest: Digest) -> String {
    format!("{kind}-{digest}")
}

pub(super) fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, SnapshotError> {
    let bytes =
        serde_json::to_vec(value).map_err(|error| SnapshotError::Integrity(error.to_string()))?;
    check_metadata_size(bytes.len())?;
    Ok(bytes)
}

fn check_metadata_size(size: usize) -> Result<(), SnapshotError> {
    if size > METADATA_LIMIT {
        return Err(SnapshotError::Integrity(
            "snapshot metadata exceeds the object size limit".to_owned(),
        ));
    }
    Ok(())
}

pub(super) fn decode<T: DeserializeOwned>(key: &str, bytes: &[u8]) -> Result<T, SnapshotError> {
    serde_json::from_slice(bytes)
        .map_err(|error| SnapshotError::Integrity(format!("{key}: {error}")))
}

pub(super) fn storage_error(storage: &Storage, key: &str, error: std::io::Error) -> SnapshotError {
    SnapshotError::io(format!("{}/{key}", storage.location()), error)
}

pub(super) async fn write_object<T: Serialize>(
    storage: &Storage,
    kind: &str,
    value: &T,
    uploaded: &mut u64,
) -> Result<Digest, SnapshotError> {
    let bytes = encode(value)?;
    write_bytes(storage, kind, bytes, uploaded).await
}

/// Stages independent immutable objects in batches. Objects prepared outside the
/// concurrent buffer limit use the same single-write path as other metadata.
pub(super) async fn write_objects<K: Send + 'static, T: Serialize>(
    storage: &Storage,
    kind: &'static str,
    objects: impl IntoIterator<Item = (K, impl Future<Output = Result<T, SnapshotError>>)>,
    uploaded: &mut u64,
    mut record: impl FnMut(K, Digest),
) -> Result<(), SnapshotError> {
    const MAX_WRITES: usize = 8;
    const MAX_BUFFER_BYTES: usize = 512 * 1024;

    let mut batch = Vec::with_capacity(MAX_WRITES);
    let mut reserved = 0;
    for (key, object) in objects {
        let object = object.await?;
        let mut size = EncodedSize::default();
        serde_json::to_writer(&mut size, &object)
            .map_err(|error| SnapshotError::Integrity(error.to_string()))?;
        check_metadata_size(size.0)?;
        // Account for object-body copies during sealing, backend writes and
        // collision checks before allocating the serialized object.
        let reservation = 4 * (size.0 + METADATA_OVERHEAD + 1);
        if batch.len() == MAX_WRITES || reserved + reservation > MAX_BUFFER_BYTES {
            write_batch(storage, kind, &mut batch, uploaded, &mut record).await?;
            reserved = 0;
        }
        let mut bytes = Vec::with_capacity(size.0);
        serde_json::to_writer(&mut bytes, &object)
            .map_err(|error| SnapshotError::Integrity(error.to_string()))?;
        if reservation > MAX_BUFFER_BYTES {
            let digest = write_bytes(storage, kind, bytes, uploaded).await?;
            record(key, digest);
        } else {
            batch.push((key, bytes));
            reserved += reservation;
        }
    }
    write_batch(storage, kind, &mut batch, uploaded, &mut record).await
}

#[derive(Default)]
struct EncodedSize(usize);

impl io::Write for EncodedSize {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

async fn write_batch<K: Send + 'static>(
    storage: &Storage,
    kind: &'static str,
    batch: &mut Vec<(K, Vec<u8>)>,
    uploaded: &mut u64,
    record: &mut impl FnMut(K, Digest),
) -> Result<(), SnapshotError> {
    let mut pending = JoinSet::new();
    for (key, bytes) in batch.drain(..) {
        let storage = storage.clone();
        pending.spawn(async move {
            let mut written = 0;
            let digest = write_bytes(&storage, kind, bytes, &mut written).await?;
            Ok((key, digest, written))
        });
    }
    // Let each backend finish its write and cleanup even if a sibling fails.
    let mut failure = None;
    while let Some(result) = pending.join_next().await {
        match result
            .map_err(|error| storage_error(storage, kind, io::Error::other(error)))
            .and_then(std::convert::identity)
        {
            Ok((key, digest, written)) => {
                *uploaded += written;
                record(key, digest);
            }
            Err(error) => {
                failure.get_or_insert(error);
            }
        }
    }
    failure.map_or(Ok(()), Err)
}

pub(super) async fn write_bytes(
    storage: &Storage,
    kind: &str,
    bytes: Vec<u8>,
    uploaded: &mut u64,
) -> Result<Digest, SnapshotError> {
    let digest = Digest::object(storage, kind, &bytes);
    let key = object_key(kind, digest);
    let sealed = if storage.encryption.is_some() {
        seal_metadata(storage, &key, bytes)?
    } else {
        bytes
    };
    let outcome = storage
        .backend
        .create_if_absent(&key, &sealed)
        .await
        .map_err(|error| storage_error(storage, &key, error))?;
    if outcome == CreateOutcome::Created {
        *uploaded += sealed.len() as u64;
    } else {
        let mut existing = storage
            .backend
            .read_prefix(&key, sealed.len() + 1)
            .await
            .map_err(|error| storage_error(storage, &key, error))?
            .ok_or_else(|| SnapshotError::Integrity(format!("missing {key}")))?;
        let matches = if storage.encryption.is_some() {
            existing.len() == sealed.len()
                && Digest::object(storage, kind, open_metadata(storage, &key, &mut existing)?)
                    == digest
        } else {
            existing == sealed
        };
        if !matches {
            return Err(SnapshotError::Integrity(format!(
                "stored {key} does not match the sealed object"
            )));
        }
    }
    Ok(digest)
}

pub(super) fn control_limit(storage: &Storage) -> usize {
    METADATA_LIMIT
        + if storage.encryption.is_some() {
            METADATA_OVERHEAD
        } else {
            32
        }
        + 1
}

pub(super) fn seal_control<T: Serialize>(
    storage: &Storage,
    key: &str,
    value: &T,
) -> Result<Vec<u8>, SnapshotError> {
    let bytes = encode(value)?;
    if storage.encryption.is_some() {
        return seal_metadata(storage, key, bytes);
    }
    Ok([Digest::of(&bytes).as_bytes().as_slice(), &bytes].concat())
}

pub(super) fn open_control<T: DeserializeOwned>(
    storage: &Storage,
    key: &str,
    mut bytes: Vec<u8>,
) -> Result<T, SnapshotError> {
    let body = if storage.encryption.is_some() {
        open_metadata(storage, key, &mut bytes)?
    } else {
        let invalid = || SnapshotError::Integrity(format!("invalid {key}"));
        let (checksum, payload) = bytes.split_first_chunk::<32>().ok_or_else(invalid)?;
        if payload.len() > METADATA_LIMIT || Digest::of(payload).as_bytes() != checksum {
            return Err(invalid());
        }
        payload
    };
    decode(key, body)
}

fn seal_metadata(storage: &Storage, key: &str, bytes: Vec<u8>) -> Result<Vec<u8>, SnapshotError> {
    storage
        .encryption
        .as_ref()
        .expect("encrypted storage")
        .seal_metadata(key, bytes)
        .map_err(|error| storage_error(storage, key, error))
}

fn open_metadata<'a>(
    storage: &Storage,
    key: &str,
    bytes: &'a mut [u8],
) -> Result<&'a [u8], SnapshotError> {
    storage
        .encryption
        .as_ref()
        .expect("encrypted storage")
        .open_metadata(key, bytes, METADATA_LIMIT)
        .map_err(|_| SnapshotError::Integrity(format!("authentication failed for {key}")))
}

pub(super) async fn verify_file(
    storage: &Storage,
    key: &str,
    expected: Digest,
    length: u64,
) -> Result<(), SnapshotError> {
    let mut hash = Sha256::new();
    let mut offset = 0;
    let mut cache = crate::storage::PackCache::new(length);
    while offset < length {
        let count = (length - offset).min(crate::storage::TRANSFER_BUFFER as u64) as usize;
        let bytes = storage
            .backend
            .read_pack_range(key, expected.as_bytes(), offset, count, &mut cache)
            .await
            .map_err(|error| storage_error(storage, key, error))?;
        if bytes.len() != count {
            return Err(SnapshotError::Integrity(format!("truncated {key}")));
        }
        hash.update(&bytes);
        offset += count as u64;
    }
    if Digest::from_sha256(hash) != expected {
        return Err(SnapshotError::Integrity(format!(
            "stored {key} does not match the sealed object"
        )));
    }
    Ok(())
}

pub(super) async fn load_object<T: DeserializeOwned>(
    storage: &Storage,
    kind: &str,
    digest: Digest,
) -> Result<T, SnapshotError> {
    let key = object_key(kind, digest);
    let overhead = storage.encryption.as_ref().map_or(0, |_| METADATA_OVERHEAD);
    let mut bytes = storage
        .backend
        .read_prefix(&key, METADATA_LIMIT + overhead + 1)
        .await
        .map_err(|error| storage_error(storage, &key, error))?
        .ok_or_else(|| SnapshotError::Integrity(format!("missing {key}")))?;
    let bytes = if storage.encryption.is_some() {
        open_metadata(storage, &key, &mut bytes)?
    } else {
        &bytes
    };
    if bytes.len() > METADATA_LIMIT || Digest::object(storage, kind, bytes) != digest {
        return Err(SnapshotError::Integrity(format!(
            "checksum mismatch for {key}"
        )));
    }
    decode(&key, bytes)
}
