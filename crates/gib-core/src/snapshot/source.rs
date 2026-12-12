mod cache;
mod fs;

use std::cell::{Cell, RefCell};

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs as std_fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(super) use self::cache::CacheIdentity;
use self::cache::Fingerprints;
pub(super) use self::fs::Fingerprint;
use self::fs::{Directory, Info, Kind};
use super::format::{Digest, EntryKind, RelativePath, Tree, TreeEntry};
use super::native::{EntryMetadata, NativeString, Permissions};
use super::pack::{PackBuilder, StagedFile, Window};
use super::pending::{BackupCancellation, StagedFile as CheckpointFile};
use super::tuning::Limits;
use super::{BackupWarning, SnapshotError, at};
use crate::{BackupExclusion, RepositoryId, Storage};
use serde::{Deserialize, Serialize};

pub(super) struct Captured {
    pub tree: Tree,
    pub unchanged_inventory: bool,
    pub previous_tree: Option<Tree>,
    pub pack: PackBuilder,
    pub file_count: u64,
    pub logical_bytes: u64,
    pub source_bytes_read: u64,
    pub reused_logical_bytes: u64,
    pub warnings: Vec<BackupWarning>,
    pub cache: Option<cache::Cache>,
    pub checkpoint_fingerprints: BTreeMap<RelativePath, Fingerprint>,
}

pub(super) struct SourceRoot {
    path: PathBuf,
    directory: Directory,
}

#[derive(Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct RootIdentity {
    filesystem: Option<fs::Identity>,
    created: Option<super::native::Timestamp>,
}

impl RootIdentity {
    pub(super) fn matches(&self, current: &Self) -> bool {
        #[cfg(windows)]
        if self.filesystem.is_none() {
            // Pending work written without native Windows identities used creation time.
            return self.created.is_some() && self.created == current.created;
        }
        self == current
    }
}

impl SourceRoot {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn identity(&self) -> Result<RootIdentity, SnapshotError> {
        let fingerprint = self.bound_info()?.fingerprint;
        let metadata = at(&self.path, self.path.metadata())?;
        let filesystem = fingerprint.identity;
        let created = metadata
            .created()
            .ok()
            .and_then(super::native::Timestamp::from_system);
        if filesystem.is_none() && created.is_none() {
            return Err(SnapshotError::BackupSourceChanged(self.path.clone()));
        }
        Ok(RootIdentity {
            filesystem,
            created,
        })
    }

    fn bound_info(&self) -> Result<Info, SnapshotError> {
        let opened = at(&self.path, self.directory.info())?;
        let named = at(&self.path, fs::path_info(&self.path))?;
        if !opened.is_same_directory(named) {
            return Err(SnapshotError::BackupSourceChanged(self.path.clone()));
        }
        Ok(opened)
    }
}

