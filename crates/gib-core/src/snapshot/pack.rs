use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;
use std::sync::mpsc::sync_channel;
use std::thread;

use bytes::Bytes;
use sha2::{Digest as _, Sha256};

use super::format::{self, Codec, Digest, Locator, Record};
use super::locator::Reader;
use super::tuning::{BackupTuning, Limits};
use super::{BackupCancellation, BackupOperationId, SnapshotError, at};
use crate::Storage;
use crate::encryption::FRAME_SIZE;
use crate::storage::{CreateOutcome, PackCache};

const MAGIC: &[u8] = b"GIBPACK\x01";
pub(super) const PACK_TARGET: u64 = 8 * 1024 * 1024;
pub(super) const LOCAL_INITIAL_PACK_TARGET: u64 = 16 * 1024 * 1024;
const MAX_PLAIN_RECORD: u64 = (BackupTuning::MAX_CHUNK_TARGET * 2) as u64;
const REPAIR_SALT_SIZE: usize = 16;
// The published format allows one maximum-sized record plus framing.
pub(super) const MAX_PACK_LENGTH: u64 = {
    let single_record_pack =
        MAX_PLAIN_RECORD + (MAGIC.len() + FRAME_SIZE + REPAIR_SALT_SIZE) as u64;
    if PACK_TARGET > single_record_pack {
        PACK_TARGET
    } else {
        single_record_pack
    }
};
const _: () = assert!(LOCAL_INITIAL_PACK_TARGET <= MAX_PACK_LENGTH);
pub(super) const PACK_HEADER: usize = MAGIC.len() + REPAIR_SALT_SIZE;
// A chunk can keep a staging map node while its encoded result gains
// segment descriptors, their ownership metadata and a locator range.
// Charge their allocation and spare capacity even for tiny payloads.
pub(super) const RECORD_BUFFER_OVERHEAD: usize = 512;
// The first staging map allocation has spare slots before any other record
// can amortize them.
pub(super) const WINDOW_BUFFER_OVERHEAD: usize = 512;
const PARALLEL_FILE_HASH_MIN: u64 = 1024 * 1024;
const STORING: &str = "Backup pack encoding";

pub(super) struct PackBuilder {
    limits: Limits,
    records: Window,
    seen: BTreeSet<Digest>,
}

#[derive(Default)]
pub(super) struct Window {
    chunks: BTreeMap<Digest, Vec<u8>>,
    reserved: usize,
    single: Option<(Digest, Vec<u8>)>,
}

pub(super) struct StagedFile {
    pub content: Digest,
    pub length: u64,
    pub chunks: Vec<Digest>,
}

#[derive(Default)]
pub(super) struct TransferStats {
    pub uploaded_bytes: u64,
    pub data_pack_bytes_uploaded: u64,
    pub peak_reserved_bytes: usize,
    pub peak_processing_workers: usize,
}

impl PackBuilder {
    pub(super) fn new(limits: Limits) -> Self {
        Self {
            limits,
            records: Window::default(),
            seen: BTreeSet::new(),
        }
    }

    pub(super) fn work_bytes(&self) -> u64 {
        self.records
            .chunks
            .values()
            .map(|bytes| bytes.len() as u64)
            .sum()
    }

    pub(super) fn stage_file(
        &mut self,
        path: &Path,
        source: impl Read,
        limit: u64,
        flush: impl FnMut(Window) -> Result<(), SnapshotError>,
    ) -> Result<StagedFile, SnapshotError> {
        if self.limits.parallel_file_hash && limit >= PARALLEL_FILE_HASH_MIN {
            self.stage_file_with_hasher(path, source, limit, flush)
        } else {
            self.stage_file_serial(path, source, limit, flush)
        }
    }

    fn stage_file_serial(
        &mut self,
        path: &Path,
        source: impl Read,
        limit: u64,
        mut flush: impl FnMut(Window) -> Result<(), SnapshotError>,
    ) -> Result<StagedFile, SnapshotError> {
        // No chunk boundary is possible before the minimum chunk length.
        let mut hash = (limit > self.limits.min_chunk as u64).then(Sha256::new);
        let (length, chunks) = self.read_chunks(
            path,
            source,
            limit,
            |bytes| {
                if let Some(hash) = &mut hash {
                    hash.update(bytes);
                }
            },
            |builder, chunk, chunks| {
                let digest = Digest::of(&*chunk);
                chunks.push(digest);
                builder.stage_hashed_chunk(digest, chunk, &mut flush)
            },
        )?;
        let content = match hash {
            Some(hash) => Digest::from_sha256(hash),
            None => chunks.first().copied().unwrap_or_else(|| Digest::of(&[])),
        };
        Ok(StagedFile {
            content,
            length,
            chunks,
        })
    }

