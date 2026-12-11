use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{self, Component, Path, PathBuf};

use sha2::{Digest as _, Sha256};

use super::format::{Digest, EntryKind, RelativePath, Tree};
use super::native::{EntryMetadata, Permissions};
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
    let mut link_error = None;
    let link_targets: BTreeMap<_, _> = plan
        .links
        .iter()
        .map(|link| (link.path.as_path(), link.target.as_path()))
        .collect();
    for link in &plan.links {
        if let Err(error) = install_link(&plan.target, link, &link_targets) {
            link_error.get_or_insert(error);
        }
    }
    for (directory, metadata) in plan.directory_metadata.into_iter().rev() {
        if !metadata.is_empty() {
            check_path(&directory, true)?;
            let handle = at(&directory, fs::File::open(&directory))?;
            apply_metadata(&directory, &handle, metadata)?;
        }
    }
    if let Some(error) = link_error {
        return Err(error);
    }
    Ok((count, logical_bytes))
}

struct RestorePlan {
    target: PathBuf,
    directories: BTreeSet<PathBuf>,
    files: Vec<FilePlan>,
    links: Vec<LinkPlan>,
    directory_metadata: BTreeMap<PathBuf, EntryMetadata>,
}

struct LinkPlan {
    path: PathBuf,
    target: PathBuf,
    directory: bool,
}

struct FilePlan {
    path: PathBuf,
    content: Digest,
    length: u64,
    chunks: Vec<Digest>,
    metadata: EntryMetadata,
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
    let mut links = Vec::new();
    let mut directory_metadata = BTreeMap::new();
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
                directory_metadata.insert(path.clone(), entry.metadata);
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
                    metadata: entry.metadata,
                });
            }
            EntryKind::Symlink { target, directory } => {
                links.push(LinkPlan {
                    path: path.clone(),
                    target: target.to_os()?.into(),
                    directory,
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
    for link in &links {
        if directories.contains(&link.path) {
            return Err(SnapshotError::Integrity(format!(
                "symbolic link is also a directory: {}",
                link.path.display()
            )));
        }
        check_path(&link.path, false)?;
    }
    Ok(RestorePlan {
        target,
        directories,
        files,
        links,
        directory_metadata,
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
    apply_metadata(&file.path, temporary.as_file(), file.metadata)?;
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

fn install_link(
    root: &Path,
    link: &LinkPlan,
    link_targets: &BTreeMap<&Path, &Path>,
) -> Result<(), SnapshotError> {
    at(&link.path, verify_link_target(root, link, link_targets))?;
    #[cfg(unix)]
    let result = {
        let _ = link.directory;
        std::os::unix::fs::symlink(&link.target, &link.path)
    };
    #[cfg(windows)]
    let result = if link.directory {
        std::os::windows::fs::symlink_dir(&link.target, &link.path)
    } else {
        std::os::windows::fs::symlink_file(&link.target, &link.path)
    };
    #[cfg(not(any(unix, windows)))]
    let result = Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Symbolic links are unavailable",
    ));
    at(&link.path, result)
}

enum LinkPart {
    Name(OsString),
    Parent,
}

fn add_link_parts(path: &Path, pending: &mut VecDeque<LinkPart>) -> io::Result<()> {
    for part in path.components().rev() {
        match part {
            Component::Normal(name) => pending.push_front(LinkPart::Name(name.to_owned())),
            Component::ParentDir => pending.push_front(LinkPart::Parent),
            Component::CurDir => {}
            _ => return Err(escaping_link()),
        }
    }
    Ok(())
}

fn verify_link_target(
    root: &Path,
    link: &LinkPlan,
    link_targets: &BTreeMap<&Path, &Path>,
) -> io::Result<()> {
    let parent = link
        .path
        .parent()
        .expect("validated relative path has a parent");
    let mut resolved = parent
        .strip_prefix(root)
        .map_err(io::Error::other)?
        .to_owned();
    let mut pending = VecDeque::new();
    add_link_parts(&link.target, &mut pending)?;
    let mut expansions = 0;
    while let Some(part) = pending.pop_front() {
        match part {
            LinkPart::Parent if !resolved.pop() => return Err(escaping_link()),
            LinkPart::Parent => {}
            LinkPart::Name(name) => {
                let path = root.join(&resolved).join(&name);
                let target = if let Some(target) = link_targets.get(path.as_path()) {
                    Some(target.to_path_buf())
                } else {
                    match fs::symlink_metadata(&path) {
                        Ok(metadata) if metadata.is_symlink() => Some(fs::read_link(&path)?),
                        Ok(_) => None,
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                            ) =>
                        {
                            None
                        }
                        Err(error) => return Err(error),
                    }
                };
                if let Some(target) = target {
                    expansions += 1;
                    if expansions > 40 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "Symbolic link target contains too many links",
                        ));
                    }
                    add_link_parts(&target, &mut pending)?;
                } else {
                    resolved.push(name);
                }
            }
        }
    }
    Ok(())
}

fn escaping_link() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "Symbolic link target escapes the restore directory",
    )
}

fn apply_metadata(
    path: &Path,
    file: &fs::File,
    metadata: EntryMetadata,
) -> Result<(), SnapshotError> {
    if let Some(modified) = metadata.modified {
        let timestamp = modified.to_system().ok_or_else(|| {
            SnapshotError::Integrity(format!("invalid modification time for {}", path.display()))
        })?;
        at(path, file.set_modified(timestamp))?;
        if at(path, at(path, file.metadata())?.modified())? != timestamp {
            return Err(SnapshotError::io(
                path,
                io::Error::other("Restored modification time could not be verified"),
            ));
        }
    }
    if let Some(permissions) = metadata.permissions {
        set_permissions(path, file, permissions)?;
    }
    Ok(())
}

fn set_permissions(
    path: &Path,
    file: &fs::File,
    permissions: Permissions,
) -> Result<(), SnapshotError> {
    if matches!(permissions, Permissions::Unix(mode) if mode > 0o777) {
        return Err(SnapshotError::Integrity(format!(
            "invalid permissions for {}",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = match permissions {
            Permissions::Unix(mode) => u32::from(mode),
            Permissions::Windows {
                readonly,
                executable,
            } => match (readonly, executable) {
                (false, false) => 0o644,
                (false, true) => 0o755,
                (true, false) => 0o444,
                (true, true) => 0o555,
            },
        };
        at(path, file.set_permissions(fs::Permissions::from_mode(mode)))?;
        if at(path, file.metadata())?.permissions().mode() & 0o777 == mode {
            return Ok(());
        }
    }
    #[cfg(not(unix))]
    {
        let readonly = match permissions {
            Permissions::Unix(mode) => mode & 0o222 == 0,
            Permissions::Windows { readonly, .. } => readonly,
        };
        let mut projected = at(path, file.metadata())?.permissions();
        projected.set_readonly(readonly);
        at(path, file.set_permissions(projected))?;
        if at(path, file.metadata())?.permissions().readonly() == readonly {
            return Ok(());
        }
    }
    Err(SnapshotError::io(
        path,
        io::Error::other("Restored permissions could not be verified"),
    ))
}
