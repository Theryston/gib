use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::format::{self, Digest, EntryKind, Locator, RelativePath, Tree};
use super::native::NativeString;
use super::source::{Fingerprint, RootIdentity, SourceRoot};
use super::{
    BackupOperationId, BackupProgress, BackupTuning, BackupTuningOverrides, SnapshotError, at,
    locator, pack,
};
use crate::storage::{CreateOutcome, OperationLock};
use crate::{BackupExclusion, BackupOutcome, Repository, RepositoryAccess, RepositoryId, Storage};

const VERSION: u32 = 1;
const HEADERS: &str = "pending/";
const WORK: &str = "pending-work";
const PAGE_FILES: usize = 512;
const PAGE_RECORDS: usize = 1024;
const LOCAL_PACK_CHECKPOINT_PAGES: usize = 4;

/// A cooperative cancellation handle shared with the caller.
#[derive(Clone, Debug, Default)]
pub struct BackupCancellation(Arc<AtomicBool>);

impl BackupCancellation {
    /// Requests cancellation before the generation commit starts.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub(super) fn check(
        &self,
        operation_id: Option<BackupOperationId>,
    ) -> Result<(), SnapshotError> {
        if self.0.load(Ordering::Relaxed) {
            return Err(SnapshotError::BackupCanceled { operation_id });
        }
        Ok(())
    }
}

/// Whether an unpublished backup can currently be continued.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingBackupStatus {
    Active,
    Resumable,
    Invalid,
}

/// One entry from a repository's pending backups.
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct PendingBackupEntry {
    pub operation_id: Option<BackupOperationId>,
    pub status: PendingBackupStatus,
    pub source: Option<PathBuf>,
    pub error: Option<String>,
}

/// Pending backups, including individually unreadable entries.
#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct PendingBackups {
    pub entries: Vec<PendingBackupEntry>,
}

impl PendingBackups {
    pub fn is_partial(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.status == PendingBackupStatus::Invalid)
    }
}

/// The explicit destination and invocation overrides for a continuation.
#[derive(Clone, Debug)]
pub struct ContinueBackupRequest {
    pub(super) storage: Storage,
    pub(super) access: RepositoryAccess,
    pub(super) reference: String,
    pub(super) source: Option<PathBuf>,
    pub(super) author: Option<String>,
    pub(super) message: Option<String>,
    pub(super) exclusions: Option<BTreeSet<BackupExclusion>>,
    pub(super) tuning: BackupTuningOverrides,
    pub(super) cancellation: BackupCancellation,
    pub(super) reuse_cache: bool,
}

impl ContinueBackupRequest {
    pub fn new(storage: Storage, operation: impl Into<String>) -> Self {
        Self {
            storage,
            access: RepositoryAccess::default(),
            reference: operation.into(),
            source: None,
            author: None,
            message: None,
            exclusions: None,
            tuning: BackupTuningOverrides::default(),
            cancellation: BackupCancellation::default(),
            reuse_cache: true,
        }
    }

    /// Supplies credentials to unlock the pending operation's repository.
    pub fn with_access(mut self, access: RepositoryAccess) -> Self {
        self.access = access;
        self
    }

    /// Verifies an explicitly supplied source against the pending operation.
    pub fn with_source(mut self, source: impl Into<PathBuf>) -> Self {
        self.source = Some(source.into());
        self
    }

    pub fn with_author(mut self, author: impl Into<String>) -> Self {
        self.author = Some(author.into());
        self
    }

    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }

    pub fn with_exclusions(
        mut self,
        exclusions: impl IntoIterator<Item = BackupExclusion>,
    ) -> Self {
        self.exclusions = Some(exclusions.into_iter().collect());
        self
    }

    pub fn with_tuning(mut self, tuning: BackupTuningOverrides) -> Self {
        self.tuning = tuning;
        self
    }

    pub fn with_cancellation(mut self, cancellation: BackupCancellation) -> Self {
        self.cancellation = cancellation;
        self
    }

    pub fn without_cache(mut self) -> Self {
        self.reuse_cache = false;
        self
    }
}