    fn stage_file_with_hasher(
        &mut self,
        path: &Path,
        source: impl Read,
        limit: u64,
        mut flush: impl FnMut(Window) -> Result<(), SnapshotError>,
    ) -> Result<StagedFile, SnapshotError> {
        thread::scope(|threads| {
            let (submit, input) = sync_channel::<(Digest, Vec<u8>)>(0);
            let (complete, output) = sync_channel(1);
            let worker = thread::Builder::new()
                .name("gib-file-hash".into())
                .spawn_scoped(threads, move || {
                    let mut hash = Sha256::new();
                    while let Ok((digest, bytes)) = input.recv() {
                        hash.update(&bytes);
                        if complete.send((digest, bytes)).is_err() {
                            break;
                        }
                    }
                    Digest::from_sha256(hash)
                });
            let Ok(worker) = worker else {
                return self.stage_file_serial(path, source, limit, flush);
            };

            let stopped = || SnapshotError::io(path, io::Error::other("file hash worker stopped"));
            let mut in_flight = false;
            let captured = self.read_chunks(
                path,
                source,
                limit,
                |_| {},
                |builder, chunk, chunks| {
                    let digest = Digest::of(&*chunk);
                    chunks.push(digest);
                    // Move the new chunk while the scanner submits the
                    // previous one. At most one extra chunk enters the worker.
                    let previous = if in_flight {
                        Some(output.recv().map_err(|_| stopped())?)
                    } else {
                        None
                    };
                    submit
                        .send((digest, std::mem::take(chunk)))
                        .map_err(|_| stopped())?;
                    in_flight = true;
                    if let Some((digest, mut bytes)) = previous {
                        builder.stage_hashed_chunk(digest, &mut bytes, &mut flush)?;
                    }
                    Ok(())
                },
            );
            drop(submit);
            let captured = captured.and_then(|captured| {
                if in_flight {
                    let (digest, mut bytes) = output.recv().map_err(|_| stopped())?;
                    self.stage_hashed_chunk(digest, &mut bytes, &mut flush)?;
                }
                Ok(captured)
            });
            // Closing both channel ends before joining also handles read or
            // staging failures with the last chunk still in flight.
            drop(output);
            let content = worker.join().map_err(|_| stopped());
            let (length, chunks) = captured?;
            Ok(StagedFile {
                content: content?,
                length,
                chunks,
            })
        })
    }

    fn read_chunks(
        &mut self,
        path: &Path,
        source: impl Read,
        limit: u64,
        mut update: impl FnMut(&[u8]),
        mut consume: impl FnMut(&mut Self, &mut Vec<u8>, &mut Vec<Digest>) -> Result<(), SnapshotError>,
    ) -> Result<(u64, Vec<Digest>), SnapshotError> {
        if self.limits.single_record_window {
            return self.read_single_record_windows(path, source, limit, update, consume);
        }
        let mut reader = BufReader::with_capacity(self.limits.read_buffer, source);
        let mut chunk = Vec::new();
        let mut rolling = 0u64;
        let mut length = 0u64;
        let mut chunks = Vec::new();
        while length < limit {
            let bytes = at(path, reader.fill_buf())?;
            let remaining = usize::try_from(limit - length).unwrap_or(usize::MAX);
            let bytes = &bytes[..bytes.len().min(remaining)];
            if bytes.is_empty() {
                break;
            }
            update(bytes);
            let mut start = 0;
            while start < bytes.len() {
                let (count, cut) =
                    next_chunk_boundary(&bytes[start..], chunk.len(), &mut rolling, self.limits);
                let end = start + count;
                self.append_chunk(&mut chunk, &bytes[start..end], remaining - start);
                if cut {
                    consume(self, &mut chunk, &mut chunks)?;
                    rolling = 0;
                }
                start = end;
            }
            let consumed = bytes.len();
            length += consumed as u64;
            reader.consume(consumed);
        }
        if !chunk.is_empty() {
            consume(self, &mut chunk, &mut chunks)?;
        }
        Ok((length, chunks))
    }

    fn read_single_record_windows(
        &mut self,
        path: &Path,
        mut source: impl Read,
        limit: u64,
        mut update: impl FnMut(&[u8]),
        mut consume: impl FnMut(&mut Self, &mut Vec<u8>, &mut Vec<Digest>) -> Result<(), SnapshotError>,
    ) -> Result<(u64, Vec<Digest>), SnapshotError> {
        let mut bytes = Vec::new();
        let mut length = 0;
        let mut rolling = 0;
        let mut consumed = 0;
        let mut chunks = Vec::new();
        loop {
            if consumed == bytes.len() {
                if length == limit {
                    break;
                }
                // Read directly into the chunk allocation. The only possible
                // prefetch is a suffix of this buffer, not a second read buffer.
                let pending = usize::try_from(limit - length).unwrap_or(usize::MAX);
                let size = self
                    .limits
                    .max_chunk
                    .min(bytes.len().saturating_add(pending));
                let start = bytes.len();
                let read = self.limits.read_buffer.min(size - start);
                bytes.reserve_exact(size - start);
                bytes.resize(start + read, 0);
                let read = at(path, source.read(&mut bytes[start..]))?;
                bytes.truncate(start + read);
                if read == 0 {
                    break;
                }
                length += read as u64;
                update(&bytes[start..]);
            }
            let (count, cut) =
                next_chunk_boundary(&bytes[consumed..], consumed, &mut rolling, self.limits);
            consumed += count;
            if cut {
                let suffix = bytes.split_off(consumed);
                // Only the recorded bytes and a suffix fit in the encoding
                // phase. Compact before handing ownership to the writer.
                let mut complete = bytes.into_boxed_slice().into_vec();
                consume(self, &mut complete, &mut chunks)?;
                bytes = suffix;
                consumed = 0;
                rolling = 0;
            }
        }
        if !bytes.is_empty() {
            let mut complete = bytes.into_boxed_slice().into_vec();
            consume(self, &mut complete, &mut chunks)?;
        }
        Ok((length, chunks))
    }