pub(super) fn resolve_root(storage: &Storage, source: &Path) -> Result<SourceRoot, SnapshotError> {
    let root = at(source, source.canonicalize())?;
    let directory = at(&root, Directory::root(&root))?;
    if let Some(repository) = storage.backend.local_root() {
        let repository = at(repository, resolve_location(repository))?;
        if root.starts_with(&repository)
            || repository.starts_with(&root)
            || ancestor_matches(&repository, at(&root, directory.info())?)?
            || match Directory::root(&repository) {
                Ok(repository_root) => {
                    ancestor_matches(&root, at(&repository, repository_root.info())?)?
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                Err(error) => return Err(SnapshotError::io(&repository, error)),
            }
        {
            return Err(SnapshotError::OverlappingRoots {
                source: root,
                repository,
            });
        }
    }
    Ok(SourceRoot {
        path: root,
        directory,
    })
}

fn ancestor_matches(path: &Path, directory: Info) -> Result<bool, SnapshotError> {
    if directory.fingerprint.identity.is_none() {
        return Ok(false);
    }
    for ancestor in path.ancestors() {
        match Directory::root(ancestor) {
            Ok(opened) if directory.is_same_directory(at(ancestor, opened.info())?) => {
                return Ok(true);
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(SnapshotError::io(ancestor, error)),
        }
    }
    Ok(false)
}

pub(super) fn resolve_location(path: &Path) -> io::Result<PathBuf> {
    match std_fs::symlink_metadata(path) {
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

pub(super) struct ScanOptions<'a> {
    pub encryption: Option<std::sync::Arc<crate::encryption::Encryption>>,
    pub exclusions: &'a BTreeSet<BackupExclusion>,
    pub local_storage_roots: &'a [PathBuf],
    pub cache_directory: Option<&'a Path>,
    pub reuse_cache: bool,
    pub repository_id: RepositoryId,
    pub predecessor: Option<Digest>,
    pub fallback_reuse: Option<Reuse>,
    pub limits: Limits,
    pub cancellation: &'a BackupCancellation,
    pub operation_id: super::BackupOperationId,
    pub pending_files: BTreeMap<RelativePath, CheckpointFile>,
    pub report: Option<ScanReport>,
}

#[derive(Clone, Copy, Default)]
pub(super) struct ScanActivity {
    pub file_count: u64,
    pub logical_bytes: u64,
    pub source_bytes_read: u64,
}

pub(super) struct ScanReport {
    updates: tokio::sync::watch::Sender<ScanActivity>,
    activity: Cell<ScanActivity>,
    last_update: Cell<Instant>,
}

impl ScanReport {
    pub(super) fn new(updates: tokio::sync::watch::Sender<ScanActivity>) -> Self {
        Self {
            updates,
            activity: Cell::default(),
            last_update: Cell::new(Instant::now()),
        }
    }

    fn update(&self, change: impl FnOnce(&mut ScanActivity)) {
        let mut activity = self.activity.get();
        change(&mut activity);
        self.activity.set(activity);
        let now = Instant::now();
        if now.duration_since(self.last_update.get()) >= Duration::from_millis(200) {
            self.last_update.set(now);
            self.updates.send_replace(activity);
        }
    }
}

fn bound_storage_roots(registered: &[PathBuf]) -> BTreeMap<PathBuf, Option<fs::Identity>> {
    let mut storage_roots = BTreeMap::new();
    for registered in registered {
        if let Ok(path) = resolve_location(registered) {
            let identity = fs::path_info(&path)
                .ok()
                .and_then(|info| info.fingerprint.identity);
            storage_roots.insert(path, identity);
        }
    }
    storage_roots
}

pub(super) fn load_fingerprint_cache(
    root: &SourceRoot,
    directory: &Path,
    repository_id: RepositoryId,
    encryption: Option<std::sync::Arc<crate::encryption::Encryption>>,
    exclusions: &BTreeSet<BackupExclusion>,
    registered: &[PathBuf],
    tree: Digest,
) -> Option<(Digest, Fingerprints)> {
    let identity = root.bound_info().ok()?.fingerprint.identity;
    let cache = cache::Cache::prepare(
        directory,
        &root.path,
        identity,
        repository_id,
        encryption,
        exclusions.iter(),
        bound_storage_roots(registered).into_iter(),
    )?;
    let (fingerprints, _) = cache.load(CacheIdentity::Fingerprints { tree })?;
    Some((cache.scope(), fingerprints))
}

pub(super) fn capture(
    root: &SourceRoot,
    options: ScanOptions<'_>,
    mut send_window: impl FnMut(Window) -> Result<(), SnapshotError>,
) -> Result<Captured, SnapshotError> {
    let storage_roots = bound_storage_roots(options.local_storage_roots);
    let root_info = root.bound_info()?;
    let cache = options
        .cache_directory
        .filter(|_| options.reuse_cache)
        .and_then(|directory| {
            cache::Cache::prepare(
                directory,
                &root.path,
                root_info.fingerprint.identity,
                options.repository_id,
                options.encryption.clone(),
                options.exclusions.iter(),
                storage_roots
                    .iter()
                    .map(|(path, identity)| (path.clone(), *identity)),
            )
        });
    let cache_directory = cache
        .as_ref()
        .map(|cache| cache.directory().to_owned())
        .or_else(|| cache::Cache::location(options.cache_directory?, &root.path));
    let reuse = cache.as_ref().and_then(|cache| {
        if let Some(reuse) = options.fallback_reuse {
            return (reuse.scope == cache.scope()).then_some(reuse);
        }
        let (fingerprints, tree) = cache.load(CacheIdentity::Embedded(options.predecessor?))?;
        Some(Reuse {
            scope: cache.scope(),
            fingerprints,
            tree: tree?,
        })
    });
    let pack = PackBuilder::new(options.limits);
    let policy = ScanPolicy {
        exclusions: options.exclusions,
        storage_roots,
        cache_directory,
        reuse,
        cancellation: options.cancellation,
        operation_id: options.operation_id,
        pending_files: options.pending_files,
        report: options.report,
        send_window: RefCell::new(&mut send_window),
    };
    let mut captured = Captured {
        tree: Tree {
            entries: Vec::new(),
        },
        unchanged_inventory: false,
        previous_tree: None,
        pack,
        file_count: 0,
        logical_bytes: 0,
        source_bytes_read: 0,
        reused_logical_bytes: 0,
        warnings: Vec::new(),
        cache,
        checkpoint_fingerprints: BTreeMap::new(),
    };
    // Pending directories own their tree entries until visited. No directory
    // handle, second pathname inventory or scratch file is needed.
    let mut queue = Vec::new();
    walk_directory(
        root,
        Path::new(""),
        root_info.fingerprint.identity,
        &policy,
        &mut captured,
        &mut queue,
    )?;
    while let Some((entry, identity)) = queue.pop() {
        let path = entry.path.to_path()?;
        captured.tree.entries.push(entry);
        walk_directory(root, &path, identity, &policy, &mut captured, &mut queue)?;
    }
    root.bound_info()?;
    if let (Some(cache), Some(reuse)) = (&mut captured.cache, &policy.reuse) {
        cache.fingerprints_unchanged = cache.entries == reuse.fingerprints;
    }
    captured
        .tree
        .entries
        .sort_unstable_by(|left, right| left.path.cmp(&right.path));
    if let Some(reuse) = policy.reuse {
        captured.unchanged_inventory = reuse.tree.entries == captured.tree.entries;
        if !captured.unchanged_inventory {
            captured.previous_tree = Some(reuse.tree);
        }
    }
    Ok(captured)
}

pub(super) struct Reuse {
    pub scope: Digest,
    pub fingerprints: Fingerprints,
    pub tree: Tree,
}

struct ReusedFile {
    kind: EntryKind,
    needs_checkpoint: bool,
}

struct ScanPolicy<'a> {
    exclusions: &'a BTreeSet<BackupExclusion>,
    storage_roots: BTreeMap<PathBuf, Option<fs::Identity>>,
    cache_directory: Option<PathBuf>,
    reuse: Option<Reuse>,
    cancellation: &'a BackupCancellation,
    operation_id: super::BackupOperationId,
    pending_files: BTreeMap<RelativePath, CheckpointFile>,
    report: Option<ScanReport>,
    send_window: RefCell<&'a mut dyn FnMut(Window) -> Result<(), SnapshotError>>,
}

impl ScanPolicy<'_> {
    fn prune_directory(&self, path: &Path, info: Info) -> bool {
        self.cache_directory.as_deref() == Some(path)
            || self.storage_roots.contains_key(path)
            || info.fingerprint.identity.is_some_and(|identity| {
                self.storage_roots
                    .values()
                    .any(|registered| *registered == Some(identity))
            })
    }

    fn cached_entry(&self, path: &RelativePath, fingerprint: Fingerprint) -> Option<ReusedFile> {
        if let Some(file) = self.pending_files.get(path)
            && file.fingerprint == fingerprint
        {
            return Some(ReusedFile {
                kind: file.kind.clone(),
                needs_checkpoint: true,
            });
        }
        let reuse = self.reuse.as_ref()?;
        if !fingerprint.is_trustworthy() || reuse.fingerprints.get(path) != Some(&fingerprint) {
            return None;
        }
        let index = reuse
            .tree
            .entries
            .binary_search_by(|entry| entry.path.cmp(path))
            .ok()?;
        let EntryKind::File {
            content,
            length,
            chunks,
        } = &reuse.tree.entries[index].kind
        else {
            return None;
        };
        // A matching fingerprint proves the cached file is current. Its
        // references come from the checksummed tree of the committed generation,
        // which established their reachability at publication.
        if *length != fingerprint.length || (*length == 0) != chunks.is_empty() {
            return None;
        }
        Some(ReusedFile {
            kind: EntryKind::File {
                content: *content,
                length: *length,
                chunks: chunks.clone(),
            },
            // The committed tree already owns these references. If source
            // reuse is unavailable on continuation, the file can be rescanned.
            needs_checkpoint: false,
        })
    }
}

fn walk_directory(
    root: &SourceRoot,
    parent: &Path,
    expected: Option<fs::Identity>,
    policy: &ScanPolicy<'_>,
    captured: &mut Captured,
    queue: &mut Vec<(TreeEntry, Option<fs::Identity>)>,
) -> Result<(), SnapshotError> {
    let path = root.path.join(parent);
    let directory = at(&path, root.directory.open_relative(parent))?;
    let before = at(&path, directory.info())?;
    if before.kind != Kind::Directory || before.fingerprint.identity != expected {
        return Err(unstable(&path));
    }
    for name in at(&path, directory.names())? {
        policy.cancellation.check(Some(policy.operation_id))?;
        let name = at(&path, name)?;
        if policy.exclusions.contains(name.as_os_str()) {
            continue;
        }
        let relative = parent.join(&name);
        let absolute = path.join(&name);
        let path_in_tree = RelativePath::from_path(&relative)?;
        if let Some((kind, metadata, info)) = capture_entry(
            &directory,
            &name,
            &absolute,
            &path_in_tree,
            policy,
            captured,
        )? {
            let entry = TreeEntry {
                path: path_in_tree,
                kind,
                metadata,
            };
            if info.kind == Kind::Directory {
                queue.push((entry, info.fingerprint.identity));
            } else {
                captured.tree.entries.push(entry);
            }
        }
    }
    // If the directory was moved outside the root during the scan, a saved
    // handle could still read it. Confirm the name still identifies it.
    let after = at(
        &path,
        root.directory
            .open_relative(parent)
            .and_then(|directory| directory.info()),
    )?;
    if !before.is_same_directory(after) {
        return Err(unstable(&path));
    }
    Ok(())
}

fn capture_entry(
    parent: &Directory,
    name: &OsStr,
    path: &Path,
    path_in_tree: &RelativePath,
    policy: &ScanPolicy<'_>,
    captured: &mut Captured,
) -> Result<Option<(EntryKind, EntryMetadata, Info)>, SnapshotError> {
    for _ in 0..3 {
        let Some(info) = inspect(parent, name, path)? else {
            return Ok(None);
        };
        let fingerprint = info.fingerprint;
        let (kind, metadata) = match info.kind {
            Kind::Directory if policy.prune_directory(path, info) => return Ok(None),
            Kind::Directory => (
                EntryKind::Directory,
                EntryMetadata {
                    permissions: fingerprint.mode.map(Permissions::Unix),
                    modified: None,
                },
            ),
            Kind::Unsupported(entry_type) => {
                captured.warnings.push(BackupWarning::UnsupportedEntry {
                    path: path_in_tree.to_path()?,
                    entry_type,
                });
                return Ok(None);
            }
            Kind::Symlink { directory } => {
                let target = match parent.read_link(name) {
                    Ok(target) => target,
                    Err(error) => {
                        if entry_changed(parent, name, path, info)? {
                            continue;
                        }
                        return Err(SnapshotError::io(path, error));
                    }
                };
                if entry_changed(parent, name, path, info)? {
                    continue;
                }
                (
                    EntryKind::Symlink {
                        target: NativeString::from_os(target.as_os_str()),
                        directory,
                    },
                    EntryMetadata::default(),
                )
            }
            Kind::Regular => {
                let (kind, metadata, needs_checkpoint) =
                    if let Some(cached) = policy.cached_entry(path_in_tree, fingerprint) {
                        let Some(file) = open_listed_file(parent, name, path, info)? else {
                            continue;
                        };
                        let actual = at(path, fs::file_info(&file))?;
                        if actual != info || entry_changed(parent, name, path, info)? {
                            continue;
                        }
                        captured.reused_logical_bytes += fingerprint.length;
                        (cached.kind, actual.fingerprint, cached.needs_checkpoint)
                    } else {
                        let Some((staged, actual)) = read_stable_file(
                            parent,
                            name,
                            path,
                            info,
                            &mut captured.source_bytes_read,
                            &mut captured.pack,
                            policy,
                        )?
                        else {
                            continue;
                        };
                        (
                            EntryKind::File {
                                content: staged.content,
                                length: staged.length,
                                chunks: staged.chunks,
                            },
                            actual,
                            true,
                        )
                    };
                captured.file_count += 1;
                captured.logical_bytes += fingerprint.length;
                if let Some(report) = &policy.report {
                    report.update(|activity| {
                        activity.file_count = captured.file_count;
                        activity.logical_bytes = captured.logical_bytes;
                    });
                }
                if metadata.is_trustworthy() {
                    if let Some(cache) = &mut captured.cache {
                        cache.entries.insert(path_in_tree.clone(), metadata);
                    }
                    if needs_checkpoint {
                        captured
                            .checkpoint_fingerprints
                            .insert(path_in_tree.clone(), metadata);
                    }
                }
                (kind, metadata.file_metadata(name))
            }
        };
        return Ok(Some((kind, metadata, info)));
    }
    Err(unstable(path))
}

fn inspect(parent: &Directory, name: &OsStr, path: &Path) -> Result<Option<Info>, SnapshotError> {
    match parent.entry_info(name) {
        Ok(info) => Ok(Some(info)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent_path = path.parent().expect("source entry has a parent");
            for entry in at(parent_path, parent.names())? {
                if at(parent_path, entry)? == name {
                    return at(path, parent.entry_info(name)).map(Some);
                }
            }
            match parent.entry_info(name) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                result => at(path, result).map(Some),
            }
        }
        Err(error) => Err(SnapshotError::io(path, error)),
    }
}

