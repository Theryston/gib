#[path = "restore_target/fs.rs"]
mod fs;
#[path = "restore_target/metadata.rs"]
mod metadata;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::path::{self, Component, Path, PathBuf};

use sha2::{Digest as _, Sha256};

use self::fs::{Directory, Fingerprint, Temporary, fingerprint};
use self::metadata::Projection;
use super::format::{Digest, EntryKind, RelativePath, Tree, native_component};
use super::native::EntryMetadata;
use super::{
    RestoreFailure, RestoreWarning, RestoreWarningKind, SnapshotError, at, locator, pack, source,
};
use crate::Storage;
use crate::storage::PackCache;

#[derive(Default)]
pub(super) struct Applied {
    pub file_count: u64,
    pub logical_bytes: u64,
    pub restored_paths: Vec<PathBuf>,
    pub unchanged_paths: Vec<PathBuf>,
    pub failures: Vec<RestoreFailure>,
    pub warnings: Vec<RestoreWarning>,
}

impl Applied {
    fn failure(&mut self, path: PathBuf, error: SnapshotError) {
        self.failures.push(RestoreFailure { path, error });
    }

    fn complete(&mut self, path: PathBuf, changed: bool) {
        if changed {
            self.restored_paths.push(path);
        } else {
            self.unchanged_paths.push(path);
        }
    }

    fn warn(&mut self, path: &Path, kind: Option<RestoreWarningKind>) {
        if let Some(kind) = kind {
            self.warnings.push(RestoreWarning {
                path: path.to_owned(),
                kind,
            });
        }
    }
}

pub(super) async fn restore(
    storage: &Storage,
    target: &Path,
    tree: Tree,
    locator: &mut locator::Reader<'_>,
    selection: Option<RelativePath>,
    overwrite: bool,
) -> Result<Applied, SnapshotError> {
    let mut outcome = Applied::default();
    let mut plan = plan(storage, target, tree, selection, &mut outcome)?;
    let root = match Directory::root(&plan.target, false) {
        Ok(root) => Some(root),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(SnapshotError::io(&plan.target, error)),
    };
    if let Some(root) = &root {
        inspect_existing(root, &mut plan, overwrite, &mut outcome)?;
    }

    let root = match root {
        Some(root) => root,
        None => at(&plan.target, Directory::root(&plan.target, true))?,
    };
    let mut directories = Vec::new();
    for (path, metadata) in plan.directories {
        let (parent, name) = location(&path);
        let absolute = plan.target.join(&path);
        let result = root.open_relative(parent).and_then(|directory| {
            directory.verify_location(&plan.target, parent)?;
            let (directory, created) = directory.ensure_child(name)?;
            Ok((directory.id()?, created))
        });
        match result {
            Ok((id, created)) => {
                if let Some(metadata) = metadata {
                    directories.push((path, metadata, id, created));
                }
            }
            Err(error) => outcome.failure(path, SnapshotError::io(absolute, error)),
        }
    }

    let mut packs = PackCache::new(pack::MAX_PACK_LENGTH);
    for file in plan.files {
        match install(storage, locator, &root, &plan.target, &file, &mut packs).await {
            Ok((changed, time_warning)) => {
                if changed {
                    outcome.file_count += 1;
                    outcome.logical_bytes += file.length;
                }
                outcome.warn(&file.path, file.projection.permissions_warning);
                outcome.warn(&file.path, time_warning);
                outcome.complete(file.path, changed);
            }
            Err(error) => outcome.failure(file.path, error),
        }
    }

    let link_targets: BTreeMap<_, _> = plan
        .links
        .iter()
        .map(|link| (link.path.as_path(), link.target.as_path()))
        .collect();
    for link in &plan.links {
        match install_link(&root, &plan.target, link, &link_targets) {
            Ok(changed) => outcome.complete(link.path.clone(), changed),
            Err(error) => outcome.failure(link.path.clone(), error),
        }
    }

    for (path, metadata, id, created) in directories.into_iter().rev() {
        let absolute = plan.target.join(&path);
        let result = (|| {
            let directory = at(&absolute, root.open_relative(&path))?;
            if at(&absolute, directory.id())? != id {
                return Err(SnapshotError::io(&absolute, fs::changed()));
            }
            if metadata.is_empty() {
                return Ok(created);
            }
            let projected = Projection::new(&absolute, metadata, true)?;
            let existing = at(&absolute, directory.file().metadata())?;
            let update = !at(&absolute, projected.matches(&existing))?;
            if update {
                at(&absolute, directory.verify_location(&plan.target, &path))?;
                projected.apply(&absolute, directory.file())?;
            }
            Ok(created || update)
        })();
        match result {
            Ok(changed) => outcome.complete(path, changed),
            Err(error) => outcome.failure(path, error),
        }
    }

    Ok(outcome)
}