    fn append_chunk(&self, chunk: &mut Vec<u8>, bytes: &[u8], remaining: usize) {
        if chunk.capacity() == 0 {
            *chunk = Vec::with_capacity(self.limits.max_chunk.min(remaining));
        }
        chunk.extend_from_slice(bytes);
    }

    fn stage_hashed_chunk(
        &mut self,
        digest: Digest,
        bytes: &mut Vec<u8>,
        flush: &mut impl FnMut(Window) -> Result<(), SnapshotError>,
    ) -> Result<(), SnapshotError> {
        if self.seen.insert(digest) {
            if self.limits.single_record_window {
                return flush(Window {
                    single: Some((digest, std::mem::take(bytes))),
                    ..Window::default()
                });
            }
            self.records.reserved += bytes.capacity() + self.limits.frame + RECORD_BUFFER_OVERHEAD;
            self.records.chunks.insert(digest, std::mem::take(bytes));
            if self.records.reserved >= self.limits.handoff_bytes {
                flush(std::mem::take(&mut self.records))?;
            }
        } else {
            bytes.clear();
        }
        Ok(())
    }

    pub(super) async fn seal(
        &mut self,
        writer: &mut PackWriter<'_, '_>,
        report: impl FnMut(u64, u64),
    ) -> Result<(), SnapshotError> {
        writer
            .store(std::mem::take(&mut self.records), true, report)
            .await
    }
}

fn next_chunk_boundary(
    bytes: &[u8],
    chunk_len: usize,
    rolling: &mut u64,
    limits: Limits,
) -> (usize, bool) {
    let end = (limits.max_chunk - chunk_len).min(bytes.len());
    // Earlier bytes shift out of the bits we inspect before the first
    // possible cut. Keep the original boundary rule without hashing them.
    let warm = limits
        .min_chunk
        .saturating_sub(limits.chunk_mask.count_ones() as usize)
        .saturating_sub(chunk_len)
        .min(end);
    let first = limits.min_chunk.saturating_sub(chunk_len + 1).min(end);
    for &byte in &bytes[warm..first] {
        *rolling = rolling.wrapping_shl(1).wrapping_add(GEAR[byte as usize]);
    }
    // Check both possible boundaries in a pair. The intermediate value is
    // twice the first byte's Gear hash, so its mask is shifted by one as well.
    let doubled_mask = limits.chunk_mask << 1;
    let (pairs, tail) = bytes[first..end].as_chunks::<2>();
    for (index, &[a, b]) in pairs.iter().enumerate() {
        let doubled = (*rolling << 2).wrapping_add(DOUBLED_GEAR[a as usize]);
        if doubled & doubled_mask == 0 {
            *rolling = (*rolling << 1).wrapping_add(GEAR[a as usize]);
            return (first + 2 * index + 1, true);
        }
        *rolling = doubled.wrapping_add(GEAR[b as usize]);
        if *rolling & limits.chunk_mask == 0 {
            return (first + 2 * index + 2, true);
        }
    }
    if let &[byte] = tail {
        *rolling = rolling.wrapping_shl(1).wrapping_add(GEAR[byte as usize]);
        if *rolling & limits.chunk_mask == 0 {
            return (end, true);
        }
    }
    (end, chunk_len + end == limits.max_chunk)
}
pub(super) struct PackWriter<'a, 'work> {
    storage: &'a Storage,
    index: Reader<'a>,
    limits: Limits,
    current: Option<OpenPack>,
    batch: PackBatch,
    pub(super) entries: Locator,
    pub(super) stats: TransferStats,
    work: &'work mut super::pending::Work<'a>,
    cancellation: &'a BackupCancellation,
    operation_id: BackupOperationId,
    salt: Option<[u8; REPAIR_SALT_SIZE]>,
}

