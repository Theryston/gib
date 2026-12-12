use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::fs::{Fingerprint, Identity};
use crate::encryption::{Encryption, METADATA_OVERHEAD};
use crate::snapshot::format::{self, Digest, RelativePath, Tree};
use crate::snapshot::native::NativeString;
use crate::{BackupExclusion, RepositoryId};

const VERSION: u32 = 2;
const CACHE_LIMIT: usize = 32 + 4 + 2 * format::METADATA_LIMIT;

pub(in crate::snapshot) struct Cache {
    directory: PathBuf,
    path: PathBuf,
    scope: Digest,
    encryption: Option<Arc<Encryption>>,
    pub(super) entries: BTreeMap<RelativePath, Fingerprint>,
    pub(in crate::snapshot) fingerprints_unchanged: bool,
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
    inventory: CacheIdentity,
    entries: Vec<(RelativePath, Fingerprint)>,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub(in crate::snapshot) enum CacheIdentity {
    Embedded(Digest),
    Fingerprints { tree: Digest },
}

pub(in crate::snapshot) type Fingerprints = BTreeMap<RelativePath, Fingerprint>;

impl Cache {
    pub(super) fn prepare<'a>(
        directory: &Path,
        root: &Path,
        identity: Option<Identity>,
        repository_id: RepositoryId,
        encryption: Option<Arc<Encryption>>,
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
        let scope = Digest::protected(
            encryption.as_deref(),
            "source-cache-scope",
            &format::encode(&scope).ok()?,
        );
        let directory = Self::location(directory, root)?;
        // Create the exact cache directory before enumerating so creating its parents
        // does not introduce new directories in the following snapshot.
        fs::create_dir_all(&directory).ok()?;
        let path = directory.join(format!("{scope}.cache"));
        Some(Self {
            directory,
            path,
            scope,
            encryption,
            entries: BTreeMap::new(),
            fingerprints_unchanged: false,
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

    pub(super) fn scope(&self) -> Digest {
        self.scope
    }

    pub(super) fn load(&self, inventory: CacheIdentity) -> Option<(Fingerprints, Option<Tree>)> {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use rustix::fs::OFlags;
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
        }
        let file = options.open(&self.path).ok()?;
        let metadata = file.metadata().ok()?;
        let overhead = self.encryption.as_ref().map_or(0, |_| METADATA_OVERHEAD);
        if !metadata.is_file() || metadata.len() > (CACHE_LIMIT + overhead) as u64 {
            return None;
        }
        let mut bytes = Zeroizing::new(Vec::new());
        file.take((CACHE_LIMIT + overhead + 1) as u64)
            .read_to_end(&mut bytes)
            .ok()?;
        let bytes = match &self.encryption {
            Some(key) => key
                .open_metadata(&cache_key(self.scope), &mut bytes, CACHE_LIMIT)
                .ok()?,
            None if bytes.len() <= CACHE_LIMIT => bytes.as_slice(),
            None => return None,
        };
        let (checksum, payload) = bytes.split_first_chunk::<32>()?;
        let (state_size, payload) = payload.split_first_chunk::<4>()?;
        let (state, tree) = payload.split_at_checked(u32::from_le_bytes(*state_size) as usize)?;
        if state.len() > format::METADATA_LIMIT
            || tree.len() > format::METADATA_LIMIT
            || Digest::of(state).as_bytes() != checksum
        {
            return None;
        }
        let data: CacheState = serde_json::from_slice(state).ok()?;
        if data.version != VERSION || data.scope != self.scope || data.inventory != inventory {
            return None;
        }
        let tree = match inventory {
            CacheIdentity::Embedded(inventory)
                if Digest::protected(self.encryption.as_deref(), "source-inventory", tree)
                    == inventory =>
            {
                Some(serde_json::from_slice(tree).ok()?)
            }
            CacheIdentity::Fingerprints { .. } if tree.is_empty() => None,
            _ => return None,
        };
        Some((data.entries.into_iter().collect(), tree))
    }

    pub(in crate::snapshot) fn save(self, inventory: CacheIdentity, tree: &[u8]) {
        let _ = self.save_inner(inventory, tree);
    }

    fn save_inner(self, inventory: CacheIdentity, tree: &[u8]) -> Option<()> {
        let state = format::encode(&CacheState {
            version: VERSION,
            scope: self.scope,
            inventory,
            entries: self.entries.into_iter().collect(),
        })
        .ok()?;
        if tree.len() > format::METADATA_LIMIT {
            return None;
        }
        let checksum = Digest::of(&state);
        let size = (state.len() as u32).to_le_bytes();
        let fields = [checksum.as_bytes().as_slice(), &size, &state, tree];
        let mut temporary = tempfile::NamedTempFile::new_in(&self.directory).ok()?;
        if let Some(key) = &self.encryption {
            let sealed = key
                .seal_metadata(&cache_key(self.scope), fields.concat())
                .ok()?;
            temporary.write_all(&sealed).ok()?;
        } else {
            for field in fields {
                temporary.write_all(field).ok()?;
            }
        }
        temporary.persist(self.path).ok()?;
        Some(())
    }
}

fn cache_key(scope: Digest) -> String {
    format!("source-cache-v{VERSION}/{scope}")
}