/// Lists pending operations in an existing repository without creating it.
pub async fn pending_backups(storage: Storage) -> Result<PendingBackups, SnapshotError> {
    pending_backups_with_access(storage, &RepositoryAccess::default()).await
}

/// Lists pending operations after unlocking the repository.
pub async fn pending_backups_with_access(
    storage: Storage,
    access: &RepositoryAccess,
) -> Result<PendingBackups, SnapshotError> {
    super::check_storage(&storage)?;
    let repository = Repository::open_with_access(storage, access).await?;
    let storage = &repository.storage;
    let mut keys = list(storage, HEADERS).await?;
    keys.sort_unstable();
    keys.dedup();
    let mut entries = Vec::new();
    for key in keys {
        let operation_id = key.strip_prefix(HEADERS).and_then(|name| name.parse().ok());
        // Ignore temporary files used to durably create a checkpoint on Local.
        if key
            .strip_prefix(HEADERS)
            .is_some_and(|name| name.starts_with(".tmp"))
        {
            continue;
        }
        let result = async {
            let id = operation_id.ok_or_else(|| invalid(&key))?;
            if matches!(
                super::publication::inspect(storage, repository.id(), id).await?,
                super::publication::Recovery::Committed(_)
            ) {
                return Ok(None);
            }
            let header = Checkpoint::load(storage, repository.id(), id).await?;
            let source = header.source_path()?;
            let active = storage
                .backend
                .operation_is_active(&id.to_string(), storage.encryption.as_deref())
                .await
                .map_err(|error| format::storage_error(storage, &key, error))?;
            Ok::<_, SnapshotError>(Some((source, active)))
        }
        .await;
        match result {
            Ok(None) => {}
            Ok(Some((source, active))) => entries.push(PendingBackupEntry {
                operation_id,
                status: if active {
                    PendingBackupStatus::Active
                } else {
                    PendingBackupStatus::Resumable
                },
                source: Some(source),
                error: None,
            }),
            Err(SnapshotError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                // An operation can finish between listing its key and reading it.
            }
            Err(error) => entries.push(PendingBackupEntry {
                operation_id,
                status: PendingBackupStatus::Invalid,
                source: None,
                error: Some(error.to_string()),
            }),
        }
    }
    Ok(PendingBackups { entries })
}

/// Continues the selected pending operation without requiring a terminal.
pub async fn continue_backup(
    request: ContinueBackupRequest,
) -> Result<BackupOutcome, SnapshotError> {
    continue_backup_with_progress(request, |_| {}).await
}

/// Continues a pending operation and reports its progress.
pub async fn continue_backup_with_progress(
    request: ContinueBackupRequest,
    report: impl FnMut(BackupProgress),
) -> Result<BackupOutcome, SnapshotError> {
    super::resume(request, report).await
}

#[derive(Serialize, Deserialize)]
pub(super) struct Checkpoint {
    version: u32,
    repository_id: RepositoryId,
    pub(super) operation_id: BackupOperationId,
    source: NativeString,
    identity: RootIdentity,
    exclusions: Vec<NativeString>,
    storage_roots: Vec<NativeString>,
    cache_directory: Option<NativeString>,
    pub(super) author: Option<String>,
    pub(super) message: Option<String>,
    compress: i32,
    chunk_size: usize,
}

