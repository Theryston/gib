use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use sha2::{Digest as _, Sha256};

use super::format::{self, Codec, Digest, Locator, Record};
use super::locator::Reader;
use super::tuning::{BackupTuning, Limits};
use super::{BackupCancellation, BackupOperationId, SnapshotError, at};
use crate::Storage;
use crate::encryption::{Encryption, FRAME_SIZE};
use crate::storage::{CreateOutcome, PackCache, TRANSFER_BUFFER, TRANSFER_RESERVATION};

const MAGIC: &[u8] = b"GIBPACK\x01";
const PACK_TARGET: u64 = 8 * 1024 * 1024;
const MAX_PLAIN_RECORD: u64 = (BackupTuning::MAX_CHUNK_TARGET * 2) as u64;
const REPAIR_SALT_SIZE: usize = 16;
// The writer keeps regular packs below the target. One large record can occupy its own pack.
pub(super) const MAX_PACK_LENGTH: u64 = {
    let single_record_pack =
        MAX_PLAIN_RECORD + (MAGIC.len() + FRAME_SIZE + REPAIR_SALT_SIZE) as u64;
    if PACK_TARGET > single_record_pack {
        PACK_TARGET
    } else {
        single_record_pack
    }
};
const SCRATCH: &str = "Backup scratch file";

/// Reserves room for both staging phases and the backend's request buffers.
#[derive(Clone, Copy)]
pub(super) struct MemoryStaging {
    raw: usize,
    pack: usize,
    pub(super) reservation: usize,
}

impl MemoryStaging {
    pub(super) fn for_budget(
        max_chunk: usize,
        frame: usize,
        budget: usize,
        minimum: usize,
    ) -> Option<Self> {
        let target = PACK_TARGET as usize;
        let raw = target + max_chunk + frame;
        let pack = target.max(max_chunk + frame + MAGIC.len() + REPAIR_SALT_SIZE);
        // Adjacent packs only split when their combined records exceed the target.
        // Include a partial pack from the previous window and two backend copies.
        let packs = 2 * raw.div_ceil(target) + 1;
        let reservation = raw + (packs + 2) * pack;
        (reservation + minimum <= budget).then_some(Self {
            raw,
            pack,
            reservation,
        })
    }
}

enum Scratch {
    Memory(Vec<u8>),
    File(tempfile::NamedTempFile),
}

pub(super) struct PackBuilder {
    limits: Limits,
    encryption: Option<Arc<Encryption>>,
    scratch: Scratch,
    length: u64,
    ranges: BTreeMap<Digest, RawRange>,
    peak_reserved_bytes: usize,
    seen: BTreeSet<Digest>,
}

pub(super) struct Window {
    scratch: WindowData,
    ranges: BTreeMap<Digest, RawRange>,
}

#[derive(Clone)]
enum WindowData {
    Memory(Arc<Vec<u8>>),
    File(Arc<Mutex<File>>),
}

impl WindowData {
    fn read_at(&self, offset: u64, raw: &mut [u8], frame: &mut [u8]) -> io::Result<()> {
        match self {
            Self::Memory(bytes) => {
                let start = usize::try_from(offset).map_err(io::Error::other)?;
                let end = start + raw.len();
                let mut bytes = bytes
                    .get(start..end + frame.len())
                    .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
                bytes.read_exact(raw)?;
                bytes.read_exact(frame)
            }
            Self::File(file) => {
                let mut file = file
                    .lock()
                    .map_err(|_| io::Error::other("backup scratch lock failed"))?;
                file.seek(SeekFrom::Start(offset))?;
                file.read_exact(raw)?;
                file.read_exact(frame)
            }
        }
    }
}

#[derive(Clone, Copy)]
struct RawRange {
    offset: u64,
    length: usize,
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
    pub(super) fn new(
        limits: Limits,
        encryption: Option<Arc<Encryption>>,
    ) -> Result<Self, SnapshotError> {
        let scratch = match limits.staging {
            Some(_) => Scratch::Memory(Vec::new()),
            None => Scratch::File(at(Path::new(SCRATCH), tempfile::NamedTempFile::new())?),
        };
        Ok(Self {
            limits,
            encryption,
            scratch,
            length: 0,
            ranges: BTreeMap::new(),
            peak_reserved_bytes: 0,
            seen: BTreeSet::new(),
        })
    }

