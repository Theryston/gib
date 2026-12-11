#[path = "restore_target/fs.rs"]
mod fs;
#[path = "restore_target/metadata.rs"]
mod metadata;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::ops::ControlFlow;
use std::path::{Component, Path, PathBuf};

use sha2::{Digest as _, Sha256};

use self::fs::{Anchor, Directory, EntryState, Fingerprint, Temporary, fingerprint};
use self::metadata::Projection;
use super::format::{Digest, EntryKind, Tree, native_component};
use super::native::EntryMetadata;
use super::{
    RestoreFailure, RestorePhase, RestoreProgress, RestoreWarning, RestoreWarningKind,
    SnapshotError, at, locator, pack,
};
use crate::Storage;
use crate::storage::PackCache;

#[derive(Default)]
pub(super) struct Applied {
    pub canceled: bool,
    pub file_count: u64,
    pub logical_bytes: u64,
    files_checked: usize,
    files_total: usize,
    bytes_checked: u64,
    bytes_total: u64,
    pub restored_paths: Vec<PathBuf>,
    pub created_directories: Vec<PathBuf>,
    pub unchanged_paths: Vec<PathBuf>,
    pub failures: Vec<RestoreFailure>,
    pub warnings: Vec<RestoreWarning>,
}

impl Applied {
    async fn proceed(
        &self,
        report: &mut impl FnMut(RestoreProgress<'_>) -> ControlFlow<()>,
        phase: RestorePhase,
        path: Option<&Path>,
    ) -> bool {
        tokio::task::consume_budget().await;
        report(RestoreProgress {
            phase,
            path,
            file_count: self.file_count,
            logical_bytes: self.logical_bytes,
            files_checked: self.files_checked,
            files_total: self.files_total,
            bytes_checked: self.bytes_checked,
            bytes_total: self.bytes_total,
        })
        .is_continue()
    }

    fn stop(mut self) -> Self {
        self.canceled = true;
        self
    }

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

pub(super) fn prepare(
    storage: &Storage,
    target: &Path,
    tree: Tree,
) -> Result<RestorePlan, SnapshotError> {
    let mut outcome = Applied::default();
    let mut plan = plan(storage, target, tree, &mut outcome)?;
    let root = at(&plan.target, plan.anchor.existing_target(&plan.target))?;
    let mut observed = BTreeMap::new();
    let mut collisions = Vec::new();

    for (path, metadata) in &mut plan.directories {
        let state = inspect(root.as_ref(), path);
        let absolute = plan.target.join(path);
        match &state {
            Ok(EntryState::Directory { id, .. }) => {
                reject_repository_id(plan.repository, Some(*id), &absolute)?;
                if let Some(entry) = metadata {
                    let result = (|| {
                        let root = root.as_ref().expect("existing target");
                        let directory = at(&absolute, root.open_relative(path))?;
                        let projection = Projection::new(&absolute, *entry, true)?;
                        let actual = at(&absolute, directory.file().metadata())?;
                        at(&absolute, projection.matches(&actual))
                    })();
                    match result {
                        Ok(false) => collisions.push(path.clone()),
                        Ok(true) => {}
                        Err(error) => {
                            outcome.failure(path.clone(), error);
                            *metadata = None;
                        }
                    }
                }
            }
            Ok(EntryState::Missing) | Err(_) => {}
            Ok(_) => collisions.push(path.clone()),
        }
        observed.insert(path.clone(), state.ok());
    }

    let mut inspected_files = Vec::with_capacity(plan.files.len());
    for mut file in plan.files {
        let state = inspect(root.as_ref(), &file.path);
        match state {
            Ok(EntryState::File(fingerprint)) => {
                let absolute = plan.target.join(&file.path);
                let root = root.as_ref().expect("existing target");
                let existing = match inspect_file(root, &file) {
                    Ok(Some(existing)) if existing.fingerprint == fingerprint => existing,
                    Ok(_) => return Err(SnapshotError::io(absolute, fs::changed())),
                    Err(error) => {
                        outcome.failure(file.path.clone(), SnapshotError::io(absolute, error));
                        observed.insert(file.path, Some(EntryState::File(fingerprint)));
                        continue;
                    }
                };
                if !existing.same_bytes || !existing.same_metadata {
                    collisions.push(file.path.clone());
                }
                file.existing = Some(existing);
            }
            Ok(EntryState::Missing) | Err(_) => {}
            Ok(_) => collisions.push(file.path.clone()),
        }
        observed.insert(file.path.clone(), state.ok());
        inspected_files.push(file);
    }
    plan.files = inspected_files;
    for link in &plan.links {
        let state = inspect(root.as_ref(), &link.path);
        match &state {
            Ok(EntryState::Link(current)) if current == &link.target => {}
            Ok(EntryState::Missing) | Err(_) => {}
            Ok(_) => collisions.push(link.path.clone()),
        }
        observed.insert(link.path.clone(), state.ok());
    }
    collisions.sort_unstable();
    plan.observed = observed;
    plan.collisions = collisions;
    plan.outcome = outcome;
    Ok(plan)
}

pub(super) struct RestorePlan {
    requested_target: PathBuf,
    target: PathBuf,
    anchor: Anchor,
    repository: Option<(u64, u64)>,
    directories: BTreeMap<PathBuf, Option<EntryMetadata>>,
    files: Vec<FilePlan>,
    links: Vec<LinkPlan>,
    observed: BTreeMap<PathBuf, Option<EntryState>>,
    collisions: Vec<PathBuf>,
    outcome: Applied,
}

impl RestorePlan {
    pub(super) fn target(&self) -> &Path {
        &self.target
    }

    pub(super) fn collisions(&self) -> &[PathBuf] {
        &self.collisions
    }

    pub(super) async fn apply(
        self,
        storage: &Storage,
        locator: &mut locator::Reader<'_>,
        overwrite: bool,
        report: &mut impl FnMut(RestoreProgress<'_>) -> ControlFlow<()>,
    ) -> Result<Applied, SnapshotError> {
        if !overwrite && let Some(path) = self.collisions.first() {
            return Err(SnapshotError::io(self.target.join(path), collision()));
        }
        if at(
            &self.requested_target,
            fs::absolute_target(&self.requested_target),
        )? != self.target
            || at(&self.target, Anchor::observe(&self.target))? != self.anchor
        {
            return Err(SnapshotError::io(&self.target, fs::changed()));
        }
        let existing = at(&self.target, self.anchor.existing_target(&self.target))?;
        for (path, expected) in &self.observed {
            if inspect(existing.as_ref(), path).ok().as_ref() != expected.as_ref() {
                return Err(SnapshotError::io(self.target.join(path), fs::changed()));
            }
        }
        let mut outcome = self.outcome;
        outcome.files_total = self.files.len();
        outcome.bytes_total = self
            .files
            .iter()
            .fold(0u64, |total, file| total.saturating_add(file.length));
        if !outcome.proceed(report, RestorePhase::Preparing, None).await {
            return Ok(outcome.stop());
        }
        let root = match existing {
            Some(root) => root,
            None => at(&self.target, self.anchor.create_target(&self.target))?,
        };
        let mut directories = Vec::new();
        let mut destination = Destination {
            path: &self.target,
            states: BTreeMap::from([(PathBuf::new(), at(&self.target, root.state())?)]),
            root,
        };
        for (path, metadata) in self.directories {
            if !outcome
                .proceed(report, RestorePhase::Directory, Some(&path))
                .await
            {
                return Ok(outcome.stop());
            }
            let (parent, name) = location(&path);
            let absolute = self.target.join(&path);
            let result = destination
                .open(parent)
                .and_then(|directory| directory.prepare_child(name, self.observed[&path].as_ref()));
            match result {
                Ok((state, created)) => {
                    destination.states.insert(path.clone(), state.clone());
                    if created {
                        outcome.created_directories.push(path.clone());
                    }
                    if let Some(metadata) = metadata {
                        directories.push((path, metadata, created));
                    }
                }
                Err(error) => outcome.failure(path, SnapshotError::io(absolute, error)),
            }
        }

        let mut packs = PackCache::new(pack::MAX_PACK_LENGTH);
        // A verified replacement updates the old inode's change time and link
        // count. Reviewed siblings may use exactly that observed transition.
        let mut unlinked: BTreeMap<_, (Fingerprint, Fingerprint)> = BTreeMap::new();
        for file in self.files {
            if !outcome
                .proceed(report, RestorePhase::File, Some(&file.path))
                .await
            {
                return Ok(outcome.stop());
            }
            outcome.files_checked += 1;
            outcome.bytes_checked = outcome.bytes_checked.saturating_add(file.length);
            if !matches!(
                self.observed[&file.path],
                Some(EntryState::File(_) | EntryState::Missing)
            ) {
                let error = inspect(Some(&destination.root), &file.path)
                    .err()
                    .unwrap_or_else(collision);
                outcome.failure(
                    file.path.clone(),
                    SnapshotError::io(self.target.join(&file.path), error),
                );
                continue;
            }
            let reviewed = file.existing.as_ref().map(|existing| existing.fingerprint);
            let expected = reviewed.map(|original| {
                unlinked
                    .get(&original.id())
                    .filter(|(before, _)| *before == original)
                    .map_or(original, |(_, after)| *after)
            });
            match install(storage, locator, &destination, &file, expected, &mut packs).await {
                Ok(installed) => {
                    if let (Some(original), Some(after)) = (reviewed, installed.unlinked) {
                        unlinked.insert(original.id(), (original, after));
                    }
                    if installed.changed {
                        outcome.file_count += 1;
                        outcome.logical_bytes += file.length;
                    }
                    outcome.warn(&file.path, file.projection.permissions_warning);
                    outcome.warn(&file.path, installed.warning);
                    outcome.complete(file.path, installed.changed);
                }
                Err(error) => outcome.failure(file.path, error),
            }
        }

        let link_targets: BTreeMap<_, _> = self
            .links
            .iter()
            .map(|link| (link.path.as_path(), link.target.as_path()))
            .collect();
        for link in &self.links {
            if !outcome
                .proceed(report, RestorePhase::SymbolicLink, Some(&link.path))
                .await
            {
                return Ok(outcome.stop());
            }
            match install_link(
                &destination,
                link,
                &link_targets,
                self.observed[&link.path].as_ref(),
            ) {
                Ok(changed) => outcome.complete(link.path.clone(), changed),
                Err(error) => outcome.failure(link.path.clone(), error),
            }
        }

        while let Some((path, ..)) = directories.last() {
            if !outcome
                .proceed(report, RestorePhase::DirectoryMetadata, Some(path))
                .await
            {
                return Ok(outcome.stop());
            }
            let (path, metadata, created) = directories.pop().expect("pending directory metadata");
            let absolute = self.target.join(&path);
            let result = (|| {
                let directory = at(&absolute, destination.open(&path))?;
                if metadata.is_empty() {
                    return Ok(created);
                }
                let projected = Projection::new(&absolute, metadata, true)?;
                let existing = at(&absolute, directory.file().metadata())?;
                let update = !at(&absolute, projected.matches(&existing))?;
                if update {
                    at(&absolute, directory.verify_location(&self.target, &path))?;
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
}

struct Destination<'a> {
    path: &'a Path,
    root: Directory,
    states: BTreeMap<PathBuf, EntryState>,
}

impl Destination<'_> {
    fn open(&self, relative: &Path) -> io::Result<Directory> {
        let directory = self.root.open_relative(relative)?;
        if self.states.get(relative) != Some(&directory.state()?) {
            return Err(fs::changed());
        }
        directory.verify_location(self.path, relative)?;
        Ok(directory)
    }
}

fn inspect(root: Option<&Directory>, path: &Path) -> io::Result<EntryState> {
    let Some(root) = root else {
        return Ok(EntryState::Missing);
    };
    let (parent, name) = location(path);
    match root.open_relative(parent) {
        Ok(directory) => directory.entry(name),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(EntryState::Missing),
        Err(error) => Err(error),
    }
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
    outcome: &mut Applied,
) -> Result<RestorePlan, SnapshotError> {
    let requested_target = at(target, std::path::absolute(target))?;
    let target = at(&requested_target, fs::absolute_target(&requested_target))?;
    let anchor = at(&target, Anchor::observe(&target))?;
    let repository = storage
        .backend
        .local_root()
        .map(|path| {
            let path = at(path, path.canonicalize())?;
            at(
                &path,
                Directory::root(&path).and_then(|directory| directory.id()),
            )
        })
        .transpose()?;
    if repository.is_some() {
        for ancestor in target.ancestors() {
            match Directory::root(ancestor) {
                Ok(directory) => {
                    reject_repository_id(
                        repository,
                        Some(at(ancestor, directory.id())?),
                        ancestor,
                    )?;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(SnapshotError::io(ancestor, error)),
            }
        }
    }
    let mut directories = BTreeMap::new();
    let mut files = Vec::new();
    let mut links = Vec::new();
    let mut paths = BTreeSet::new();
    for entry in tree.entries {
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
        requested_target,
        target,
        anchor,
        repository,
        directories,
        files,
        links,
        observed: BTreeMap::new(),
        collisions: Vec::new(),
        outcome: Applied::default(),
    })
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

fn reject_repository_id(
    repository: Option<(u64, u64)>,
    observed: Option<(u64, u64)>,
    path: &Path,
) -> Result<(), SnapshotError> {
    if repository.is_some() && repository == observed {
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

#[derive(Default)]
struct InstalledFile {
    changed: bool,
    warning: Option<RestoreWarningKind>,
    unlinked: Option<Fingerprint>,
}

async fn install(
    storage: &Storage,
    locator: &mut locator::Reader<'_>,
    destination: &Destination<'_>,
    file: &FilePlan,
    expected: Option<Fingerprint>,
    packs: &mut PackCache,
) -> Result<InstalledFile, SnapshotError> {
    let absolute = destination.path.join(&file.path);
    let (parent, name) = location(&file.path);
    let directory = at(&absolute, destination.open(parent))?;
    let validate = || {
        at(
            &absolute,
            directory.verify_location(destination.path, parent),
        )?;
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
        return Ok(InstalledFile::default());
    }

    let temporary = at(&absolute, Temporary::new(&directory))?;
    let same_bytes = file
        .existing
        .as_ref()
        .is_some_and(|existing| existing.same_bytes);
    let mut replaced = None;
    if same_bytes || expected.is_some_and(Fingerprint::has_other_links) {
        let local = at(&absolute, directory.open_file(name))?;
        if Some(at(&absolute, fingerprint(&local))?) != expected {
            return Err(SnapshotError::io(&absolute, fs::changed()));
        }
        replaced = Some(local);
    }
    if same_bytes {
        let local = replaced.as_mut().expect("opened existing file");
        if !at(
            &absolute,
            stream_is_verified(&mut *local, temporary.file(), file),
        )? || Some(at(&absolute, fingerprint(local))?) != expected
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
    at(
        &absolute,
        directory.verify_location(destination.path, parent),
    )?;
    at(&absolute, temporary.install(name, expected))?;
    let unlinked = expected
        .filter(|before| before.has_other_links())
        .and_then(|before| {
            let after = fingerprint(replaced.as_ref()?).ok()?;
            before.matches_after_unlink(after).then_some(after)
        });
    Ok(InstalledFile {
        changed: true,
        warning,
        unlinked,
    })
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
    destination: &Destination<'_>,
    link: &LinkPlan,
    link_targets: &BTreeMap<&Path, &Path>,
    expected: Option<&EntryState>,
) -> Result<bool, SnapshotError> {
    let absolute = destination.path.join(&link.path);
    let (parent, name) = location(&link.path);
    let directory = at(&absolute, destination.open(parent))?;
    let target = at(
        &absolute,
        resolve_link_target(&destination.root, link, link_targets),
    )?;
    let target_directory = at(
        &absolute,
        link_directory(&destination.root, &target, link.directory),
    )?;
    at(
        &absolute,
        directory.verify_location(destination.path, parent),
    )?;
    let current = at(&absolute, directory.entry(name))?;
    if Some(&current) != expected {
        return Err(SnapshotError::io(&absolute, fs::changed()));
    }
    match current {
        EntryState::Link(current) if current == link.target => return Ok(false),
        EntryState::Missing => {}
        _ => return Err(SnapshotError::io(&absolute, collision())),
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
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        let component = resolved.join(&name);
                        if let Some(target) = link_targets.get(component.as_path()) {
                            Some((*target).to_owned())
                        } else {
                            // An absent name can be a not-yet-installed alias on a filesystem
                            // that treats multiple spellings as the same name. Its depth would
                            // change the meaning of a later `..`.
                            if pending.iter().any(|part| matches!(part, LinkPart::Parent)) {
                                return Err(escaping_link());
                            }
                            None
                        }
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