impl Checkpoint {
    pub(super) fn new(
        repository_id: RepositoryId,
        operation_id: BackupOperationId,
        source: &SourceRoot,
        request: &super::BackupRequest,
    ) -> Result<Self, SnapshotError> {
        Ok(Self {
            version: VERSION,
            repository_id,
            operation_id,
            source: native_path(source.path()),
            identity: source.identity()?,
            exclusions: request
                .exclusions
                .iter()
                .map(|name| NativeString::from_os(name.borrow()))
                .collect(),
            storage_roots: request
                .registered_local_roots
                .iter()
                .filter_map(|path| path.canonicalize().ok())
                .filter(|path| path.starts_with(source.path()) && path != source.path())
                .map(|path| native_path(&path))
                .collect(),
            cache_directory: request
                .cache_directory
                .as_deref()
                .map(|path| at(path, std::path::absolute(path)))
                .transpose()?
                .as_deref()
                .map(native_path),
            author: request.author.clone(),
            message: request.message.clone(),
            compress: request.tuning.compress,
            chunk_size: request.tuning.chunk_size,
        })
    }

    pub(super) async fn save(&self, storage: &Storage) -> Result<(), SnapshotError> {
        let key = header_key(self.operation_id);
        if write_checked(storage, &key, self).await? != CreateOutcome::Created {
            return Err(invalid(&key));
        }
        Ok(())
    }

    pub(super) async fn load(
        storage: &Storage,
        repository_id: RepositoryId,
        id: BackupOperationId,
    ) -> Result<Self, SnapshotError> {
        let key = header_key(id);
        let header: Self = read_checked(storage, &key).await?;
        if header.version != VERSION
            || header.repository_id != repository_id
            || header.operation_id != id
        {
            return Err(invalid(&key));
        }
        header.exclusions()?;
        header.storage_roots()?;
        header.cache_directory()?;
        if let Some(author) = &header.author {
            crate::validate_author(author).map_err(SnapshotError::InvalidAuthor)?;
        }
        Ok(header)
    }

    pub(super) fn source_path(&self) -> Result<PathBuf, SnapshotError> {
        path(&self.source)
    }

    pub(super) fn verify_source(&self, source: &SourceRoot) -> Result<(), SnapshotError> {
        if self.source != native_path(source.path()) || !self.identity.matches(&source.identity()?)
        {
            return Err(SnapshotError::BackupSourceChanged(source.path().to_owned()));
        }
        Ok(())
    }

    pub(super) fn exclusions(&self) -> Result<BTreeSet<BackupExclusion>, SnapshotError> {
        self.exclusions
            .iter()
            .map(|name| {
                name.to_os()?
                    .into_string()
                    .ok()
                    .and_then(|name| name.parse().ok())
                    .ok_or_else(|| {
                        SnapshotError::Integrity("Invalid pending backup exclusion".to_owned())
                    })
            })
            .collect()
    }

    pub(super) fn storage_roots(&self) -> Result<Vec<PathBuf>, SnapshotError> {
        self.storage_roots.iter().map(path).collect()
    }

    pub(super) fn cache_directory(&self) -> Result<Option<PathBuf>, SnapshotError> {
        self.cache_directory.as_ref().map(path).transpose()
    }

    pub(super) fn resume_tuning(
        &self,
        overrides: BackupTuningOverrides,
    ) -> Result<BackupTuning, SnapshotError> {
        require_match(
            overrides.compress.as_ref(),
            Some(&self.compress),
            "--compress",
        )?;
        require_match(
            overrides.chunk_size.as_ref(),
            Some(&self.chunk_size),
            "--chunk-size",
        )?;
        Ok(BackupTuningOverrides {
            compress: Some(self.compress),
            chunk_size: Some(self.chunk_size),
            ..overrides
        }
        .resolve(BackupTuningOverrides::default()))
    }
}

pub(super) fn require_match<T: PartialEq>(
    supplied: Option<&T>,
    saved: Option<&T>,
    name: &'static str,
) -> Result<(), SnapshotError> {
    if supplied.is_some() && supplied != saved {
        return Err(SnapshotError::ConflictingBackupOption(name));
    }
    Ok(())
}

