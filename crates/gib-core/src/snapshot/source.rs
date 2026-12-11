use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use super::format::{Digest, EntryKind, RelativePath, Tree, TreeEntry};
use super::pack::PackBuilder;
use super::{SnapshotError, at};
use crate::Storage;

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

pub(super) fn capture(root: &Path) -> Result<Captured, SnapshotError> {
    let mut captured = Captured {
        tree: Tree {
            entries: Vec::new(),
        },
        pack: PackBuilder::new(),
        file_count: 0,
        logical_bytes: 0,
    };
    walk(root, Path::new(""), &mut captured)?;
    Ok(captured)
}

fn walk(root: &Path, parent: &Path, captured: &mut Captured) -> Result<(), SnapshotError> {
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
        let relative = parent.join(name);
        let path = root.join(&relative);
        let metadata = at(&path, fs::symlink_metadata(&path))?;
        let path_in_tree = RelativePath::from_path(&relative)?;
        let kind = if metadata.is_dir() {
            EntryKind::Directory
        } else if metadata.is_file() {
            let bytes = read_stable_file(&path, &metadata)?;
            let length = bytes.len() as u64;
            let content = Digest::of(&bytes);
            let chunks = if bytes.is_empty() {
                Vec::new()
            } else {
                captured.pack.add(content, &bytes);
                vec![content]
            };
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
            walk(root, &relative, captured)?;
        }
    }
    Ok(())
}

fn read_stable_file(path: &Path, metadata: &fs::Metadata) -> Result<Vec<u8>, SnapshotError> {
    let mut file = at(path, fs::File::open(path))?;
    let mut bytes = Vec::new();
    // A growing file must fail the capture instead of extending the read indefinitely.
    at(
        path,
        (&mut file)
            .take(metadata.len().saturating_add(1))
            .read_to_end(&mut bytes),
    )?;
    let after = at(path, file.metadata())?;
    if !after.is_file()
        || after.len() != metadata.len()
        || bytes.len() as u64 != after.len()
        || at(path, metadata.modified())? != at(path, after.modified())?
    {
        return Err(SnapshotError::io(
            path,
            io::Error::other("Source changed during backup"),
        ));
    }
    Ok(bytes)
}