fn entry_changed(
    parent: &Directory,
    name: &OsStr,
    path: &Path,
    before: Info,
) -> Result<bool, SnapshotError> {
    Ok(inspect(parent, name, path)? != Some(before))
}

fn unstable(path: &Path) -> SnapshotError {
    SnapshotError::io(path, io::Error::other("Source changed during backup"))
}

fn open_listed_file(
    parent: &Directory,
    name: &OsStr,
    path: &Path,
    before: Info,
) -> Result<Option<std_fs::File>, SnapshotError> {
    match parent.open_file(name) {
        Ok(file) => Ok(Some(file)),
        Err(error) => {
            if entry_changed(parent, name, path, before)? {
                return Ok(None);
            }
            Err(SnapshotError::io(path, error))
        }
    }
}

fn read_stable_file(
    parent: &Directory,
    name: &OsStr,
    path: &Path,
    before: Info,
    bytes_read: &mut u64,
    pack: &mut PackBuilder,
    policy: &ScanPolicy<'_>,
) -> Result<Option<(StagedFile, Fingerprint)>, SnapshotError> {
    let Some(mut file) = open_listed_file(parent, name, path, before)? else {
        return Ok(None);
    };
    let actual = at(path, fs::file_info(&file))?;
    if actual != before {
        return Ok(None);
    }
    let read = pack.stage_file(
        path,
        CountedReader {
            file: &mut file,
            bytes_read,
            cancellation: policy.cancellation,
            report: policy.report.as_ref(),
        },
        before.fingerprint.length.saturating_add(1),
        |window| (policy.send_window.borrow_mut())(window),
    );
    policy.cancellation.check(Some(policy.operation_id))?;
    if at(path, fs::file_info(&file))? != before || entry_changed(parent, name, path, before)? {
        if let Err(error) = read
            && !matches!(&error, SnapshotError::Io { path: failed, .. } if failed == path)
        {
            return Err(error);
        }
        return Ok(None);
    }
    let staged = read?;
    if staged.length != before.fingerprint.length {
        return Ok(None);
    }
    Ok(Some((staged, actual.fingerprint)))
}

struct CountedReader<'a> {
    file: &'a mut std_fs::File,
    bytes_read: &'a mut u64,
    cancellation: &'a BackupCancellation,
    report: Option<&'a ScanReport>,
}

impl Read for CountedReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.cancellation.check(None).map_err(io::Error::other)?;
        let bytes = self.file.read(buffer)?;
        *self.bytes_read += bytes as u64;
        if let Some(report) = self.report {
            report.update(|activity| activity.source_bytes_read = *self.bytes_read);
        }
        Ok(bytes)
    }
}