pub(super) async fn resolve(
    storage: &Storage,
    reference: &str,
) -> Result<BackupOperationId, SnapshotError> {
    if let Ok(operation_id) = reference.parse() {
        return Ok(operation_id);
    }
    let prefix = reference.to_ascii_lowercase();
    if prefix.is_empty()
        || !prefix
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    {
        return Err(SnapshotError::PendingBackupNotFound(reference.to_owned()));
    }
    let mut keys = list(storage, HEADERS).await?;
    keys.extend(list(storage, super::publication::INTENTS).await?);
    let matches: BTreeSet<String> = keys
        .into_iter()
        .filter_map(|key| {
            let name = key
                .strip_prefix(HEADERS)
                .or_else(|| key.strip_prefix(super::publication::INTENTS))?;
            (name.starts_with(&prefix) && name.parse::<BackupOperationId>().is_ok())
                .then(|| name.to_owned())
        })
        .collect();
    match matches.len() {
        0 => Err(SnapshotError::PendingBackupNotFound(reference.to_owned())),
        1 => Ok(matches
            .first()
            .and_then(|key| key.parse().ok())
            .expect("validated ID")),
        _ => Err(SnapshotError::AmbiguousPendingBackup(reference.to_owned())),
    }
}

pub(super) async fn lock(
    storage: &Storage,
    id: BackupOperationId,
) -> Result<OperationLock, SnapshotError> {
    match storage
        .backend
        .try_lock_operation(&id.to_string(), storage.encryption.as_deref())
        .await
        .map_err(|error| format::storage_error(storage, &header_key(id), error))?
    {
        OperationLock::Busy => Err(SnapshotError::BackupBusy(id)),
        lock => Ok(lock),
    }
}

pub(super) async fn unlock(
    storage: &Storage,
    id: BackupOperationId,
    lock: Option<OperationLock>,
    mut result: Result<BackupOutcome, SnapshotError>,
) -> Result<BackupOutcome, SnapshotError> {
    if let Some(lock) = lock
        && let Err(error) = lock.release(storage).await
        && let Ok(outcome) = &mut result
    {
        outcome.cleanup_warnings.push(format!(
            "Could not release ownership for backup {id}: {error}"
        ));
    }
    result
}

