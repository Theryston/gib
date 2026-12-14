use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::format::{self, ChangeRecord, Digest, EntryKind, Locator, Manifest};
use super::source::{CacheIdentity, Captured};
use super::{
    BackupOperationId, BackupPhase, BackupWarning, Progress, SnapshotError, SnapshotId,
    SnapshotSummary, locator, tree,
};
use crate::storage::CreateOutcome;
use crate::{RepositoryId, Storage};

const GENERATION_FORMAT: u32 = 1;
pub(super) const INTENTS: &str = "publication-intents/";

#[cfg(test)]
std::thread_local! {
    pub(super) static SOURCE_INVENTORY_LIMIT: std::cell::Cell<usize> =
        const { std::cell::Cell::new(format::METADATA_LIMIT) };
}

fn inventory_bytes(tree: &format::Tree) -> Option<Vec<u8>> {
    #[cfg(test)]
    let limit = SOURCE_INVENTORY_LIMIT.with(std::cell::Cell::get);
    #[cfg(not(test))]
    let limit = format::METADATA_LIMIT;
    format::encode_limited(tree, limit).ok()
}

#[derive(Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Generation {
    version: u32,
    pub(super) sequence: u64,
    repository_id: RepositoryId,
    snapshot_id: SnapshotId,
    snapshot: Digest,
    live_head: Option<SnapshotId>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(super) removed_snapshots: BTreeSet<SnapshotId>,
}

pub(super) struct Published {
    pub id: SnapshotId,
    pub file_count: u64,
    pub logical_bytes: u64,
    pub transfer: super::pack::TransferStats,
    pub source_bytes_read: u64,
    pub reused_logical_bytes: u64,
    pub warnings: Vec<BackupWarning>,
}

/// One immutable proposal for one generation slot. Its bytes must remain
/// replayable while a request to that slot could still be in flight.
#[derive(Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Proposal {
    operation_id: BackupOperationId,
    generation: Generation,
    file_count: u64,
    logical_bytes: u64,
}

#[derive(Default)]
pub(super) struct Journal {
    last_lost_slot: Option<u64>,
}

pub(super) enum Recovery {
    Committed(Published),
    Awaiting(Proposal),
    Ready(Journal),
}

impl Journal {
    fn key(&self, id: BackupOperationId) -> String {
        match self.last_lost_slot {
            Some(slot) => format!("publication-retries/{id}/{slot:020}"),
            None => format!("{INTENTS}{id}"),
        }
    }
}

impl Proposal {
    pub(super) fn uncertain(&self, source: SnapshotError) -> SnapshotError {
        uncertain(self.operation_id, source)
    }

    pub(super) fn recovered(&self, uploaded_bytes: u64) -> Published {
        Published {
            id: self.generation.snapshot_id,
            file_count: self.file_count,
            logical_bytes: self.logical_bytes,
            transfer: super::pack::TransferStats {
                uploaded_bytes,
                ..Default::default()
            },
            source_bytes_read: 0,
            reused_logical_bytes: 0,
            warnings: Vec::new(),
        }
    }

    pub(super) async fn commit(&self, storage: &Storage) -> Result<u64, SnapshotError> {
        let key = generation_key(self.generation.sequence);
        let sealed = format::seal_control(storage, &key, &self.generation)?;
        let attempt_error = match storage.backend.create_if_absent(&key, &sealed).await {
            Ok(CreateOutcome::Created) => return Ok(sealed.len() as u64),
            Err(error) if storage.backend.local_root().is_some() => {
                // A Local name can be visible even when its directory sync
                // failed. Recovery must confirm durability before succeeding.
                return Err(self.uncertain(format::storage_error(storage, &key, error)));
            }
            outcome => outcome.err(),
        };

        // A failed request may still reach the destination. Only an occupied
        // slot proves the outcome. Retrying must use this same proposal.
        let outcome = read_generation(
            storage,
            self.generation.repository_id,
            self.generation.sequence,
        )
        .await
        .map_err(|error| self.uncertain(error))?;
        match outcome {
            Some(generation) if generation == self.generation => Ok(0),
            Some(_) => Err(SnapshotError::PublicationConflict {
                operation_id: self.operation_id,
            }),
            None => {
                let error = attempt_error.unwrap_or_else(|| {
                    std::io::Error::other("generation was reported occupied but could not be read")
                });
                Err(self.uncertain(format::storage_error(storage, &key, error)))
            }
        }
    }
}

