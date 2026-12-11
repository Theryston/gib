use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::format::{self, ChangeRecord, Digest, EntryKind, Locator, Manifest};
use super::source::Captured;
use super::{BackupPhase, BackupWarning, Progress, SnapshotError, SnapshotId, locator, tree};
use crate::storage::CreateOutcome;
use crate::{RepositoryId, Storage};

const GENERATION_FORMAT: u32 = 1;

#[derive(Serialize, Deserialize)]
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
    mut staged_records: Locator,
    damaged_packs: BTreeSet<Digest>,
    cancellation: &super::BackupCancellation,
) -> Result<Published, SnapshotError> {
    let sequence = next_generation(previous.as_ref().map_or(0, |previous| previous.sequence))?;
    let mut random = [0; 16];
    getrandom::fill(&mut random)
        .map_err(|error| SnapshotError::io(storage.location(), error.into()))?;
    let id = SnapshotId(uuid::Builder::from_random_bytes(random).into_uuid());

    let mut index =
        locator::Reader::open(storage, before.as_ref().map(|manifest| manifest.locator)).await?;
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
    let mut metadata_bytes = 0;
    work.save_files(&captured.tree, &captured.fingerprints, &mut metadata_bytes)
        .await?;
    let (sealed_packs, mut transfer) = captured
        .pack
        .seal(
            storage,
            &index,
            &additions,
            !damaged_packs.is_empty(),
            cancellation,
            provenance.operation,
            work,
            |written| progress.uploaded(written),
        )
        .await?;
    transfer.uploaded_bytes += metadata_bytes;
    cancellation.check(Some(provenance.operation))?;
    progress.phase(BackupPhase::Publishing);
    cancellation.check(Some(provenance.operation))?;
    additions.extend(sealed_packs);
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

    let bytes = format::encode(&generation)?;
    let sealed = [Digest::of(&bytes).as_bytes().as_slice(), &bytes].concat();
    let key = generation_key(sequence);
    cancellation.check(Some(provenance.operation))?;
    match storage
        .backend
        .create_if_absent(&key, &sealed)
        .await
        .map_err(|error| format::storage_error(storage, &key, error))?
    {
        CreateOutcome::Created => {
            transfer.uploaded_bytes += sealed.len() as u64;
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
        CreateOutcome::AlreadyExists => Err(SnapshotError::PublicationConflict {
            operation_id: provenance.operation,
        }),
    }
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
    let Some(head) = current_generation(storage, repository_id).await? else {
        return Ok(Vec::new());
    };
    let mut ids = Vec::new();
    if !head.removed_snapshots.contains(&head.snapshot_id) {
        ids.push(head.snapshot_id);
    }
    for sequence in (1..head.sequence).rev() {
        let id = load_generation(storage, repository_id, sequence)
            .await?
            .snapshot_id;
        if !head.removed_snapshots.contains(&id) {
            ids.push(id);
        }
    }
    Ok(ids)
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
    let key = generation_key(sequence);
    let invalid = || SnapshotError::Integrity(format!("invalid {key}"));
    let bytes = storage
        .backend
        .read_prefix(&key, format::METADATA_LIMIT + 33)
        .await
        .map_err(|error| format::storage_error(storage, &key, error))?
        .ok_or_else(invalid)?;
    let (checksum, payload) = bytes.split_first_chunk::<32>().ok_or_else(invalid)?;
    if payload.len() > format::METADATA_LIMIT || Digest::of(payload).as_bytes() != checksum {
        return Err(invalid());
    }
    let generation: Generation = format::decode(&key, payload)?;
    if generation.version != GENERATION_FORMAT
        || generation.sequence != sequence
        || generation.repository_id != repository_id
    {
        return Err(invalid());
    }
    Ok(generation)
}

pub(super) async fn load_snapshot(
    storage: &Storage,
    generation: &Generation,
) -> Result<Manifest, SnapshotError> {
    let snapshot: Manifest =
        format::load_object(storage, format::SNAPSHOT, generation.snapshot).await?;
    if snapshot.id != generation.snapshot_id {
        return Err(SnapshotError::Integrity(format!(
            "snapshot ID mismatch for generation {}",
            generation.sequence
        )));
    }
    Ok(snapshot)
}