    pub(super) fn scratch_path(&self) -> Option<&Path> {
        match &self.scratch {
            Scratch::Memory(_) => None,
            Scratch::File(file) => Some(file.path()),
        }
    }

    pub(super) fn work_bytes(&self) -> u64 {
        self.ranges.values().map(|range| range.length as u64).sum()
    }

    pub(super) fn stage_file(
        &mut self,
        path: &Path,
        mut source: impl Read + Seek,
        limit: u64,
        mut flush: impl FnMut(Window) -> Result<(), SnapshotError>,
    ) -> Result<StagedFile, SnapshotError> {
        let mut reader = BufReader::with_capacity(TRANSFER_BUFFER, &mut source);
        let mut chunk = Vec::with_capacity(self.limits.max_chunk);
        self.peak_reserved_bytes = self.peak_reserved_bytes.max(
            chunk.capacity() + TRANSFER_BUFFER + self.encryption.as_ref().map_or(0, |_| FRAME_SIZE),
        );
        let mut hash = Sha256::new();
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
            let mut consumed = 0;
            for &byte in bytes {
                consumed += 1;
                chunk.push(byte);
                rolling = rolling.wrapping_shl(1).wrapping_add(GEAR[byte as usize]);
                if chunk.len() == self.limits.max_chunk
                    || (chunk.len() >= self.limits.min_chunk
                        && rolling & self.limits.chunk_mask == 0)
                {
                    self.stage_chunk(&mut chunk, &mut chunks)?;
                    chunk.clear();
                    rolling = 0;
                    if self.length >= PACK_TARGET {
                        break;
                    }
                }
            }
            hash.update(&bytes[..consumed]);
            length += consumed as u64;
            reader.consume(consumed);
            if self.length >= PACK_TARGET {
                // Drop the source buffers before transforming or sending a window.
                // Rewind any prefetched bytes so chunk boundaries remain unchanged.
                at(
                    path,
                    reader
                        .stream_position()
                        .and_then(|position| reader.seek(SeekFrom::Start(position))),
                )?;
                drop(reader);
                drop(chunk);
                self.flush_window(&mut flush)?;
                reader = BufReader::with_capacity(TRANSFER_BUFFER, &mut source);
                chunk = Vec::with_capacity(self.limits.max_chunk);
            }
        }
        if !chunk.is_empty() {
            self.stage_chunk(&mut chunk, &mut chunks)?;
        }
        // Also flush when the final chunk of a file crossed the limit.
        if self.length >= PACK_TARGET {
            drop(reader);
            drop(chunk);
            self.flush_window(&mut flush)?;
        }
        Ok(StagedFile {
            content: Digest::from_sha256(hash),
            length,
            chunks,
        })
    }

    fn stage_chunk(
        &mut self,
        bytes: &mut [u8],
        chunks: &mut Vec<Digest>,
    ) -> Result<(), SnapshotError> {
        let digest = Digest::of(bytes);
        chunks.push(digest);
        if self.seen.contains(&digest) {
            return Ok(());
        }
        let frame = self
            .encryption
            .as_ref()
            .map(|key| key.seal(&record_aad(digest, bytes.len(), Codec::Raw, true), bytes))
            .transpose()
            .map_err(|error| SnapshotError::io(SCRATCH, error))?;
        let tag = frame.as_ref().map_or(&[][..], |frame| &frame[..]);
        match &mut self.scratch {
            Scratch::Memory(scratch) => {
                if scratch.capacity() == 0 {
                    *scratch = Vec::with_capacity(self.limits.staging.expect("memory staging").raw);
                }
                scratch.extend_from_slice(bytes);
                scratch.extend_from_slice(tag);
            }
            Scratch::File(scratch) => {
                let scratch_path = scratch.path().to_owned();
                at(
                    &scratch_path,
                    scratch
                        .write_all(bytes)
                        .and_then(|()| scratch.write_all(tag)),
                )?;
            }
        }
        self.ranges.insert(
            digest,
            RawRange {
                offset: self.length,
                length: bytes.len(),
            },
        );
        self.seen.insert(digest);
        self.length += (bytes.len() + frame.map_or(0, |frame| frame.len())) as u64;
        Ok(())
    }

    fn flush_window(
        &mut self,
        flush: &mut impl FnMut(Window) -> Result<(), SnapshotError>,
    ) -> Result<(), SnapshotError> {
        flush(self.take_window()?)?;
        self.reset_scratch()
    }

    fn take_window(&mut self) -> Result<Window, SnapshotError> {
        Ok(Window {
            scratch: match &mut self.scratch {
                Scratch::Memory(bytes) => WindowData::Memory(Arc::new(std::mem::take(bytes))),
                Scratch::File(file) => WindowData::File(Arc::new(Mutex::new(at(
                    file.path(),
                    file.as_file().try_clone(),
                )?))),
            },
            ranges: std::mem::take(&mut self.ranges),
        })
    }

    fn reset_scratch(&mut self) -> Result<(), SnapshotError> {
        match &mut self.scratch {
            Scratch::Memory(_) => {}
            Scratch::File(file) => {
                at(file.path(), file.as_file().set_len(0))?;
                let path = file.path().to_owned();
                at(&path, file.seek(SeekFrom::Start(0)))?;
            }
        }
        self.length = 0;
        Ok(())
    }

    pub(super) async fn seal(
        &mut self,
        writer: &mut PackWriter<'_, '_>,
        report: impl FnMut(u64, u64),
    ) -> Result<(), SnapshotError> {
        writer.stats.peak_reserved_bytes = writer
            .stats
            .peak_reserved_bytes
            .max(self.peak_reserved_bytes);
        writer.store(self.take_window()?, true, report).await?;
        self.reset_scratch()
    }
}