pub(super) async fn finish_committed(storage: &Storage, id: BackupOperationId) -> Vec<String> {
    let key = header_key(id);
    let result = async {
        let header = storage
            .backend
            .read_prefix(&key, 1)
            .await
            .map_err(|error| format::storage_error(storage, &key, error))?;
        if header.is_none() {
            return Ok(Vec::new());
        }
        super::verify_publication(storage).await?;
        let ownership = match lock(storage, id).await {
            Ok(ownership) => ownership,
            Err(SnapshotError::BackupBusy(_)) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        Ok(Work::new(storage, id)
            .finish_published(id, ownership, true)
            .await)
    }
    .await;
    result.unwrap_or_else(|error| vec![error.to_string()])
}

/// Fingerprints and file records from a scan, in bounded immutable pages.
#[derive(Serialize, Deserialize)]
pub(super) struct StagedFile {
    pub(super) fingerprint: Fingerprint,
    pub(super) kind: EntryKind,
}

#[derive(Serialize, Deserialize)]
struct Stage {
    files: Vec<Digest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    inline: Vec<(RelativePath, StagedFile)>,
}

#[derive(Serialize, Deserialize)]
struct PackPage {
    digest: Digest,
    length: u64,
    records: Locator,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum PackCheckpoint {
    Single(PackPage),
    Group { packs: Vec<PackPage> },
}

pub(super) struct Work<'a> {
    storage: &'a Storage,
    prefix: String,
    next_stage: u64,
    keys: BTreeSet<String>,
    pack_pages: Vec<PackPage>,
    first_pack_saved: bool,
}

#[derive(Default)]
pub(super) struct Reusable {
    pub(super) files: BTreeMap<RelativePath, StagedFile>,
    pub(super) records: Locator,
    pub(super) damaged_packs: BTreeSet<Digest>,
}

impl<'a> Work<'a> {
    pub(super) fn new(storage: &'a Storage, operation_id: BackupOperationId) -> Self {
        Self {
            storage,
            prefix: format!("{WORK}/{operation_id}/"),
            next_stage: 1,
            keys: BTreeSet::new(),
            pack_pages: Vec::new(),
            first_pack_saved: false,
        }
    }

    pub(super) async fn load(
        &mut self,
        locator_root: Option<Digest>,
        cancellation: &BackupCancellation,
        id: BackupOperationId,
    ) -> Result<Reusable, SnapshotError> {
        self.keys.extend(list(self.storage, &self.prefix).await?);
        let mut reusable = Reusable {
            files: BTreeMap::new(),
            records: Locator::new(),
            damaged_packs: BTreeSet::new(),
        };
        let stage_prefix = format!("{}stage-", self.prefix);
        let stage = if let Some(last) = self
            .keys
            .iter()
            .rev()
            .find(|key| key.starts_with(&stage_prefix))
        {
            self.next_stage = last
                .strip_prefix(&stage_prefix)
                .and_then(|number| number.parse::<u64>().ok())
                .and_then(|number| number.checked_add(1))
                .ok_or_else(|| invalid(last))?;
            read_checked::<Stage>(self.storage, last).await.ok()
        } else {
            None
        };

        let pack_kind = self.kind("packs");
        let pack_prefix = format!("{pack_kind}-");
        let mut by_pack = BTreeMap::<Digest, (u64, Locator)>::new();
        for key in &self.keys {
            let Some(page_id) = key
                .strip_prefix(&pack_prefix)
                .and_then(|name| Digest::try_from(name.to_owned()).ok())
            else {
                continue;
            };
            cancellation.check(Some(id))?;
            let Ok(checkpoint) =
                format::load_object::<PackCheckpoint>(self.storage, &pack_kind, page_id).await
            else {
                continue;
            };
            let pages = match checkpoint {
                PackCheckpoint::Single(page) => vec![page],
                PackCheckpoint::Group { packs } if packs.len() <= LOCAL_PACK_CHECKPOINT_PAGES => {
                    packs
                }
                PackCheckpoint::Group { .. } => continue,
            };
            for page in pages {
                let (length, records) = by_pack
                    .entry(page.digest)
                    .or_insert_with(|| (page.length, Locator::new()));
                if *length == page.length {
                    records.extend(page.records);
                }
            }
        }
        for (digest, (length, records)) in by_pack {
            cancellation.check(Some(id))?;
            let key = format::object_key(format::PACK, digest);
            if records.values().all(|record| {
                record.pack == digest
                    && pack::valid_reference(self.storage, record)
                    && record
                        .offset
                        .checked_add(record.length)
                        .is_some_and(|end| end <= length)
            }) && format::verify_file(self.storage, &key, digest, length)
                .await
                .is_ok()
            {
                reusable.records.extend(records);
            } else {
                reusable.damaged_packs.insert(digest);
            }
        }
        let Some(stage) = stage else {
            return Ok(reusable);
        };

        let mut current = locator::Reader::deferred(self.storage, locator_root);
        let mut pages = stage.files.into_iter();
        let mut inline = Some(stage.inline);
        loop {
            cancellation.check(Some(id))?;
            let files = if let Some(files) = inline.take() {
                files
            } else if let Some(page) = pages.next() {
                match format::load_object::<Vec<(RelativePath, StagedFile)>>(
                    self.storage,
                    &self.kind("files"),
                    page,
                )
                .await
                {
                    Ok(files) => files,
                    Err(_) => continue,
                }
            } else {
                break;
            };
            for (path, file) in files {
                let EntryKind::File { length, chunks, .. } = &file.kind else {
                    continue;
                };
                if !file.fingerprint.is_trustworthy()
                    || file.fingerprint.length != *length
                    || (*length == 0) != chunks.is_empty()
                {
                    continue;
                }
                let mut available = true;
                let mut bytes = 0u64;
                for chunk in chunks {
                    let record = match current.get(*chunk).await? {
                        Some(record) if pack::valid_reference(self.storage, &record) => record,
                        _ => {
                            if let Some(record) = reusable.records.get(chunk) {
                                *record
                            } else {
                                available = false;
                                break;
                            }
                        }
                    };
                    bytes = bytes.saturating_add(
                        pack::logical_length(self.storage, &record)
                            .expect("validated pack reference"),
                    );
                }
                if available && bytes == *length {
                    reusable.files.insert(path, file);
                }
            }
        }
        Ok(reusable)
    }

    pub(super) async fn prepare_files(
        &mut self,
        tree: &Tree,
        fingerprints: &BTreeMap<RelativePath, Fingerprint>,
        uploaded: &mut u64,
    ) -> Result<Option<(String, Vec<u8>)>, SnapshotError> {
        self.flush_pack_checkpoints(uploaded).await?;
        if fingerprints.is_empty() {
            return Ok(None);
        }
        #[derive(Serialize)]
        struct FileRef<'a> {
            fingerprint: &'a Fingerprint,
            kind: &'a EntryKind,
        }

        let entries: Vec<_> = tree
            .entries
            .iter()
            .filter_map(|entry| {
                let fingerprint = fingerprints.get(&entry.path)?;
                Some((
                    &entry.path,
                    FileRef {
                        fingerprint,
                        kind: &entry.kind,
                    },
                ))
            })
            .collect();
        if entries.is_empty() {
            return Ok(None);
        }
        let key = format!("{}stage-{:020}", self.prefix, self.next_stage);
        // Keep a small scan checkpoint in its stage record so a one-file edit
        // needs only one durable write. Large inventories still use bounded pages.
        #[derive(Serialize)]
        struct InlineStage<'a> {
            files: [Digest; 0],
            inline: &'a [(&'a RelativePath, FileRef<'a>)],
        }
        if entries.len() <= PAGE_FILES {
            let stage = InlineStage {
                files: [],
                inline: &entries,
            };
            if let Ok(bytes) = format::encode_limited(&stage, 128 * 1024) {
                let sealed = format::seal_control_bytes(self.storage, &key, bytes)?;
                return Ok(Some((key, sealed)));
            }
        }
        let mut stage = Stage {
            files: Vec::new(),
            inline: Vec::new(),
        };
        for group in entries.chunks(PAGE_FILES) {
            // A very large individual file's chunk list may not fit a bounded
            // checkpoint page. Its content is scanned again on continuation.
            let mut group = group;
            while !group.is_empty() {
                let mut count = group.len();
                let bytes = loop {
                    match format::encode(&&group[..count]) {
                        Ok(bytes) => break Some(bytes),
                        Err(_) if count > 1 => count /= 2,
                        Err(_) => break None,
                    }
                };
                if let Some(bytes) = bytes {
                    stage
                        .files
                        .push(self.write_page("files", bytes, uploaded).await?);
                }
                group = &group[count..];
            }
        }
        if stage.files.is_empty() {
            return Ok(None);
        }
        let sealed = format::seal_control(self.storage, &key, &stage)?;
        Ok(Some((key, sealed)))
    }

    pub(super) async fn write_stage(
        &mut self,
        prepared: Option<(String, Vec<u8>)>,
    ) -> Result<u64, SnapshotError> {
        let Some((key, sealed)) = prepared else {
            return Ok(0);
        };
        let created = self
            .storage
            .backend
            .create_if_absent(&key, &sealed)
            .await
            .map_err(|error| format::storage_error(self.storage, &key, error))?;
        if created != CreateOutcome::Created {
            return Err(invalid(&key));
        }
        self.keys.insert(key);
        Ok(sealed.len() as u64)
    }

    pub(super) async fn save_pack(
        &mut self,
        digest: Digest,
        length: u64,
        records: &Locator,
        uploaded: &mut u64,
    ) -> Result<(), SnapshotError> {
        let records: Vec<_> = records.iter().collect();
        let immediate = !self.first_pack_saved || self.storage.backend.local_root().is_none();
        for group in records.chunks(PAGE_RECORDS) {
            self.pack_pages.push(PackPage {
                digest,
                length,
                records: group
                    .iter()
                    .copied()
                    .map(|(&chunk, &record)| (chunk, record))
                    .collect(),
            });
            if immediate || self.pack_pages.len() == LOCAL_PACK_CHECKPOINT_PAGES {
                self.flush_pack_checkpoints(uploaded).await?;
            }
        }
        self.first_pack_saved = true;
        Ok(())
    }

    pub(super) async fn flush_pack_checkpoints(
        &mut self,
        uploaded: &mut u64,
    ) -> Result<(), SnapshotError> {
        let checkpoint = match self.pack_pages.len() {
            0 => return Ok(()),
            1 => PackCheckpoint::Single(self.pack_pages.pop().expect("one checkpoint page")),
            _ => PackCheckpoint::Group {
                packs: std::mem::take(&mut self.pack_pages),
            },
        };
        let bytes = format::encode(&checkpoint)?;
        self.write_page("packs", bytes, uploaded).await?;
        Ok(())
    }

    async fn write_page(
        &mut self,
        name: &str,
        bytes: Vec<u8>,
        uploaded: &mut u64,
    ) -> Result<Digest, SnapshotError> {
        let kind = self.kind(name);
        let digest = format::write_bytes(self.storage, &kind, bytes, uploaded).await?;
        self.keys.insert(format::object_key(&kind, digest));
        Ok(digest)
    }

    fn kind(&self, name: &str) -> String {
        format!("{}{name}", self.prefix)
    }

    pub(super) async fn finish_published(
        self,
        id: BackupOperationId,
        ownership: OperationLock,
        recovered: bool,
    ) -> Vec<String> {
        let storage = self.storage;
        let cleanup = async {
            if recovered {
                self.finish_recovered(id).await
            } else {
                self.finish(id).await
            }
        };
        let (mut warnings, release) = if matches!(ownership, OperationLock::Remote(_)) {
            // Any later owner can only observe the immutable commit and clean
            // these same operation objects. The release names our claim only.
            tokio::join!(cleanup, ownership.release(storage))
        } else {
            (cleanup.await, ownership.release(storage).await)
        };
        if let Err(error) = release {
            warnings.push(format!(
                "Could not release ownership for backup {id}: {error}"
            ));
        }
        warnings
    }

    async fn finish_recovered(mut self, id: BackupOperationId) -> Vec<String> {
        match list(self.storage, &self.prefix).await {
            Ok(keys) => self.keys.extend(keys),
            Err(error) => return vec![error.to_string()],
        }
        self.finish(id).await
    }

    pub(super) async fn finish(self, id: BackupOperationId) -> Vec<String> {
        let mut errors = Vec::new();
        if self.storage.backend.local_root().is_some() {
            match self.storage.backend.remove_siblings(&self.keys).await {
                Ok(true) => {}
                Ok(false) => {
                    for key in self.keys {
                        if let Err(error) = self.storage.backend.remove_object(&key).await {
                            errors
                                .push(format::storage_error(self.storage, &key, error).to_string());
                        }
                    }
                }
                Err(error) => errors
                    .push(format::storage_error(self.storage, &self.prefix, error).to_string()),
            }
        } else {
            const CONCURRENT_REMOVALS: usize = 8;
            let mut keys = self.keys.into_iter();
            let mut pending = tokio::task::JoinSet::new();
            loop {
                for key in keys.by_ref().take(CONCURRENT_REMOVALS - pending.len()) {
                    let storage = self.storage.clone();
                    pending.spawn(async move {
                        storage.backend.remove_object(&key).await.map_err(|error| {
                            format::storage_error(&storage, &key, error).to_string()
                        })
                    });
                }
                match pending.join_next().await {
                    Some(Ok(Ok(()))) => {}
                    Some(Ok(Err(error))) => errors.push(error),
                    Some(Err(error)) => errors.push(error.to_string()),
                    None => break,
                }
            }
        }
        // Keep the header discoverable for another cleanup if any page failed.
        if errors.is_empty() {
            let key = header_key(id);
            if let Err(error) = self.storage.backend.remove_object(&key).await {
                errors.push(format::storage_error(self.storage, &key, error).to_string());
            }
        }
        errors
    }
}