pub(super) async fn inspect(
    storage: &Storage,
    repository_id: RepositoryId,
    operation_id: BackupOperationId,
) -> Result<Recovery, SnapshotError> {
    let mut journal = Journal::default();
    loop {
        let key = journal.key(operation_id);
        let proposal: Option<Proposal> = super::pending::read_optional_checked(storage, &key)
            .await
            .map_err(|error| uncertain(operation_id, error))?;
        let Some(proposal) = proposal else {
            return Ok(Recovery::Ready(journal));
        };
        let generation = &proposal.generation;
        if proposal.operation_id != operation_id
            || generation.repository_id != repository_id
            || generation.version != GENERATION_FORMAT
            || generation.sequence <= journal.last_lost_slot.unwrap_or(0)
        {
            return Err(uncertain(
                operation_id,
                SnapshotError::Integrity(format!("invalid publication proposal {key}")),
            ));
        }
        storage
            .backend
            .confirm_created(&key)
            .await
            .map_err(|error| proposal.uncertain(format::storage_error(storage, &key, error)))?;
        let committed = read_generation(storage, repository_id, generation.sequence)
            .await
            .map_err(|error| proposal.uncertain(error))?;
        if committed.is_some() {
            let key = generation_key(generation.sequence);
            storage
                .backend
                .confirm_created(&key)
                .await
                .map_err(|error| proposal.uncertain(format::storage_error(storage, &key, error)))?;
        }
        match committed {
            Some(committed) if committed == *generation => {
                return Ok(Recovery::Committed(proposal.recovered(0)));
            }
            Some(_) => journal.last_lost_slot = Some(generation.sequence),
            None => return Ok(Recovery::Awaiting(proposal)),
        }
    }
}