impl<'a, 'work> PackWriter<'a, 'work> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        storage: &'a Storage,
        locator: Option<Digest>,
        entries: Locator,
        repair: bool,
        limits: Limits,
        cancellation: &'a BackupCancellation,
        operation_id: BackupOperationId,
        work: &'work mut super::pending::Work<'a>,
    ) -> Result<Self, SnapshotError> {
        let index = Reader::deferred(storage, locator);
        let mut salt = [0; REPAIR_SALT_SIZE];
        if repair {
            getrandom::fill(&mut salt)
                .map_err(|error| SnapshotError::io(storage.location(), error.into()))?;
        }
        Ok(Self {
            storage,
            index,
            limits,
            current: None,
            batch: PackBatch::default(),
            entries,
            stats: TransferStats::default(),
            work,
            cancellation,
            operation_id,
            salt: repair.then_some(salt),
        })
    }

    pub(super) async fn store(
        &mut self,
        window: Window,
        final_window: bool,
        report_work: impl FnMut(u64, u64),
    ) -> Result<(), SnapshotError> {
        self.cancellation.check(Some(self.operation_id))?;
        if window.chunks.is_empty()
            && window.single.is_none()
            && self.current.is_none()
            && self.batch.packs.is_empty()
        {
            return Ok(());
        }
        self.stats.peak_reserved_bytes =
            self.stats.peak_reserved_bytes.max(self.limits.reservation);
        let mut output = Assembler {
            storage: self.storage,
            limits: self.limits,
            current: self.current.take(),
            batch: &mut self.batch,
            entries: &mut self.entries,
            stats: &mut self.stats,
            report_upload: report_work,
            work: self.work,
            cancellation: self.cancellation,
            operation_id: self.operation_id,
            salt: self.salt,
        };
        let mut jobs = Vec::with_capacity(self.limits.workers.min(window.chunks.len()));
        for (digest, raw) in window.chunks.into_iter().chain(window.single) {
            if output.entries.contains_key(&digest) {
                output.report_completed(raw.len() as u64);
                continue;
            }
            if let Some(record) = self.index.get(digest).await? {
                if !valid_reference(self.storage, &record) {
                    return Err(SnapshotError::Integrity(format!(
                        "invalid pack range for chunk {digest}"
                    )));
                }
                output.report_completed(raw.len() as u64);
                continue;
            }
            if self.limits.single_record_window {
                output.stats.peak_processing_workers = 1;
                let handle = output.encode(digest, raw);
                output.append_worker_result(handle).await?;
            } else {
                jobs.push((digest, raw));
                if jobs.len() == self.limits.workers {
                    output.transform(&mut jobs).await?;
                }
            }
        }
        output.transform(&mut jobs).await?;
        if (final_window
            || output
                .current
                .as_ref()
                .is_some_and(|pack| pack.reserved > self.limits.retain_bytes))
            && let Some(pack) = output.current.take()
        {
            output.queue_pack(pack).await?;
        }
        if final_window {
            output.flush_pack_batch().await?;
        }
        self.current = output.current.take();
        Ok(())
    }

    pub(super) fn pending_bytes(&self) -> u64 {
        self.batch
            .packs
            .iter()
            .map(|pack| pack.raw_bytes)
            .sum::<u64>()
            + self.current.as_ref().map_or(0, |pack| pack.raw_bytes)
    }

    pub(super) async fn flush_pack_checkpoints(&mut self) -> Result<(), SnapshotError> {
        self.work
            .flush_pack_checkpoints(&mut self.stats.uploaded_bytes)
            .await
    }

    pub(super) fn finish(self) -> (Locator, TransferStats, Reader<'a>) {
        (self.entries, self.stats, self.index)
    }
}

#[derive(Default)]
struct PackBatch {
    packs: Vec<OpenPack>,
    reserved: usize,
    first_pack_uploaded: bool,
}

struct Assembler<'a, 'work, 'storage, F> {
    storage: &'a Storage,
    limits: Limits,
    current: Option<OpenPack>,
    batch: &'work mut PackBatch,
    entries: &'work mut Locator,
    stats: &'work mut TransferStats,
    report_upload: F,
    work: &'work mut super::pending::Work<'storage>,
    cancellation: &'a BackupCancellation,
    operation_id: BackupOperationId,
    salt: Option<[u8; REPAIR_SALT_SIZE]>,
}

type EncodedChunk = (Digest, usize, Codec, Vec<u8>, Option<[u8; FRAME_SIZE]>);