fn native_path(path: &Path) -> NativeString {
    NativeString::from_os(path.as_os_str())
}

fn path(value: &NativeString) -> Result<PathBuf, SnapshotError> {
    let path = PathBuf::from(value.to_os()?);
    if !path.is_absolute() {
        return Err(SnapshotError::Integrity(
            "Expected an absolute pending backup path".to_owned(),
        ));
    }
    Ok(path)
}

fn header_key(id: BackupOperationId) -> String {
    format!("{HEADERS}{id}")
}

async fn list(storage: &Storage, prefix: &str) -> Result<Vec<String>, SnapshotError> {
    storage
        .backend
        .list_keys(prefix)
        .await
        .map_err(|error| format::storage_error(storage, prefix, error))
}

fn invalid(key: &str) -> SnapshotError {
    SnapshotError::Integrity(format!("Invalid pending backup object {key}"))
}

async fn read_checked<T: DeserializeOwned>(
    storage: &Storage,
    key: &str,
) -> Result<T, SnapshotError> {
    read_optional_checked(storage, key).await?.ok_or_else(|| {
        SnapshotError::io(
            key,
            io::Error::new(io::ErrorKind::NotFound, "Pending backup object is missing"),
        )
    })
}

pub(super) async fn read_optional_checked<T: DeserializeOwned>(
    storage: &Storage,
    key: &str,
) -> Result<Option<T>, SnapshotError> {
    let Some(bytes) = storage
        .backend
        .read_prefix(key, format::control_limit(storage))
        .await
        .map_err(|error| format::storage_error(storage, key, error))?
    else {
        return Ok(None);
    };
    format::open_control(storage, key, bytes).map(Some)
}