fn uncertain(operation_id: BackupOperationId, source: SnapshotError) -> SnapshotError {
    SnapshotError::PublicationUncertain {
        operation_id,
        source: Box::new(source),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn publish(
    storage: &Storage,
    repository_id: RepositoryId,
    previous: Option<Generation>,
    before: Option<Manifest>,
    captured: Captured,
    provenance: super::Provenance,
    progress: &mut Progress<impl FnMut(super::BackupProgress)>,
    work: &mut super::pending::Work<'_>,
    mut index: locator::Reader<'_>,
    mut staged_records: Locator,
    mut transfer: super::pack::TransferStats,
    cancellation: &super::BackupCancellation,
    journal: Journal,
) -> Result<Published, SnapshotError> {
    let sequence = next_generation(previous.as_ref().map_or(0, |previous| previous.sequence))?;
    let mut random = [0; 16];
    getrandom::fill(&mut random)
        .map_err(|error| SnapshotError::io(storage.location(), error.into()))?;
    let id = SnapshotId(uuid::Builder::from_random_bytes(random).into_uuid());

    let mut additions = Locator::new();
    if !staged_records.is_empty() {
        for entry in &captured.tree.entries {
            if let EntryKind::File { chunks, .. } = &entry.kind {
                for chunk in chunks {
                    if let Some(record) = staged_records.remove(chunk)
                        && index.get(*chunk).await?.is_none()
                    {
                        additions.insert(*chunk, record);
                    }
                }
            }
        }
    }
    let stage = work
        .prepare_files(
            &captured.tree,
            &captured.checkpoint_fingerprints,
            &mut transfer.uploaded_bytes,
        )
        .await?;
    let ready = cancellation
        .check(Some(provenance.operation))
        .and_then(|()| {
            progress.phase(BackupPhase::Publishing);
            cancellation.check(Some(provenance.operation))
        });
    if let Err(error) = ready {
        // A cooperative cancellation leaves verified scan work available to resume.
        work.write_stage(stage).await?;
        return Err(error);
    }
    // The authenticated inventory binds cached file references to this exact
    // tree. A missing, stale or corrupt local cache only costs a source scan.
    let inventory_bytes = captured
        .cache
        .as_ref()
        .filter(|cache| !captured.unchanged_inventory || !cache.fingerprints_unchanged)
        .and_then(|_| inventory_bytes(&captured.tree));
    let source_inventory = if captured.unchanged_inventory {
        before
            .as_ref()
            .and_then(|manifest| manifest.source_inventory)
    } else {
        inventory_bytes.as_deref().map(|bytes| {
            Digest::protected(storage.encryption.as_deref(), "source-inventory", bytes)
        })
    };
    let unchanged = before.as_ref().filter(|manifest| {
        captured.unchanged_inventory
            || source_inventory.is_some() && source_inventory == manifest.source_inventory
    });
    let mut metadata_bytes = 0;
    let pages_and_manifest = async {
        let (tree, change, pages) = if let Some(previous) = unchanged {
            (
                previous.tree,
                format::TreeChange::Unchanged,
                tree::Pages::default(),
            )
        } else {
            tree::prepare(
                storage,
                captured.tree,
                before.as_ref().map(|manifest| manifest.tree),
                captured.previous_tree,
            )
            .await?
        };
        let delta = format::encode(&ChangeRecord {
            snapshot: id,
            predecessor: previous.as_ref().map(|previous| previous.snapshot_id),
            change,
        })?;
        let changes = Digest::object(storage, format::CHANGES, &delta);
        let mut tree_bytes = 0;
        let mut delta_bytes = 0;
        let mut index_and_manifest_bytes = 0;
        // Content addresses let independent writes run together. Every result
        // is awaited before persisting the replayable publication proposal.
        let (trees, delta, manifest) = tokio::join!(
            pages.write(storage, &mut tree_bytes),
            format::write_bytes(storage, format::CHANGES, delta, &mut delta_bytes),
            async {
                let locator = index
                    .extend(additions, &mut index_and_manifest_bytes)
                    .await?;
                let manifest = Manifest {
                    id,
                    operation_id: Some(provenance.operation),
                    author: provenance.author,
                    message: provenance.message,
                    created_at: Some(time::OffsetDateTime::now_utc()),
                    logical_bytes: Some(captured.logical_bytes),
                    tree,
                    locator,
                    source_inventory,
                    changes,
                };
                format::write_object(
                    storage,
                    format::SNAPSHOT,
                    &manifest,
                    &mut index_and_manifest_bytes,
                )
                .await
            }
        );
        trees?;
        delta?;
        metadata_bytes = tree_bytes + delta_bytes + index_and_manifest_bytes;
        Ok::<_, SnapshotError>((tree, manifest?))
    };
    let (stage, snapshot) = tokio::join!(work.write_stage(stage), pages_and_manifest);
    transfer.uploaded_bytes += stage? + metadata_bytes;
    let (tree, snapshot) = snapshot?;
    let generation = Generation {
        version: GENERATION_FORMAT,
        sequence,
        repository_id,
        snapshot_id: id,
        snapshot,
        live_head: previous.as_ref().and_then(|previous| previous.live_head),
        removed_snapshots: previous
            .map(|previous| previous.removed_snapshots)
            .unwrap_or_default(),
    };

    cancellation.check(Some(provenance.operation))?;
    let proposal = Proposal {
        operation_id: provenance.operation,
        generation,
        file_count: captured.file_count,
        logical_bytes: captured.logical_bytes,
    };
    let key = journal.key(provenance.operation);
    match super::pending::write_checked(storage, &key, &proposal).await {
        Ok(CreateOutcome::Created) => {}
        Ok(CreateOutcome::AlreadyExists) => {
            let saved = super::pending::read_optional_checked(storage, &key)
                .await
                .map_err(|error| proposal.uncertain(error))?;
            if saved.as_ref() != Some(&proposal) {
                return Err(proposal.uncertain(SnapshotError::Integrity(format!(
                    "conflicting publication proposal {key}"
                ))));
            }
        }
        Err(error) => return Err(proposal.uncertain(error)),
    }
    transfer.uploaded_bytes += proposal.commit(storage).await?;
    if let Some(cache) = captured.cache
        && !(unchanged.is_some() && cache.fingerprints_unchanged)
    {
        let data = match (source_inventory, inventory_bytes) {
            (Some(digest), Some(bytes)) => Some((CacheIdentity::Embedded(digest), bytes)),
            (None, _) => Some((CacheIdentity::Fingerprints { tree }, Vec::new())),
            _ => None,
        };
        if let Some((identity, bytes)) = data {
            let _ = tokio::task::spawn_blocking(move || cache.save(identity, &bytes)).await;
        }
    }
    Ok(Published {
        id,
        file_count: captured.file_count,
        logical_bytes: captured.logical_bytes,
        transfer,
        source_bytes_read: captured.source_bytes_read,
        reused_logical_bytes: captured.reused_logical_bytes,
        warnings: captured.warnings,
    })
}

pub(super) async fn current_generation(
    storage: &Storage,
    repository_id: RepositoryId,
) -> Result<Option<Generation>, SnapshotError> {
    // Commits append without gaps. Bound and narrow the occupied range without
    // replaying historical snapshots.
    // Read the first two generations concurrently so shallow repositories can
    // reuse the result of the probe without rereading the winning generation.
    let (first, second) = tokio::join!(generation_bytes(storage, 1), generation_bytes(storage, 2));
    let Some(first) = first? else {
        return Ok(None);
    };
    let Some(second) = second? else {
        return decode_generation(storage, repository_id, 1, first).map(Some);
    };

    let mut low = 2;
    let mut high = 4;
    while generation_exists(storage, high).await? {
        low = high;
        if high == u64::MAX {
            return load_generation(storage, repository_id, high)
                .await
                .map(Some);
        }
        high = high.saturating_mul(2);
    }
    while high - low > 1 {
        let middle = low + (high - low) / 2;
        if generation_exists(storage, middle).await? {
            low = middle;
        } else {
            high = middle;
        }
    }
    if low == 2 {
        decode_generation(storage, repository_id, low, second).map(Some)
    } else {
        load_generation(storage, repository_id, low).await.map(Some)
    }
}

pub(super) async fn snapshot_ids(
    storage: &Storage,
    repository_id: RepositoryId,
) -> Result<Vec<SnapshotId>, SnapshotError> {
    retained_snapshots(storage, repository_id, |generation| generation.snapshot_id).await
}

pub(super) async fn snapshot_summaries(
    storage: &Storage,
    repository_id: RepositoryId,
) -> Result<Vec<SnapshotSummary>, SnapshotError> {
    let snapshots = retained_snapshots(storage, repository_id, |generation| {
        (
            generation.snapshot_id,
            generation.snapshot,
            generation.sequence,
        )
    })
    .await?;
    let mut summaries = Vec::with_capacity(snapshots.len());
    for (id, digest, sequence) in snapshots {
        let manifest = load_snapshot_manifest(storage, id, digest, sequence).await?;
        summaries.push(SnapshotSummary {
            id,
            comment: manifest.message,
            author: manifest.author,
            created_at: manifest.created_at,
            logical_bytes: manifest.logical_bytes,
        });
    }
    Ok(summaries)
}

async fn retained_snapshots<T>(
    storage: &Storage,
    repository_id: RepositoryId,
    project: impl Fn(&Generation) -> T,
) -> Result<Vec<T>, SnapshotError> {
    let Some(head) = current_generation(storage, repository_id).await? else {
        return Ok(Vec::new());
    };
    let mut entries = Vec::new();
    if !head.removed_snapshots.contains(&head.snapshot_id) {
        entries.push(project(&head));
    }
    for sequence in (1..head.sequence).rev() {
        let generation = load_generation(storage, repository_id, sequence).await?;
        if !head.removed_snapshots.contains(&generation.snapshot_id) {
            entries.push(project(&generation));
        }
    }
    Ok(entries)
}

pub(super) async fn find_snapshot(
    storage: &Storage,
    repository_id: RepositoryId,
    reference: &str,
) -> Result<Manifest, SnapshotError> {
    let not_found = || SnapshotError::SnapshotNotFound(reference.to_owned());
    let head = current_generation(storage, repository_id)
        .await?
        .ok_or_else(not_found)?;
    let latest = reference == "latest";
    let exact = reference.parse::<SnapshotId>().ok();
    let prefix = reference.to_ascii_lowercase();
    if !latest
        && exact.is_none()
        && (prefix.is_empty()
            || !prefix
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
            || !prefix.as_bytes()[0].is_ascii_hexdigit())
    {
        return Err(not_found());
    }

    let mut matched = None;
    for sequence in (1..=head.sequence).rev() {
        let loaded = if sequence == head.sequence {
            None
        } else {
            Some(load_generation(storage, repository_id, sequence).await?)
        };
        let candidate = loaded.as_ref().unwrap_or(&head);
        if head.removed_snapshots.contains(&candidate.snapshot_id) {
            continue;
        }
        if latest || Some(candidate.snapshot_id) == exact {
            return load_snapshot(storage, candidate).await;
        }
        if exact.is_none()
            && candidate.snapshot_id.to_string().starts_with(&prefix)
            && matched.replace(sequence).is_some()
        {
            return Err(SnapshotError::AmbiguousSnapshot(reference.to_owned()));
        }
    }
    let sequence = matched.ok_or_else(not_found)?;
    let candidate = if sequence == head.sequence {
        head
    } else {
        load_generation(storage, repository_id, sequence).await?
    };
    load_snapshot(storage, &candidate).await
}

fn next_generation(sequence: u64) -> Result<u64, SnapshotError> {
    sequence
        .checked_add(1)
        .ok_or_else(|| SnapshotError::Integrity("repository generation count exhausted".to_owned()))
}

fn generation_key(sequence: u64) -> String {
    format!("generation-{sequence:020}")
}

async fn generation_exists(storage: &Storage, sequence: u64) -> Result<bool, SnapshotError> {
    let key = generation_key(sequence);
    storage
        .backend
        .read_prefix(&key, 1)
        .await
        .map(|bytes| bytes.is_some())
        .map_err(|error| format::storage_error(storage, &key, error))
}

pub(super) async fn load_generation(
    storage: &Storage,
    repository_id: RepositoryId,
    sequence: u64,
) -> Result<Generation, SnapshotError> {
    read_generation(storage, repository_id, sequence)
        .await?
        .ok_or_else(|| SnapshotError::Integrity(format!("missing {}", generation_key(sequence))))
}

async fn read_generation(
    storage: &Storage,
    repository_id: RepositoryId,
    sequence: u64,
) -> Result<Option<Generation>, SnapshotError> {
    generation_bytes(storage, sequence)
        .await?
        .map(|bytes| decode_generation(storage, repository_id, sequence, bytes))
        .transpose()
}

async fn generation_bytes(
    storage: &Storage,
    sequence: u64,
) -> Result<Option<Vec<u8>>, SnapshotError> {
    let key = generation_key(sequence);
    storage
        .backend
        .read_prefix(&key, format::control_limit(storage))
        .await
        .map_err(|error| format::storage_error(storage, &key, error))
}

fn decode_generation(
    storage: &Storage,
    repository_id: RepositoryId,
    sequence: u64,
    bytes: Vec<u8>,
) -> Result<Generation, SnapshotError> {
    let key = generation_key(sequence);
    let generation: Generation = format::open_control(storage, &key, bytes)?;
    if generation.version != GENERATION_FORMAT
        || generation.sequence != sequence
        || generation.repository_id != repository_id
    {
        return Err(SnapshotError::Integrity(format!("invalid {key}")));
    }
    Ok(generation)
}

pub(super) async fn load_snapshot(
    storage: &Storage,
    generation: &Generation,
) -> Result<Manifest, SnapshotError> {
    load_snapshot_manifest(
        storage,
        generation.snapshot_id,
        generation.snapshot,
        generation.sequence,
    )
    .await
}

async fn load_snapshot_manifest(
    storage: &Storage,
    id: SnapshotId,
    digest: Digest,
    sequence: u64,
) -> Result<Manifest, SnapshotError> {
    let snapshot: Manifest = format::load_object(storage, format::SNAPSHOT, digest).await?;
    if snapshot.id != id {
        return Err(SnapshotError::Integrity(format!(
            "snapshot ID mismatch for generation {sequence}"
        )));
    }
    Ok(snapshot)
}

#[cfg(test)]
mod durability_tests {
    use std::io;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::storage::StorageBackend;

    struct FailingBarrier {
        local: Storage,
        fail: AtomicBool,
    }

    #[async_trait::async_trait]
    impl StorageBackend for FailingBarrier {
        fn location(&self) -> &str {
            self.local.location()
        }

        fn local_root(&self) -> Option<&Path> {
            self.local.backend.local_root()
        }

        async fn read_prefix(&self, key: &str, limit: usize) -> io::Result<Option<Vec<u8>>> {
            self.local.backend.read_prefix(key, limit).await
        }

        async fn create_if_absent(&self, key: &str, bytes: &[u8]) -> io::Result<CreateOutcome> {
            let outcome = self.local.backend.create_if_absent(key, bytes).await?;
            self.confirm_created(key).await?;
            Ok(outcome)
        }

        async fn confirm_created(&self, key: &str) -> io::Result<()> {
            if key.starts_with("generation-") && self.fail.load(Ordering::Relaxed) {
                return Err(io::Error::other("injected directory sync failure"));
            }
            self.local.backend.confirm_created(key).await
        }
    }

    #[tokio::test]
    async fn visible_generation_requires_a_successful_local_durability_barrier() {
        let directory = tempfile::tempdir().unwrap();
        let local = Storage::local(directory.path()).unwrap();
        let repository = crate::Repository::init(local.clone()).await.unwrap();
        let failing = std::sync::Arc::new(FailingBarrier {
            local,
            fail: AtomicBool::new(true),
        });
        let storage = Storage {
            backend: failing.clone(),
            encryption: None,
        };
        let operation_id = BackupOperationId(uuid::Uuid::from_u128(1));
        let proposal = Proposal {
            operation_id,
            generation: Generation {
                version: GENERATION_FORMAT,
                sequence: 1,
                repository_id: repository.id(),
                snapshot_id: SnapshotId(uuid::Uuid::from_u128(2)),
                snapshot: Digest::of(b"snapshot"),
                live_head: None,
                removed_snapshots: Default::default(),
            },
            file_count: 1,
            logical_bytes: 2,
        };
        let intent = Journal::default().key(operation_id);
        super::super::pending::write_checked(&storage, &intent, &proposal)
            .await
            .unwrap();
        assert!(matches!(
            proposal.commit(&storage).await,
            Err(SnapshotError::PublicationUncertain { .. })
        ));
        assert!(matches!(
            inspect(&storage, repository.id(), operation_id).await,
            Err(SnapshotError::PublicationUncertain { .. })
        ));
        failing.fail.store(false, Ordering::Relaxed);
        assert!(matches!(
            inspect(&storage, repository.id(), operation_id).await,
            Ok(Recovery::Committed(outcome)) if outcome.id == proposal.generation.snapshot_id
        ));
    }
}