pub(super) struct PackWriter<'a, 'work> {
    storage: &'a Storage,
    index: Reader<'a>,
    limits: Limits,
    current: Option<OpenPack>,
    pub(super) entries: Locator,
    pub(super) stats: TransferStats,
    work: &'work mut super::pending::Work<'a>,
    cancellation: &'a BackupCancellation,
    operation_id: BackupOperationId,
    salt: Option<[u8; REPAIR_SALT_SIZE]>,
    staged_window: bool,
}

impl<'a, 'work> PackWriter<'a, 'work> {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn new(
        storage: &'a Storage,
        locator: Option<Digest>,
        entries: Locator,
        repair: bool,
        limits: Limits,
        cancellation: &'a BackupCancellation,
        operation_id: BackupOperationId,
        work: &'work mut super::pending::Work<'a>,
    ) -> Result<Self, SnapshotError> {
        let index = Reader::open(storage, locator).await?;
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
            entries,
            stats: TransferStats::default(),
            work,
            cancellation,
            operation_id,
            salt: repair.then_some(salt),
            staged_window: false,
        })
    }

    pub(super) async fn store(
        &mut self,
        window: Window,
        final_window: bool,
        report_work: impl FnMut(u64, u64),
    ) -> Result<(), SnapshotError> {
        self.cancellation.check(Some(self.operation_id))?;
        if window.ranges.is_empty() && self.current.is_none() {
            return Ok(());
        }
        self.staged_window |= !window.ranges.is_empty();
        let mut output = Assembler {
            storage: self.storage,
            scratch: window.scratch,
            limits: self.limits,
            current: self.current.take(),
            entries: &mut self.entries,
            stats: &mut self.stats,
            report_upload: report_work,
            work: self.work,
            cancellation: self.cancellation,
            operation_id: self.operation_id,
            salt: self.salt,
        };
        let mut jobs = Vec::with_capacity(self.limits.workers);
        for (digest, range) in window.ranges {
            if output.entries.contains_key(&digest) {
                output.report_completed(range.length as u64);
                continue;
            }
            if let Some(record) = self.index.get(digest).await? {
                if !valid_reference(self.storage, &record) {
                    return Err(SnapshotError::Integrity(format!(
                        "invalid pack range for chunk {digest}"
                    )));
                }
                output.report_completed(range.length as u64);
                continue;
            }
            jobs.push((digest, range));
            if jobs.len() == self.limits.workers {
                output.transform(&mut jobs).await?;
            }
        }
        output.transform(&mut jobs).await?;
        if final_window && let Some(pack) = output.current.take() {
            output.upload(pack).await?;
        }
        self.current = output.current.take();
        Ok(())
    }

    pub(super) fn pending_bytes(&self) -> u64 {
        self.current.as_ref().map_or(0, |pack| pack.raw_bytes)
    }

    pub(super) fn finish(mut self) -> (Locator, TransferStats, Reader<'a>) {
        if self.staged_window
            && let Some(staging) = self.limits.staging
        {
            self.stats.peak_reserved_bytes += staging.reservation;
        }
        (self.entries, self.stats, self.index)
    }
}