pub(super) async fn write_checked<T: Serialize>(
    storage: &Storage,
    key: &str,
    value: &T,
) -> Result<CreateOutcome, SnapshotError> {
    let sealed = format::seal_control(storage, key, value)?;
    storage
        .backend
        .create_if_absent(key, &sealed)
        .await
        .map_err(|error| format::storage_error(storage, key, error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_pack_checkpoints_replay_single_and_grouped_pages() {
        let repository = tempfile::tempdir().unwrap();
        let storage = Storage::local(repository.path()).unwrap();
        let id = BackupOperationId(uuid::Uuid::nil());
        let mut work = Work::new(&storage, id);
        let mut uploaded = 0;
        let mut expected = BTreeSet::new();

        for value in 0..LOCAL_PACK_CHECKPOINT_PAGES as u8 {
            let payload = [value];
            let mut contents = b"GIBPACK\x01".to_vec();
            let offset = contents.len() as u64;
            contents.extend(payload);
            let pack = Digest::of(&contents);
            let chunk = Digest::of(&payload);
            let records = Locator::from([(
                chunk,
                format::Record {
                    pack,
                    offset,
                    length: 1,
                    codec: format::Codec::Raw,
                    decoded_length: None,
                },
            )]);
            storage
                .backend
                .create_if_absent(&format::object_key(format::PACK, pack), &contents)
                .await
                .unwrap();
            work.save_pack(pack, contents.len() as u64, &records, &mut uploaded)
                .await
                .unwrap();
            expected.insert(chunk);
            assert_eq!(work.keys.len(), 1);
        }

        work.flush_pack_checkpoints(&mut uploaded).await.unwrap();
        assert_eq!(work.keys.len(), 2);
        let loaded = Work::new(&storage, id)
            .load(None, &BackupCancellation::default(), id)
            .await
            .unwrap();
        assert_eq!(
            loaded.records.into_keys().collect::<BTreeSet<_>>(),
            expected
        );
        assert!(loaded.damaged_packs.is_empty());
    }
}
