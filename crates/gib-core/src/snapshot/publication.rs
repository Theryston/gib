use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::format::{self, ChangeRecord, Digest, EntryKind, Locator, Manifest};
use super::source::Captured;
use super::{
    BackupOperationId, BackupPhase, BackupWarning, Progress, SnapshotError, SnapshotId,
    SnapshotSummary, locator, tree,
};
use crate::storage::CreateOutcome;
use crate::{RepositoryId, Storage};

const GENERATION_FORMAT: u32 = 1;
pub(super) const INTENTS: &str = "publication-intents/";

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
        let attempt = storage.backend.create_if_absent(&key, &sealed).await;
        if matches!(attempt, Ok(CreateOutcome::Created)) {
            return Ok(sealed.len() as u64);
        }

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
                let error = attempt.err().unwrap_or_else(|| {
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
        let committed = read_generation(storage, repository_id, generation.sequence)
            .await
            .map_err(|error| proposal.uncertain(error))?;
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
    work.save_files(
        &captured.tree,
        &captured.checkpoint_fingerprints,
        &mut transfer.uploaded_bytes,
    )
    .await?;
    cancellation.check(Some(provenance.operation))?;
    progress.phase(BackupPhase::Publishing);
    cancellation.check(Some(provenance.operation))?;
    let (tree, change) = tree::stage(
        storage,
        captured.tree,
        before.as_ref().map(|manifest| manifest.tree),
        &mut transfer.uploaded_bytes,
    )
    .await?;
    let locator = index
        .extend(additions, &mut transfer.uploaded_bytes)
        .await?;
    let predecessor = previous.as_ref().map(|previous| previous.snapshot_id);
    let changes = format::write_object(
        storage,
        format::CHANGES,
        &ChangeRecord {
            snapshot: id,
            predecessor,
            change,
        },
        &mut transfer.uploaded_bytes,
    )
    .await?;
    let snapshot = format::write_object(
        storage,
        format::SNAPSHOT,
        &Manifest {
            id,
            operation_id: Some(provenance.operation),
            author: provenance.author,
            message: provenance.message,
            tree,
            locator,
            changes,
        },
        &mut transfer.uploaded_bytes,
    )
    .await?;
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
    if let Some(cache) = captured.cache {
        let _ = tokio::task::spawn_blocking(move || cache.save(id)).await;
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
    let mut low = 0;
    let mut high = 1;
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
    if low == 0 {
        return Ok(None);
    }
    load_generation(storage, repository_id, low).await.map(Some)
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
    let key = generation_key(sequence);
    let invalid = || SnapshotError::Integrity(format!("invalid {key}"));
    let Some(bytes) = storage
        .backend
        .read_prefix(&key, format::control_limit(storage))
        .await
        .map_err(|error| format::storage_error(storage, &key, error))?
    else {
        return Ok(None);
    };
    let generation: Generation = format::open_control(storage, &key, bytes)?;
    if generation.version != GENERATION_FORMAT
        || generation.sequence != sequence
        || generation.repository_id != repository_id
    {
        return Err(invalid());
    }
    Ok(Some(generation))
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