impl<F: FnMut(u64, u64)> Assembler<'_, '_, '_, F> {
    fn report_completed(&mut self, bytes: u64) {
        (self.report_upload)(bytes, self.stats.data_pack_bytes_uploaded);
    }

    async fn transform(&mut self, jobs: &mut Vec<(Digest, Vec<u8>)>) -> Result<(), SnapshotError> {
        self.cancellation.check(Some(self.operation_id))?;
        self.stats.peak_processing_workers = self.stats.peak_processing_workers.max(jobs.len());

        if self.limits.encoder.is_none() && self.storage.encryption.is_none() {
            for (digest, raw) in jobs.drain(..) {
                self.append_encoded((digest, raw.len(), Codec::Raw, raw, None))
                    .await?;
            }
            return Ok(());
        }
        let handles: Vec<_> = jobs
            .drain(..)
            .map(|(digest, raw)| self.encode(digest, raw))
            .collect();
        for handle in handles {
            self.append_worker_result(handle).await?;
        }
        Ok(())
    }

    fn encode(
        &self,
        digest: Digest,
        raw: Vec<u8>,
    ) -> tokio::task::JoinHandle<io::Result<EncodedChunk>> {
        let encoder = self.limits.encoder;
        let encryption = self.storage.encryption.clone();
        tokio::task::spawn_blocking(move || {
            let raw_length = raw.len();
            let (codec, mut bytes) = match encoder {
                Some(encoder) => encoder.encode(raw)?,
                None => (Codec::Raw, raw),
            };
            let frame = encryption
                .map(|key| key.seal(&record_aad(digest, raw_length, codec), &mut bytes))
                .transpose()?;
            Ok((digest, raw_length, codec, bytes, frame))
        })
    }

    async fn append_worker_result(
        &mut self,
        handle: tokio::task::JoinHandle<io::Result<EncodedChunk>>,
    ) -> Result<(), SnapshotError> {
        let record = at(
            Path::new(STORING),
            at(Path::new(STORING), handle.await.map_err(io::Error::other))?,
        )?;
        self.append_encoded(record).await
    }

    async fn append_encoded(
        &mut self,
        (digest, raw_length, codec, bytes, frame): EncodedChunk,
    ) -> Result<(), SnapshotError> {
        let stored_length = bytes.len() + frame.as_ref().map_or(0, |frame| frame.len());
        // Keep the first resumable checkpoint available as early as it was
        // with the ordinary pack target.
        let target = if self.batch.first_pack_uploaded {
            self.limits.pack_target
        } else {
            PACK_TARGET
        };
        if self
            .current
            .as_ref()
            .is_some_and(|pack| pack.length + stored_length as u64 > target)
        {
            let pack = self.current.take().expect("full pack");
            self.queue_pack(pack).await?;
        }
        self.current
            .get_or_insert_with(|| OpenPack::new(self.salt.as_ref()))
            .add(digest, raw_length, codec, bytes, frame.as_ref());
        Ok(())
    }

    async fn queue_pack(&mut self, pack: OpenPack) -> Result<(), SnapshotError> {
        const MAX_BATCH_PACKS: usize = 4;
        let budget = self.limits.pack_batch_budget();
        if budget == 0 || !self.batch.first_pack_uploaded {
            self.upload(pack).await?;
            self.batch.first_pack_uploaded = true;
            return Ok(());
        }
        let reservation = pack.batch_reservation();
        if reservation > budget - self.batch.reserved {
            self.flush_pack_batch().await?;
        }
        if reservation > budget {
            return self.upload(pack).await;
        }
        self.batch.reserved += reservation;
        self.stats.peak_reserved_bytes = self
            .stats
            .peak_reserved_bytes
            .max(self.limits.reservation + self.batch.reserved);
        self.batch.packs.push(pack);
        // Storage writes share a byte limit. The source-processing ceiling
        // applies to scanning, hashing and transforming the next window.
        if self.batch.packs.len() == MAX_BATCH_PACKS {
            self.flush_pack_batch().await?;
        }
        Ok(())
    }

    async fn flush_pack_batch(&mut self) -> Result<(), SnapshotError> {
        if self.batch.packs.is_empty() {
            return Ok(());
        }
        // Preserve checkpoints for completed batches and discard queued packs
        // if cancellation arrives before their writes have started.
        self.cancellation.check(Some(self.operation_id))?;
        self.batch.reserved = 0;
        let mut packs = std::mem::take(&mut self.batch.packs);
        if packs.len() == 1 {
            return self.upload(packs.pop().expect("one queued pack")).await;
        }
        let objects: Vec<_> = packs
            .iter_mut()
            .map(|pack| {
                let key = format::object_key(format::PACK, pack.digest());
                (key, std::mem::take(&mut pack.data))
            })
            .collect();
        let outcomes = self
            .storage
            .backend
            .create_batch_if_absent(&objects)
            .await
            .map_err(|error| format::storage_error(self.storage, format::PACK, error))?;
        match outcomes {
            Some(outcomes) => {
                if outcomes.len() != packs.len() {
                    return Err(SnapshotError::Integrity(
                        "incomplete pack batch outcome".into(),
                    ));
                }
                for ((pack, (key, body)), outcome) in packs.into_iter().zip(objects).zip(outcomes) {
                    // The finished body already reserves the bytes that a
                    // read-back can need when a pack was published earlier.
                    drop(body);
                    self.record_pack(pack, &key, outcome).await?;
                }
                self.check_cancellation().await
            }
            None => {
                for (mut pack, (_, parts)) in packs.into_iter().zip(objects) {
                    pack.data = parts;
                    self.upload(pack).await?;
                }
                Ok(())
            }
        }
    }

    async fn upload(&mut self, mut pack: OpenPack) -> Result<(), SnapshotError> {
        let digest = pack.digest();
        let key = format::object_key(format::PACK, digest);
        let outcome = self
            .storage
            .backend
            .create_pack_if_absent(
                &key,
                std::mem::take(&mut pack.data),
                pack.length,
                &digest.to_string(),
            )
            .await
            .map_err(|error| format::storage_error(self.storage, &key, error))?;
        self.record_pack(pack, &key, outcome).await?;
        self.check_cancellation().await
    }

    async fn record_pack(
        &mut self,
        pack: OpenPack,
        key: &str,
        outcome: CreateOutcome,
    ) -> Result<(), SnapshotError> {
        let digest = pack.digest();
        match outcome {
            CreateOutcome::Created => {
                self.stats.uploaded_bytes += pack.length;
                self.stats.data_pack_bytes_uploaded += pack.length;
            }
            CreateOutcome::AlreadyExists => {
                format::verify_file(self.storage, key, digest, pack.length).await?;
            }
        }
        self.report_completed(pack.raw_bytes);
        let records: Locator = pack
            .ranges
            .into_iter()
            .map(|(chunk, offset, length, codec, decoded_length)| {
                (
                    chunk,
                    Record {
                        pack: digest,
                        offset,
                        length,
                        codec,
                        decoded_length,
                    },
                )
            })
            .collect();
        self.work
            .save_pack(
                digest,
                pack.length,
                &records,
                &mut self.stats.uploaded_bytes,
            )
            .await?;
        self.entries.extend(records);
        Ok(())
    }

    async fn check_cancellation(&mut self) -> Result<(), SnapshotError> {
        if let Err(error) = self.cancellation.check(Some(self.operation_id)) {
            self.work
                .flush_pack_checkpoints(&mut self.stats.uploaded_bytes)
                .await?;
            return Err(error);
        }
        Ok(())
    }
}
struct OpenPack {
    data: Vec<Bytes>,
    hash: Sha256,
    length: u64,
    raw_bytes: u64,
    reserved: usize,
    ranges: Vec<PackRange>,
}

