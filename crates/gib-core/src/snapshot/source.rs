use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::format::{Digest, EntryKind, RelativePath, Tree, TreeEntry};
use super::pack::PackBuilder;
use super::tuning::Limits;
use super::{SnapshotError, at};
use crate::{BackupExclusion, Storage};

pub(super) struct Captured {
    pub tree: Tree,
    pub pack: PackBuilder,
    pub file_count: u64,
    pub logical_bytes: u64,
}

pub(super) fn resolve_root(storage: &Storage, source: &Path) -> Result<PathBuf, SnapshotError> {
    let root = at(source, source.canonicalize())?;
    at(&root, fs::read_dir(&root))?;
    if let Some(repository) = storage.backend.local_root() {
        let repository = at(repository, resolve_location(repository))?;
        if root.starts_with(&repository) || repository.starts_with(&root) {
            return Err(SnapshotError::OverlappingRoots {
                source: root,
                repository,
            });
        }
    }
    Ok(root)
}

pub(super) fn resolve_location(path: &Path) -> io::Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(_) => path.canonicalize(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = path.parent().ok_or(error)?;
            let name = path.file_name().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Expected a path with a final name",
                )
            })?;
            Ok(resolve_location(parent)?.join(name))
        }
        Err(error) => Err(error),
    }
}

pub(super) fn capture(
    root: &Path,
    exclusions: &BTreeSet<BackupExclusion>,
    local_storage_roots: &[PathBuf],
    limits: Limits,
) -> Result<Captured, SnapshotError> {
    let policy = ScanPolicy {
        exclusions,
        storage_roots: local_storage_roots
            .iter()
            .filter_map(|root| {
                let path = root.canonicalize().ok()?;
                let metadata = fs::metadata(&path).ok()?;
                metadata.is_dir().then_some((path, metadata))
            })
            .collect(),
    };
    let mut captured = Captured {
        tree: Tree {
            entries: Vec::new(),
        },
        pack: PackBuilder::new(limits),
        file_count: 0,
        logical_bytes: 0,
    };
    walk(root, Path::new(""), &policy, &mut captured)?;
    Ok(captured)
}

struct ScanPolicy<'a> {
    exclusions: &'a BTreeSet<BackupExclusion>,
    storage_roots: Vec<(PathBuf, fs::Metadata)>,
}

impl ScanPolicy<'_> {
    fn is_registered_storage(&self, path: &Path, metadata: &fs::Metadata) -> bool {
        self.storage_roots
            .iter()
            .any(|(registered, identity)| registered == path || same_directory(identity, metadata))
    }
}

#[cfg(unix)]
fn same_directory(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (left.dev(), left.ino()) == (right.dev(), right.ino())
}

#[cfg(not(unix))]
fn same_directory(_: &fs::Metadata, _: &fs::Metadata) -> bool {
    false
}

fn walk(
    root: &Path,
    parent: &Path,
    policy: &ScanPolicy<'_>,
    captured: &mut Captured,
) -> Result<(), SnapshotError> {
    let directory = root.join(parent);
    let entries = at(&directory, fs::read_dir(&directory))?;
    let mut names = at(
        &directory,
        entries
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<Vec<_>>>(),
    )?;
    names.sort();

    for name in names {
        if policy.exclusions.contains(name.as_os_str()) {
            continue;
        }
        let relative = parent.join(name);
        let path = root.join(&relative);
        let metadata = at(&path, fs::symlink_metadata(&path))?;
        if metadata.is_dir() && policy.is_registered_storage(&path, &metadata) {
            continue;
        }
        let path_in_tree = RelativePath::from_path(&relative)?;
        let kind = if metadata.is_dir() {
            EntryKind::Directory
        } else if metadata.is_file() {
            let (content, length, chunks) = read_stable_file(&path, &metadata, &mut captured.pack)?;
            captured.file_count += 1;
            captured.logical_bytes += length;
            EntryKind::File {
                content,
                length,
                chunks,
            }
        } else {
            return Err(SnapshotError::UnsupportedSourceEntry(path));
        };
        captured.tree.entries.push(TreeEntry {
            path: path_in_tree,
            kind,
        });
        if metadata.is_dir() {
            walk(root, &relative, policy, captured)?;
        }
    }
    Ok(())
}

fn read_stable_file(
    path: &Path,
    metadata: &fs::Metadata,
    pack: &mut PackBuilder,
) -> Result<(Digest, u64, Vec<Digest>), SnapshotError> {
    let mut file = at(path, fs::File::open(path))?;
    let staged = pack.stage_file(path, &mut file, metadata.len().saturating_add(1))?;
    let after = at(path, file.metadata())?;
    if !after.is_file()
        || after.len() != metadata.len()
        || staged.length != after.len()
        || at(path, metadata.modified())? != at(path, after.modified())?
    {
        pack.discard(staged)?;
        return Err(SnapshotError::io(
            path,
            io::Error::other("Source changed during backup"),
        ));
    }
    Ok(pack.accept(staged))
}