struct Assembler<'a, 'work, 'storage, F> {
    storage: &'a Storage,
    scratch: WindowData,
    limits: Limits,
    current: Option<OpenPack>,
    entries: &'work mut Locator,
    stats: &'work mut TransferStats,
    report_upload: F,
    work: &'work mut super::pending::Work<'storage>,
    cancellation: &'a BackupCancellation,
    operation_id: BackupOperationId,
    salt: Option<[u8; REPAIR_SALT_SIZE]>,
}

impl<F: FnMut(u64, u64)> Assembler<'_, '_, '_, F> {
    fn report_completed(&mut self, bytes: u64) {
        (self.report_upload)(bytes, self.stats.data_pack_bytes_uploaded);
    }

    async fn transform(&mut self, jobs: &mut Vec<(Digest, RawRange)>) -> Result<(), SnapshotError> {
        self.cancellation.check(Some(self.operation_id))?;
        self.stats.peak_reserved_bytes = self
            .stats
            .peak_reserved_bytes
            .max(jobs.len() * self.limits.transform);
        self.stats.peak_processing_workers = self.stats.peak_processing_workers.max(jobs.len());

        let handles: Vec<_> = jobs
            .drain(..)
            .map(|(digest, range)| {
                let scratch = self.scratch.clone();
                let encoder = self.limits.encoder;
                let encryption = self.storage.encryption.clone();
                tokio::task::spawn_blocking(move || -> io::Result<_> {
                    let mut raw = vec![0; range.length];
                    if let Some(key) = &encryption {
                        let mut frame = [0; FRAME_SIZE];
                        scratch.read_at(range.offset, &mut raw, &mut frame)?;
                        key.open(
                            &record_aad(digest, range.length, Codec::Raw, true),
                            &mut raw,
                            &frame,
                        )?;
                    } else {
                        scratch.read_at(range.offset, &mut raw, &mut [])?;
                    }
                    let (codec, mut bytes) = match encoder {
                        Some(encoder) => encoder.encode(raw)?,
                        None => (Codec::Raw, raw),
                    };
                    let frame = encryption
                        .map(|key| {
                            key.seal(&record_aad(digest, range.length, codec, false), &mut bytes)
                        })
                        .transpose()?;
                    Ok((digest, range.length, codec, bytes, frame))
                })
            })
            .collect();

        let mut ready = Vec::new();
        for handle in handles {
            let (digest, raw_length, codec, bytes, frame) = at(
                Path::new(SCRATCH),
                at(Path::new(SCRATCH), handle.await.map_err(io::Error::other))?,
            )?;
            let stored_length = bytes.len() + frame.as_ref().map_or(0, |frame| frame.len());
            if self
                .current
                .as_ref()
                .is_some_and(|pack| pack.length + stored_length as u64 > PACK_TARGET)
            {
                ready.extend(self.current.take());
            }
            if self.current.is_none() {
                self.current = Some(OpenPack::new(self.salt.as_ref(), self.limits.staging)?);
            }
            self.current.as_mut().expect("pack is available").add(
                digest,
                raw_length,
                codec,
                &bytes,
                frame.as_ref(),
            )?;
        }
        // Release all transformation buffers before reserving transfer
        // buffers. Slow uploads produce no new source or transform work.
        for pack in ready {
            self.upload(pack).await?;
        }
        Ok(())
    }

    async fn upload(&mut self, pack: OpenPack) -> Result<(), SnapshotError> {
        self.stats.peak_reserved_bytes = self.stats.peak_reserved_bytes.max(TRANSFER_RESERVATION);
        let digest = Digest::from_sha256(pack.hash);
        let key = format::object_key(format::PACK, digest);
        let backend = &self.storage.backend;
        let outcome = match &pack.data {
            PackData::Memory(bytes) => backend.create_if_absent(&key, bytes).await,
            PackData::File(file) => {
                backend
                    .create_file_if_absent(&key, file, pack.length, &digest.to_string())
                    .await
            }
        }
        .map_err(|error| format::storage_error(self.storage, &key, error))?;
        match outcome {
            CreateOutcome::Created => {
                self.stats.uploaded_bytes += pack.length;
                self.stats.data_pack_bytes_uploaded += pack.length;
            }
            CreateOutcome::AlreadyExists => {
                format::verify_file(self.storage, &key, digest, pack.length).await?;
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
        self.cancellation.check(Some(self.operation_id))
    }
}

enum PackData {
    Memory(Vec<u8>),
    File(File),
}

impl PackData {
    fn append(&mut self, bytes: &[u8]) -> Result<(), SnapshotError> {
        match self {
            Self::Memory(pack) => {
                pack.extend_from_slice(bytes);
                Ok(())
            }
            Self::File(file) => at(Path::new(SCRATCH), file.write_all(bytes)),
        }
    }
}

struct OpenPack {
    data: PackData,
    hash: Sha256,
    length: u64,
    raw_bytes: u64,
    ranges: Vec<(Digest, u64, u64, Codec, Option<usize>)>,
}

impl OpenPack {
    fn new(
        salt: Option<&[u8; REPAIR_SALT_SIZE]>,
        staging: Option<MemoryStaging>,
    ) -> Result<Self, SnapshotError> {
        let mut data = match staging {
            Some(staging) => PackData::Memory(Vec::with_capacity(staging.pack)),
            None => PackData::File(at(Path::new(SCRATCH), tempfile::tempfile())?),
        };
        data.append(MAGIC)?;
        let mut hash = Sha256::new();
        hash.update(MAGIC);
        let mut length = MAGIC.len() as u64;
        if let Some(salt) = salt {
            // A repaired staged pack must have a new immutable object key
            // even if it contains exactly the same sequence of records.
            data.append(salt)?;
            hash.update(salt);
            length += salt.len() as u64;
        }
        Ok(Self {
            data,
            hash,
            length,
            raw_bytes: 0,
            ranges: Vec::new(),
        })
    }

    fn add(
        &mut self,
        digest: Digest,
        raw_length: usize,
        codec: Codec,
        bytes: &[u8],
        frame: Option<&[u8; FRAME_SIZE]>,
    ) -> Result<(), SnapshotError> {
        self.data.append(bytes)?;
        self.hash.update(bytes);
        let mut stored_length = bytes.len() as u64;
        if let Some(frame) = frame {
            self.data.append(frame)?;
            self.hash.update(frame);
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
        Ok(())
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

fn record_aad(digest: Digest, length: usize, codec: Codec, scratch: bool) -> [u8; 55] {
    let mut aad = [0; 55];
    aad[..13].copy_from_slice(b"gib.v1/chunk\0");
    aad[13] = u8::from(scratch);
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
        let aad = record_aad(digest, expected, record.codec, false);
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