struct RestorePlan {
    target: PathBuf,
    directories: BTreeMap<PathBuf, Option<EntryMetadata>>,
    files: Vec<FilePlan>,
    links: Vec<LinkPlan>,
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
    projection: Projection,
    existing: Option<ExistingFile>,
}

struct ExistingFile {
    fingerprint: Fingerprint,
    same_bytes: bool,
    same_metadata: bool,
}

fn plan(
    storage: &Storage,
    target: &Path,
    tree: Tree,
    selection: Option<RelativePath>,
    outcome: &mut Applied,
) -> Result<RestorePlan, SnapshotError> {
    let absolute = at(target, path::absolute(target))?;
    match std::fs::symlink_metadata(&absolute) {
        Ok(metadata) if !metadata.is_dir() => {
            return Err(SnapshotError::io(&absolute, collision()));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(SnapshotError::io(&absolute, error)),
    }
    let target = at(&absolute, source::resolve_location(&absolute))?;
    let repository = storage
        .backend
        .local_root()
        .map(|path| at(path, path.canonicalize()))
        .transpose()?;
    reject_repository_target(repository.as_deref(), &target)?;
    let mut directories = BTreeMap::new();
    let mut files = Vec::new();
    let mut links = Vec::new();
    let mut paths = BTreeSet::new();
    let mut found = selection.is_none();
    for entry in tree.entries {
        if selection
            .as_ref()
            .is_some_and(|path| !entry.path.starts_with(path))
        {
            continue;
        }
        found = true;
        let path = match entry.path.to_path() {
            Ok(path) => path,
            Err(error) => {
                outcome.failure(entry.path.diagnostic_path(), error);
                continue;
            }
        };
        if !paths.insert(path.clone()) {
            return Err(SnapshotError::Integrity(format!(
                "duplicate tree entry {}",
                path.display()
            )));
        }
        let absolute = target.join(&path);
        reject_repository_target(repository.as_deref(), &absolute)?;
        for parent in path
            .ancestors()
            .skip(1)
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            directories.entry(parent.to_owned()).or_insert(None);
        }
        match entry.kind {
            EntryKind::Directory => {
                directories.insert(path, Some(entry.metadata));
            }
            EntryKind::File {
                content,
                length,
                chunks,
            } => match Projection::new(&absolute, entry.metadata, false) {
                Ok(projection) => files.push(FilePlan {
                    path,
                    content,
                    length,
                    chunks,
                    projection,
                    existing: None,
                }),
                Err(error) => outcome.failure(path, error),
            },
            EntryKind::Symlink { target, directory } => match target.to_os() {
                Ok(target) => links.push(LinkPlan {
                    path,
                    target: target.into(),
                    directory,
                }),
                Err(error) => outcome.failure(path, error),
            },
        }
    }
    if !found && let Some(selection) = selection {
        return Err(SnapshotError::PathNotFound(selection.to_path()?));
    }
    for path in files
        .iter()
        .map(|file| &file.path)
        .chain(links.iter().map(|link| &link.path))
    {
        if directories.contains_key(path) {
            return Err(SnapshotError::Integrity(format!(
                "entry is also a directory: {}",
                path.display()
            )));
        }
    }
    Ok(RestorePlan {
        target,
        directories,
        files,
        links,
    })
}

