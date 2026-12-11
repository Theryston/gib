use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write};
use std::path::{self, Path, PathBuf};

use sha2::{Digest as _, Sha256};

use super::format::{Digest, EntryKind, RelativePath, Tree};
use super::{SnapshotError, at, locator, pack, source};
use crate::Storage;

pub(super) async fn restore(
    storage: &Storage,
    target: &Path,
    tree: Tree,
    locator: &mut locator::Reader<'_>,
    selection: Option<RelativePath>,
) -> Result<(u64, u64), SnapshotError> {
    let plan = plan(storage, target, tree, selection)?;
    at(&plan.target, fs::create_dir_all(&plan.target))?;
    for directory in plan.directories {
        match fs::create_dir(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                check_path(&directory, true)?
            }
            Err(error) => return Err(SnapshotError::io(directory, error)),
        }
    }

    let mut count = 0;
    let mut logical_bytes = 0;
    for file in plan.files {
        install(storage, locator, &file).await?;
        count += 1;
        logical_bytes += file.length;
    }
    Ok((count, logical_bytes))
}

struct RestorePlan {
    target: PathBuf,
    directories: BTreeSet<PathBuf>,
    files: Vec<FilePlan>,
}

struct FilePlan {
    path: PathBuf,
    content: Digest,
    length: u64,
    chunks: Vec<Digest>,
}

fn plan(
    storage: &Storage,
    target: &Path,
    tree: Tree,
    selection: Option<RelativePath>,
) -> Result<RestorePlan, SnapshotError> {
    let absolute = at(target, path::absolute(target))?;
    check_path(&absolute, true)?;
    let target = at(&absolute, source::resolve_location(&absolute))?;
    let repository = storage
        .backend
        .local_root()
        .map(|path| at(path, path.canonicalize()))
        .transpose()?;
    reject_repository_target(repository.as_deref(), &target)?;
    let mut directories = BTreeSet::new();
    let mut files = Vec::new();
    let mut paths = BTreeSet::new();
    let mut found = selection.is_none();
    for entry in tree.entries {
        if selection
            .as_ref()
            .is_some_and(|path| !entry.path.starts_with(path))
        {
            continue;
        }
        let relative = entry.path.to_path()?;
        if !paths.insert(relative.clone()) {
            return Err(SnapshotError::Integrity(format!(
                "duplicate tree entry {}",
                relative.display()
            )));
        }
        found = true;
        let path = target.join(relative);
        reject_repository_target(repository.as_deref(), &path)?;
        match entry.kind {
            EntryKind::Directory => {
                directories.insert(path.clone());
            }
            EntryKind::File {
                content,
                length,
                chunks,
            } => {
                files.push(FilePlan {
                    path: path.clone(),
                    content,
                    length,
                    chunks,
                });
            }
        }
        directories.extend(
            path.ancestors()
                .skip(1)
                .take_while(|parent| *parent != target)
                .map(Path::to_owned),
        );
    }
    if !found && let Some(selection) = selection {
        return Err(SnapshotError::PathNotFound(selection.to_path()?));
    }
    for directory in &directories {
        check_path(directory, true)?;
    }
    for file in &files {
        if directories.contains(&file.path) {
            return Err(SnapshotError::Integrity(format!(
                "file is also a directory: {}",
                file.path.display()
            )));
        }
        check_path(&file.path, false)?;
    }
    Ok(RestorePlan {
        target,
        directories,
        files,
    })
}

fn reject_repository_target(repository: Option<&Path>, path: &Path) -> Result<(), SnapshotError> {
    if repository.is_some_and(|repository| path.starts_with(repository)) {
        return Err(SnapshotError::io(
            path,
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Restore destination overlaps repository data",
            ),
        ));
    }
    Ok(())
}

fn check_path(path: &Path, directory: bool) -> Result<(), SnapshotError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if directory && metadata.is_dir() => Ok(()),
        Ok(_) => Err(SnapshotError::io(
            path,
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Restore destination already exists",
            ),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(SnapshotError::io(path, error)),
    }
}

async fn install(
    storage: &Storage,
    locator: &mut locator::Reader<'_>,
    file: &FilePlan,
) -> Result<(), SnapshotError> {
    let parent = file
        .path
        .parent()
        .expect("validated relative path has a parent");
    let mut temporary = at(&file.path, tempfile::NamedTempFile::new_in(parent))?;
    let mut hash = Sha256::new();
    let mut length = 0u64;
    for chunk in &file.chunks {
        let record = locator.get(*chunk).await?.ok_or_else(|| {
            SnapshotError::Integrity(format!("no pack location for chunk {chunk}"))
        })?;
        let bytes = pack::read_record(storage, record, *chunk).await?;
        length = length
            .checked_add(bytes.len() as u64)
            .filter(|length| *length <= file.length)
            .ok_or_else(|| {
                SnapshotError::Integrity(format!("length mismatch for {}", file.path.display()))
            })?;
        hash.update(&bytes);
        at(&file.path, temporary.write_all(&bytes))?;
    }
    if length != file.length || hash.finalize().as_slice() != file.content.as_bytes() {
        return Err(SnapshotError::Integrity(format!(
            "checksum mismatch for {}",
            file.path.display()
        )));
    }
    at(&file.path, temporary.as_file().sync_all())?;
    at(
        &file.path,
        temporary
            .persist_noclobber(&file.path)
            .map_err(|error| error.error),
    )?;
    #[cfg(unix)]
    at(
        parent,
        fs::File::open(parent).and_then(|directory| directory.sync_all()),
    )?;
    Ok(())
}