type PackRange = (Digest, u64, u64, Codec, Option<usize>);

impl OpenPack {
    fn new(salt: Option<&[u8; REPAIR_SALT_SIZE]>) -> Self {
        let mut hash = Sha256::new();
        hash.update(MAGIC);
        let mut data = vec![Bytes::from_static(MAGIC)];
        let mut length = MAGIC.len() as u64;
        if let Some(salt) = salt {
            // A repaired staged pack gets a new immutable object key.
            data.push(Bytes::copy_from_slice(salt));
            hash.update(salt);
            length += salt.len() as u64;
        }
        Self {
            data,
            hash,
            length,
            raw_bytes: 0,
            reserved: 0,
            ranges: Vec::new(),
        }
    }

    fn digest(&self) -> Digest {
        Digest::from_sha256(self.hash.clone())
    }

    fn batch_reservation(&self) -> usize {
        // Local clones the segment descriptors into blocking jobs. The clone
        // shares the original record and descriptor allocations.
        self.reserved
            + PACK_HEADER
            + std::mem::size_of::<Self>()
            + self.data.len() * std::mem::size_of::<Bytes>()
    }

    fn add(
        &mut self,
        digest: Digest,
        raw_length: usize,
        codec: Codec,
        bytes: Vec<u8>,
        frame: Option<&[u8; FRAME_SIZE]>,
    ) {
        self.hash.update(&bytes);
        let mut stored_length = bytes.len() as u64;
        self.reserved += bytes.capacity() + RECORD_BUFFER_OVERHEAD;
        self.data.push(Bytes::from(bytes));
        if let Some(frame) = frame {
            self.data.push(Bytes::copy_from_slice(frame));
            self.hash.update(frame);
            self.reserved += FRAME_SIZE;
            stored_length += FRAME_SIZE as u64;
        }
        let decoded_length = match codec {
            Codec::Raw => None,
            Codec::Zstandard => Some(raw_length),
        };
        self.ranges
            .push((digest, self.length, stored_length, codec, decoded_length));
        self.length += stored_length;
        self.raw_bytes += raw_length as u64;
    }
}

fn protection_overhead(storage: &Storage) -> u64 {
    storage.encryption.as_ref().map_or(0, |_| FRAME_SIZE as u64)
}

pub(super) fn logical_length(storage: &Storage, record: &Record) -> Option<u64> {
    let length = record.length.checked_sub(protection_overhead(storage))?;
    if !(1..=MAX_PLAIN_RECORD).contains(&length) {
        return None;
    }
    match record.codec {
        Codec::Raw if record.decoded_length.is_none() => Some(length),
        Codec::Zstandard => record
            .decoded_length
            .map(|length| length as u64)
            .filter(|decoded| *decoded <= MAX_PLAIN_RECORD && *decoded > length),
        Codec::Raw => None,
    }
}

pub(super) fn valid_reference(storage: &Storage, record: &Record) -> bool {
    record.offset >= MAGIC.len() as u64
        && record
            .offset
            .checked_add(record.length)
            .is_some_and(|end| end <= MAX_PACK_LENGTH)
        && logical_length(storage, record).is_some()
}

fn record_aad(digest: Digest, length: usize, codec: Codec) -> [u8; 55] {
    let mut aad = [0; 55];
    aad[..13].copy_from_slice(b"gib.v1/chunk\0");
    aad[14] = match codec {
        Codec::Raw => 0,
        Codec::Zstandard => 1,
    };
    aad[15..47].copy_from_slice(digest.as_bytes());
    aad[47..].copy_from_slice(&(length as u64).to_le_bytes());
    aad
}