fn inspect_existing(
    root: &Directory,
    plan: &mut RestorePlan,
    overwrite: bool,
    outcome: &mut Applied,
) -> Result<(), SnapshotError> {
    let mut inspected = Vec::with_capacity(plan.files.len());
    for mut file in plan.files.drain(..) {
        let absolute = plan.target.join(&file.path);
        match inspect_file(root, &file) {
            Ok(existing) => file.existing = existing,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                outcome.failure(file.path, SnapshotError::io(absolute, error));
                continue;
            }
        }
        if !overwrite
            && file
                .existing
                .as_ref()
                .is_some_and(|state| !state.same_bytes || !state.same_metadata)
        {
            return Err(SnapshotError::io(absolute, collision()));
        }
        inspected.push(file);
    }
    plan.files = inspected;
    Ok(())
}

fn inspect_file(root: &Directory, file: &FilePlan) -> io::Result<Option<ExistingFile>> {
    let (parent, name) = location(&file.path);
    let directory = root.open_relative(parent)?;
    let Some(observed) = directory.existing_file(name)? else {
        return Ok(None);
    };
    let mut result = ExistingFile {
        fingerprint: observed,
        same_bytes: false,
        same_metadata: false,
    };
    if observed.length != file.length {
        return Ok(Some(result));
    }
    let mut existing = match directory.open_file(name) {
        Ok(handle) => handle,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => return Ok(Some(result)),
        Err(error) => return Err(error),
    };
    if fingerprint(&existing)? != observed {
        return Err(fs::changed());
    }
    result.same_metadata = file.projection.matches(&existing.metadata()?)?;
    result.same_bytes = stream_is_verified(&mut existing, io::sink(), file)?;
    if fingerprint(&existing)? != observed || directory.existing_file(name)? != Some(observed) {
        return Err(fs::changed());
    }
    Ok(Some(result))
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

fn collision() -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        "Restore destination already exists with different contents or metadata",
    )
}

fn location(path: &Path) -> (&Path, &OsStr) {
    (
        path.parent().expect("validated relative path"),
        path.file_name().expect("validated relative name"),
    )
}

async fn install(
    storage: &Storage,
    locator: &mut locator::Reader<'_>,
    root: &Directory,
    root_path: &Path,
    file: &FilePlan,
    packs: &mut PackCache,
) -> Result<(bool, Option<RestoreWarningKind>), SnapshotError> {
    let absolute = root_path.join(&file.path);
    let (parent, name) = location(&file.path);
    let directory = at(&absolute, root.open_relative(parent))?;
    let expected = file.existing.as_ref().map(|state| state.fingerprint);
    let validate = || {
        at(&absolute, directory.verify_location(root_path, parent))?;
        if at(&absolute, directory.existing_file(name))? != expected {
            return Err(SnapshotError::io(&absolute, fs::changed()));
        }
        Ok(())
    };
    validate()?;
    if file
        .existing
        .as_ref()
        .is_some_and(|state| state.same_bytes && state.same_metadata)
    {
        return Ok((false, None));
    }

    let temporary = at(&absolute, Temporary::new(&directory))?;
    if let Some(existing) = &file.existing
        && existing.same_bytes
    {
        let mut local = at(&absolute, directory.open_file(name))?;
        if at(&absolute, fingerprint(&local))? != existing.fingerprint
            || !at(
                &absolute,
                stream_is_verified(&mut local, temporary.file(), file),
            )?
            || at(&absolute, fingerprint(&local))? != existing.fingerprint
        {
            return Err(SnapshotError::io(&absolute, fs::changed()));
        }
    } else {
        let mut hash = Sha256::new();
        let mut length = 0u64;
        for chunk in &file.chunks {
            let record = locator.get(*chunk).await?.ok_or_else(|| {
                SnapshotError::Integrity(format!("no pack location for chunk {chunk}"))
            })?;
            let bytes = pack::read_record(storage, record, *chunk, packs).await?;
            length = length
                .checked_add(bytes.len() as u64)
                .filter(|length| *length <= file.length)
                .ok_or_else(|| {
                    SnapshotError::Integrity(format!("length mismatch for {}", absolute.display()))
                })?;
            hash.update(&bytes);
            at(&absolute, temporary.file().write_all(&bytes))?;
        }
        if length != file.length || hash.finalize().as_slice() != file.content.as_bytes() {
            return Err(SnapshotError::Integrity(format!(
                "checksum mismatch for {}",
                absolute.display()
            )));
        }
    }
    let warning = file.projection.apply(&absolute, temporary.file())?;
    at(&absolute, temporary.file().sync_all())?;
    at(&absolute, directory.verify_location(root_path, parent))?;
    at(&absolute, temporary.install(name, expected))?;
    Ok((true, warning))
}

