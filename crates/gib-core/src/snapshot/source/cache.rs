use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::fs::{Fingerprint, Identity};
use crate::snapshot::format::{self, Digest, RelativePath};
use crate::snapshot::native::NativeString;
use crate::{BackupExclusion, RepositoryId, SnapshotId};

const VERSION: u32 = 1;

pub(in crate::snapshot) struct Cache {
    directory: PathBuf,
    path: PathBuf,
    scope: Digest,
    pub(super) entries: BTreeMap<RelativePath, Fingerprint>,
}

#[derive(Serialize)]
struct Scope {
    version: u32,
    repository_id: RepositoryId,
    source: NativeString,
    identity: Identity,
    exclusions: Vec<NativeString>,
    pruned: Vec<(NativeString, Option<Identity>)>,
}

#[derive(Serialize, Deserialize)]
struct CacheState {
    version: u32,
    scope: Digest,
    snapshot: SnapshotId,
    entries: Vec<(RelativePath, Fingerprint)>,
}

impl Cache {
    pub(super) fn prepare<'a>(
        directory: &Path,
        root: &Path,
        identity: Option<Identity>,
        repository_id: RepositoryId,
        exclusions: impl Iterator<Item = &'a BackupExclusion>,
        pruned: impl Iterator<Item = (PathBuf, Option<Identity>)>,
    ) -> Option<Self> {
        let scope = Scope {
            version: VERSION,
            repository_id,
            source: NativeString::from_os(root.as_os_str()),
            identity: identity?,
            exclusions: exclusions
                .map(|entry| NativeString::from_os(entry.borrow()))
                .collect(),
            pruned: pruned
                .map(|(path, identity)| (NativeString::from_os(path.as_os_str()), identity))
                .collect(),
        };
        let scope = Digest::of(&format::encode(&scope).ok()?);
        let directory = Self::location(directory, root)?;
        // Create the exact cache directory before enumerating so creating its parents
        // does not introduce new directories in the following snapshot.
        fs::create_dir_all(&directory).ok()?;
        let path = directory.join(format!("{scope}.cache"));
        Some(Self {
            directory,
            path,
            scope,
            entries: BTreeMap::new(),
        })
    }

    pub(super) fn location(directory: &Path, root: &Path) -> Option<PathBuf> {
        let directory = std::path::absolute(directory).ok()?;
        let parent = super::resolve_location(directory.parent()?).ok()?;
        let directory = parent.join(directory.file_name()?);
        if fs::symlink_metadata(&directory).is_ok_and(|metadata| metadata.is_symlink()) {
            return None;
        }
        if root.starts_with(&directory) {
            // The caller deliberately selected the cache or a subtree as the source.
            return None;
        }
        Some(directory)
    }

    pub(super) fn directory(&self) -> &Path {
        &self.directory
    }

    pub(super) fn load(&self, snapshot: SnapshotId) -> Option<BTreeMap<RelativePath, Fingerprint>> {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use rustix::fs::OFlags;
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
        }
        let file = options.open(&self.path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(format::METADATA_LIMIT as u64 + 33)
            .read_to_end(&mut bytes)
            .ok()?;
        let (checksum, body) = bytes.split_first_chunk::<32>()?;
        if body.len() > format::METADATA_LIMIT || Digest::of(body).as_bytes() != checksum {
            return None;
        }
        let data: CacheState = serde_json::from_slice(body).ok()?;
        if data.version != VERSION || data.scope != self.scope || data.snapshot != snapshot {
            return None;
        }
        Some(data.entries.into_iter().collect())
    }

    pub(in crate::snapshot) fn save(self, snapshot: SnapshotId) {
        let _ = self.save_inner(snapshot);
    }

    fn save_inner(self, snapshot: SnapshotId) -> Option<()> {
        let body = format::encode(&CacheState {
            version: VERSION,
            scope: self.scope,
            snapshot,
            entries: self.entries.into_iter().collect(),
        })
        .ok()?;
        let mut temporary = tempfile::NamedTempFile::new_in(&self.directory).ok()?;
        temporary.write_all(Digest::of(&body).as_bytes()).ok()?;
        temporary.write_all(&body).ok()?;
        temporary.persist(self.path).ok()?;
        Some(())
    }
}