pub(super) async fn read_record(
    storage: &Storage,
    record: Record,
    digest: Digest,
    cache: &mut PackCache,
) -> Result<Vec<u8>, SnapshotError> {
    if !valid_reference(storage, &record) {
        return Err(SnapshotError::Integrity(format!(
            "invalid pack range for chunk {digest}"
        )));
    }
    let key = format::object_key(format::PACK, record.pack);
    let length = record.length as usize;
    let mut bytes = storage
        .backend
        .read_pack_range(&key, record.pack.as_bytes(), record.offset, length, cache)
        .await
        .map_err(|error| format::storage_error(storage, &key, error))?;
    if bytes.len() != length {
        return Err(SnapshotError::Integrity(format!(
            "truncated chunk {digest} in {key}"
        )));
    }
    let expected = logical_length(storage, &record).expect("validated pack reference") as usize;
    if let Some(encryption) = &storage.encryption {
        let (body, frame) = bytes
            .split_last_chunk_mut::<FRAME_SIZE>()
            .expect("validated frame length");
        let aad = record_aad(digest, expected, record.codec);
        encryption.open(&aad, body, frame).map_err(|_| {
            SnapshotError::Integrity(format!("authentication failed for chunk {digest} in {key}"))
        })?;
        bytes.truncate(length - FRAME_SIZE);
    }
    let decoded = match record.codec {
        Codec::Raw => bytes,
        Codec::Zstandard => zstd::bulk::decompress(&bytes, expected)
            .map_err(|error| SnapshotError::Integrity(format!("{key}: {error}")))?,
    };
    if decoded.len() != expected || Digest::of(&decoded) != digest {
        return Err(SnapshotError::Integrity(format!(
            "checksum mismatch for chunk {digest} in {key}"
        )));
    }
    Ok(decoded)
}

// Fixed SplitMix64 values for Gear content-defined chunking. Repositories
// store chunk identities and lengths, independent of this boundary algorithm.
const GEAR: [u64; 256] = {
    let mut table = [0; 256];
    let mut seed = 0x9e3779b97f4a7c15u64;
    let mut i = 0;
    while i < table.len() {
        seed = seed.wrapping_add(0x9e3779b97f4a7c15);
        let mut value = seed;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d049bb133111eb);
        table[i] = value ^ (value >> 31);
        i += 1;
    }
    table
};

const DOUBLED_GEAR: [u64; 256] = {
    let mut table = GEAR;
    let mut i = 0;
    while i < table.len() {
        table[i] <<= 1;
        i += 1;
    }
    table
};

#[cfg(test)]
mod boundaries {
    use super::*;

    #[test]
    fn one_record_windows_match_short_reads_without_seeking() {
        struct ShortReads<'a>(&'a [u8]);