fn stream_is_verified(
    mut input: impl Read,
    mut output: impl Write,
    file: &FilePlan,
) -> io::Result<bool> {
    let mut buffer = [0; 64 * 1024];
    let mut hash = Sha256::new();
    let mut length = 0;
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            return Ok(
                length == file.length && hash.finalize().as_slice() == file.content.as_bytes()
            );
        }
        length += count as u64;
        if length > file.length {
            return Ok(false);
        }
        hash.update(&buffer[..count]);
        output.write_all(&buffer[..count])?;
    }
}

fn install_link(
    root: &Directory,
    root_path: &Path,
    link: &LinkPlan,
    link_targets: &BTreeMap<&Path, &Path>,
) -> Result<bool, SnapshotError> {
    let absolute = root_path.join(&link.path);
    let (parent, name) = location(&link.path);
    let directory = at(&absolute, root.open_relative(parent))?;
    let target = at(&absolute, resolve_link_target(root, link, link_targets))?;
    let target_directory = at(&absolute, link_directory(root, &target, link.directory))?;
    at(&absolute, directory.verify_location(root_path, parent))?;
    match directory.link_target(name) {
        Ok(Some(current)) if current == link.target => return Ok(false),
        Ok(_) => return Err(SnapshotError::io(&absolute, collision())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(SnapshotError::io(&absolute, error)),
    }
    at(
        &absolute,
        directory.symlink(name, &link.target, target_directory),
    )?;
    Ok(true)
}

fn link_directory(root: &Directory, target: &Path, recorded: bool) -> io::Result<bool> {
    #[cfg(windows)]
    if !recorded {
        // Unix symbolic links do not carry a file or directory type.
        return match root.open_relative(target) {
            Ok(_) => Ok(true),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        };
    }
    #[cfg(unix)]
    let _ = (root, target);
    Ok(recorded)
}

enum LinkPart {
    Name(OsString),
    Parent,
}

fn add_link_parts(path: &Path, pending: &mut VecDeque<LinkPart>) -> io::Result<()> {
    for part in path.components().rev() {
        match part {
            Component::Normal(name) if native_component(name) => {
                pending.push_front(LinkPart::Name(name.to_owned()));
            }
            Component::ParentDir => pending.push_front(LinkPart::Parent),
            Component::CurDir => {}
            _ => return Err(escaping_link()),
        }
    }
    Ok(())
}

fn resolve_link_target(
    root: &Directory,
    link: &LinkPlan,
    link_targets: &BTreeMap<&Path, &Path>,
) -> io::Result<PathBuf> {
    let mut resolved = location(&link.path).0.to_owned();
    let mut pending = VecDeque::new();
    add_link_parts(&link.target, &mut pending)?;
    let mut expansions = 0;
    while let Some(part) = pending.pop_front() {
        match part {
            LinkPart::Parent if !resolved.pop() => return Err(escaping_link()),
            LinkPart::Parent => {}
            LinkPart::Name(name) => {
                let actual = root
                    .open_relative(&resolved)
                    .and_then(|parent| parent.link_target(&name));
                let target = match actual {
                    Ok(target) => target,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) =>
                    {
                        link_targets
                            .get(resolved.join(&name).as_path())
                            .map(|target| target.to_path_buf())
                    }
                    Err(error) => return Err(error),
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
    Ok(resolved)
}

fn escaping_link() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "Symbolic link target escapes the restore directory",
    )
}