        impl Read for ShortReads<'_> {
            fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
                let size = target.len().min(11_413);
                self.0.read(&mut target[..size])
            }
        }

        let mut state = 1371_u64;
        let bytes: Vec<_> = (0..256 * 1024 + 19)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        let tuning = BackupTuning {
            chunk_size: 16 * 1024,
            ..BackupTuning::default()
        };
        let ordinary = tuning.limits(false).unwrap();
        let mut minimum = ordinary;
        minimum.single_record_window = true;
        let mut total = 0;
        let path = Path::new("fixture");
        let captured = PackBuilder::new(minimum)
            .stage_file(path, ShortReads(&bytes), bytes.len() as u64 + 1, |window| {
                assert!(window.chunks.is_empty());
                let (_, record) = window.single.unwrap();
                assert_eq!(record.capacity(), record.len());
                total += record.len();
                Ok(())
            })
            .unwrap();
        let reference = PackBuilder::new(ordinary)
            .stage_file(path, bytes.as_slice(), bytes.len() as u64 + 1, |_| Ok(()))
            .unwrap();
        assert_eq!(total, bytes.len());
        assert_eq!(captured.length, reference.length);
        assert_eq!(captured.chunks, reference.chunks);
        assert_eq!(captured.content, Digest::of(&bytes));
    }

    #[test]
    fn serial_and_parallel_file_hashes_match_at_small_and_large_eof() {
        let mut state = 113_u64;
        let data: Vec<_> = (0..2 * 1024 * 1024 + 17)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        let path = Path::new("fixture");
        for encrypted in [false, true] {
            let limits = BackupTuning::default().limits(encrypted).unwrap();
            let mut serial = PackBuilder::new(limits);
            let local = limits.for_initial_local_backup();
            assert!(local.parallel_file_hash);
            let mut parallel = PackBuilder::new(local);
            for len in [0, 1, limits.min_chunk - 1, limits.min_chunk, data.len()] {
                let input = &data[..len];
                // The scanner expects the requested file length plus an
                // extra byte to detect growth. The reader ends at the actual EOF.
                let limit = len as u64 + 1;
                let reference = serial.stage_file(path, input, limit, |_| Ok(())).unwrap();
                let actual = parallel.stage_file(path, input, limit, |_| Ok(())).unwrap();
                assert_eq!(actual.length, len as u64);
                assert_eq!(actual.content, Digest::of(input));
                assert_eq!(actual.content, reference.content);
                assert_eq!(actual.chunks, reference.chunks);
            }
        }
    }

    #[test]
    fn parallel_file_hash_joins_after_read_and_staging_failures() {
        struct FailingRead;

        impl Read for FailingRead {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("injected source read failure"))
            }
        }

        let mut limits = BackupTuning::default()
            .limits(false)
            .unwrap()
            .for_initial_local_backup();
        assert!(limits.parallel_file_hash);
        let path = Path::new("fixture");
        let limit = PARALLEL_FILE_HASH_MIN + 1;
        let unstable = io::repeat(42)
            .take(limits.max_chunk as u64 + 8192)
            .chain(FailingRead);
        let mut scanner = PackBuilder::new(limits);
        let failed = scanner.stage_file(path, unstable, limit, |_| Ok(()));
        assert!(
            matches!(failed, Err(SnapshotError::Io { source, .. }) if source.to_string() == "injected source read failure")
        );

        limits.handoff_bytes = 1;
        let mut scanner = PackBuilder::new(limits);
        let data = vec![17; limit as usize];
        let canceled = scanner.stage_file(path, data.as_slice(), limit, |_| {
            Err(SnapshotError::BackupCanceled { operation_id: None })
        });
        assert!(matches!(
            canceled,
            Err(SnapshotError::BackupCanceled { .. })
        ));
        let next = scanner
            .stage_file(path, data.as_slice(), limit, |_| Ok(()))
            .unwrap();
        assert_eq!(next.length, limit);
        assert_eq!(next.content, Digest::of(&data));
    }

    #[test]
    fn skipping_bytes_that_shift_out_preserves_chunk_digests() {
        let mut state = 47_u64;
        let random: Vec<_> = (0..1024 * 1024 + 19)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        let repeated = random[..4096].repeat(129);
        for bytes in [&random, &repeated] {
            for chunk_size in [1, 1537, 8192, 64 * 1024, 256 * 1024] {
                let limits = BackupTuning {
                    chunk_size,
                    compress: 0,
                    ..BackupTuning::default()
                }
                .limits(false)
                .unwrap();
                let mut expected = Vec::new();
                let mut start = 0;
                let mut rolling = 0_u64;
                for (index, &byte) in bytes.iter().enumerate() {
                    rolling = rolling.wrapping_shl(1).wrapping_add(GEAR[byte as usize]);
                    let end = index + 1;
                    let length = end - start;
                    if length == limits.max_chunk
                        || (length >= limits.min_chunk && rolling & limits.chunk_mask == 0)
                    {
                        expected.push(Digest::of(&bytes[start..end]));
                        start = end;
                        rolling = 0;
                    }
                }
                if start < bytes.len() {
                    expected.push(Digest::of(&bytes[start..]));
                }
                let captured = PackBuilder::new(limits)
                    .stage_file(
                        Path::new("fixture"),
                        bytes.as_slice(),
                        bytes.len() as u64,
                        |_| Ok(()),
                    )
                    .unwrap();
                assert_eq!(captured.chunks, expected, "chunk size {chunk_size}");
                assert_eq!(captured.content, Digest::of(bytes));
            }
        }
    }

    #[test]
    fn tiny_records_cannot_accumulate_an_unbounded_window_under_a_small_budget() {
        let memory_budget = 128 * 1024;
        let limits = BackupTuning {
            chunk_size: 1024,
            compress: 0,
            memory_budget,
            ..BackupTuning::default()
        }
        .limits(false)
        .unwrap();
        assert!(!limits.overlap);
        let mut builder = PackBuilder::new(limits);
        let mut handed_off = 0;
        for value in 0_u16..20_000 {
            builder
                .stage_file(
                    Path::new("fixture"),
                    value.to_le_bytes().as_slice(),
                    2,
                    |window| {
                        assert!(window.reserved <= memory_budget - limits.read_buffer);
                        assert!(window.chunks.len() * RECORD_BUFFER_OVERHEAD <= window.reserved);
                        assert!(window.chunks.len() < 196);
                        handed_off += 1;
                        Ok(())
                    },
                )
                .unwrap();
        }
        assert!(handed_off >= 100);
        let mut pack = OpenPack::new(None);
        for value in 0_u16..1000 {
            let mut bytes = Vec::with_capacity(3);
            bytes.extend_from_slice(&value.to_le_bytes());
            pack.add(Digest::of(&bytes), 2, Codec::Raw, bytes, None);
        }
        let descriptor_bytes = pack.data.capacity() * std::mem::size_of::<Bytes>()
            + pack.ranges.capacity() * std::mem::size_of::<PackRange>();
        assert!(pack.reserved >= descriptor_bytes + 3000);
        assert!(
            pack.batch_reservation()
                >= pack.reserved + pack.data.len() * std::mem::size_of::<Bytes>()
        );
    }
}
