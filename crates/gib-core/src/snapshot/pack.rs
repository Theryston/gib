use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use sha2::{Digest as _, Sha256};

use super::format::{self, Codec, Digest, Locator, Record};
use super::locator::{self, Reader};
use super::tuning::{BackupTuning, Limits};
use super::{BackupCancellation, BackupOperationId, SnapshotError, at};
use crate::Storage;
use crate::storage::{CreateOutcome, PackCache, TRANSFER_BUFFER, TRANSFER_RESERVATION};

const MAGIC: &[u8] = b"GIBPACK\x01";
const PACK_TARGET: u64 = 8 * 1024 * 1024;
const MAX_RECORD_LENGTH: u64 = (BackupTuning::MAX_CHUNK_TARGET * 2) as u64;
// The writer keeps regular packs below the target. One large record can occupy its own pack.
pub(super) const MAX_PACK_LENGTH: u64 = {
    let single_record_pack = MAX_RECORD_LENGTH + MAGIC.len() as u64;
    if PACK_TARGET > single_record_pack {
        PACK_TARGET
    } else {
        single_record_pack
    }
};
const SCRATCH: &str = "Backup scratch file";

pub(super) struct PackBuilder {
    limits: Limits,
    scratch: tempfile::NamedTempFile,
    length: u64,
    ranges: BTreeMap<Digest, RawRange>,
    peak_reserved_bytes: usize,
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
    start: u64,
    ranges: BTreeMap<Digest, RawRange>,
}

#[derive(Default)]
pub(super) struct TransferStats {
    pub uploaded_bytes: u64,
    pub data_pack_bytes_uploaded: u64,
    pub peak_reserved_bytes: usize,
    pub peak_processing_workers: usize,
}

impl PackBuilder {
    pub(super) fn new(limits: Limits) -> Result<Self, SnapshotError> {
        let scratch = at(Path::new(SCRATCH), tempfile::NamedTempFile::new())?;
        Ok(Self {
            limits,
            scratch,
            length: 0,
            ranges: BTreeMap::new(),
            peak_reserved_bytes: 0,
        })
    }

    pub(super) fn scratch_path(&self) -> &Path {
        self.scratch.path()
    }

    pub(super) fn stage_file(
        &mut self,
        path: &Path,
        source: impl Read,
        limit: u64,
    ) -> Result<StagedFile, SnapshotError> {
        let start = self.length;
        let result = self.read_file(path, source, limit);
        if result.is_err() {
            self.rewind(start)?;
        }
        result
    }

    fn read_file(
        &mut self,
        path: &Path,
        source: impl Read,
        limit: u64,
    ) -> Result<StagedFile, SnapshotError> {
        // Only one scan buffer and one chunk coexist while reading a file.
        // The scanner excludes our exact scratch path.
        let mut reader = BufReader::with_capacity(TRANSFER_BUFFER, source.take(limit));
        let mut chunk = Vec::with_capacity(self.limits.max_chunk);
        self.peak_reserved_bytes = self
            .peak_reserved_bytes
            .max(chunk.capacity() + TRANSFER_BUFFER);
        let mut hash = Sha256::new();
        let mut rolling = 0u64;
        let mut length = 0u64;
        let start = self.length;
        let mut chunks = Vec::new();
        let mut ranges = BTreeMap::new();
        loop {
            let bytes = at(path, reader.fill_buf())?;
            if bytes.is_empty() {
                break;
            }
            hash.update(bytes);
            for &byte in bytes {
                chunk.push(byte);
                rolling = rolling.wrapping_shl(1).wrapping_add(GEAR[byte as usize]);
                if chunk.len() == self.limits.max_chunk
                    || (chunk.len() >= self.limits.min_chunk
                        && rolling & self.limits.chunk_mask == 0)
                {
                    self.stage_chunk(&chunk, &mut chunks, &mut ranges)?;
                    chunk.clear();
                    rolling = 0;
                }
            }
            let read = bytes.len();
            length += read as u64;
            reader.consume(read);
        }
        if !chunk.is_empty() {
            self.stage_chunk(&chunk, &mut chunks, &mut ranges)?;
        }
        Ok(StagedFile {
            content: Digest::from_sha256(hash),
            length,
            chunks,
            start,
            ranges,
        })
    }

    fn stage_chunk(
        &mut self,
        bytes: &[u8],
        chunks: &mut Vec<Digest>,
        ranges: &mut BTreeMap<Digest, RawRange>,
    ) -> Result<(), SnapshotError> {
        let digest = Digest::of(bytes);
        chunks.push(digest);
        if self.ranges.contains_key(&digest) || ranges.contains_key(&digest) {
            return Ok(());
        }
        at(Path::new(SCRATCH), self.scratch.write_all(bytes))?;
        ranges.insert(
            digest,
            RawRange {
                offset: self.length,
                length: bytes.len(),
            },
        );
        self.length += bytes.len() as u64;
        Ok(())
    }

    pub(super) fn accept(&mut self, staged: StagedFile) -> (Digest, u64, Vec<Digest>) {
        self.ranges.extend(staged.ranges);
        (staged.content, staged.length, staged.chunks)
    }

    pub(super) fn discard(&mut self, staged: StagedFile) -> Result<(), SnapshotError> {
        self.rewind(staged.start)
    }

    fn rewind(&mut self, start: u64) -> Result<(), SnapshotError> {
        at(Path::new(SCRATCH), self.scratch.as_file().set_len(start))?;
        at(
            Path::new(SCRATCH),
            self.scratch.seek(SeekFrom::Start(start)),
        )?;
        self.length = start;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn seal(
        self,
        storage: &Storage,
        index: &Reader<'_>,
        staged: &Locator,
        repair: bool,
        cancellation: &BackupCancellation,
        operation_id: BackupOperationId,
        work: &mut super::pending::Work<'_>,
        report_upload: impl FnMut(u64),
    ) -> Result<(Locator, TransferStats), SnapshotError> {
        cancellation.check(Some(operation_id))?;
        let mut salt = [0; 16];
        if repair {
            getrandom::fill(&mut salt)
                .map_err(|error| SnapshotError::io(storage.location(), error.into()))?;
        }
        let stats = TransferStats {
            peak_reserved_bytes: self.peak_reserved_bytes,
            ..TransferStats::default()
        };
        if self.ranges.is_empty() {
            return Ok((Locator::new(), stats));
        }
        let scratch = self.scratch.into_file();
        let mut output = Assembler {
            storage,
            scratch: Arc::new(Mutex::new(scratch)),
            limits: self.limits,
            current: None,
            entries: Locator::new(),
            stats,
            report_upload,
            work,
            cancellation,
            operation_id,
            salt: repair.then_some(salt),
        };
        let mut candidates = self.ranges.into_iter().peekable();
        let mut jobs = Vec::with_capacity(self.limits.workers);
        while let Some(&(digest, _)) = candidates.peek() {
            output.cancellation.check(Some(operation_id))?;
            let group = locator::partition(digest);
            let existing = index.load(group).await?;
            while let Some((digest, range)) =
                candidates.next_if(|(digest, _)| locator::partition(*digest) == group)
            {
                if staged.contains_key(&digest) {
                    continue;
                }
                if let Some(record) = existing.get(&digest) {
                    if !valid_reference(record) {
                        return Err(SnapshotError::Integrity(format!(
                            "invalid pack range for chunk {digest}"
                        )));
                    }
                    continue;
                }
                jobs.push((digest, range));
                if jobs.len() == output.limits.workers {
                    output.transform(&mut jobs).await?;
                }
            }
        }
        output.transform(&mut jobs).await?;
        if let Some(pack) = output.current.take() {
            output.upload(pack).await?;
        }
        Ok((output.entries, output.stats))
    }
}

struct Assembler<'a, 'work, 'storage, F> {
    storage: &'a Storage,
    scratch: Arc<Mutex<File>>,
    limits: Limits,
    current: Option<OpenPack>,
    entries: Locator,
    stats: TransferStats,
    report_upload: F,
    work: &'work mut super::pending::Work<'storage>,
    cancellation: &'a BackupCancellation,
    operation_id: BackupOperationId,
    salt: Option<[u8; 16]>,
}

impl<F: FnMut(u64)> Assembler<'_, '_, '_, F> {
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
                let scratch = Arc::clone(&self.scratch);
                let encoder = self.limits.encoder;
                tokio::task::spawn_blocking(move || -> io::Result<_> {
                    let mut raw = vec![0; range.length];
                    {
                        let mut file = scratch
                            .lock()
                            .map_err(|_| io::Error::other("backup scratch lock failed"))?;
                        file.seek(SeekFrom::Start(range.offset))?;
                        file.read_exact(&mut raw)?;
                    }
                    let (codec, bytes) = match encoder {
                        Some(encoder) => encoder.encode(raw)?,
                        None => (Codec::Raw, raw),
                    };
                    Ok((digest, range.length, codec, bytes))
                })
            })
            .collect();

        let mut ready = Vec::new();
        for handle in handles {
            let (digest, raw_length, codec, bytes) = at(
                Path::new(SCRATCH),
                at(Path::new(SCRATCH), handle.await.map_err(io::Error::other))?,
            )?;
            if self
                .current
                .as_ref()
                .is_some_and(|pack| pack.length + bytes.len() as u64 > PACK_TARGET)
            {
                ready.extend(self.current.take());
            }
            if self.current.is_none() {
                self.current = Some(OpenPack::new(self.salt.as_ref())?);
            }
            self.current
                .as_mut()
                .expect("pack is available")
                .add(digest, raw_length, codec, &bytes)?;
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
        let outcome = self
            .storage
            .backend
            .create_file_if_absent(&key, &pack.file, pack.length, &digest.to_string())
            .await
            .map_err(|error| format::storage_error(self.storage, &key, error))?;
        match outcome {
            CreateOutcome::Created => {
                self.stats.uploaded_bytes += pack.length;
                self.stats.data_pack_bytes_uploaded += pack.length;
                (self.report_upload)(self.stats.data_pack_bytes_uploaded);
            }
            CreateOutcome::AlreadyExists => {
                format::verify_file(self.storage, &key, digest, pack.length).await?;
            }
        }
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

struct OpenPack {
    file: File,
    hash: Sha256,
    length: u64,
    ranges: Vec<(Digest, u64, u64, Codec, Option<usize>)>,
}

impl OpenPack {
    fn new(salt: Option<&[u8; 16]>) -> Result<Self, SnapshotError> {
        let mut file = at(Path::new(SCRATCH), tempfile::tempfile())?;
        at(Path::new(SCRATCH), file.write_all(MAGIC))?;
        let mut hash = Sha256::new();
        hash.update(MAGIC);
        let mut length = MAGIC.len() as u64;
        if let Some(salt) = salt {
            // A repaired staged pack must have a new immutable object key
            // even if it contains exactly the same sequence of records.
            at(Path::new(SCRATCH), file.write_all(salt))?;
            hash.update(salt);
            length += salt.len() as u64;
        }
        Ok(Self {
            file,
            hash,
            length,
            ranges: Vec::new(),
        })
    }

    fn add(
        &mut self,
        digest: Digest,
        raw_length: usize,
        codec: Codec,
        bytes: &[u8],
    ) -> Result<(), SnapshotError> {
        at(Path::new(SCRATCH), self.file.write_all(bytes))?;
        self.hash.update(bytes);
        let decoded_length = match codec {
            Codec::Raw => None,
            Codec::Zstandard => Some(raw_length),
        };
        self.ranges.push((
            digest,
            self.length,
            bytes.len() as u64,
            codec,
            decoded_length,
        ));
        self.length += bytes.len() as u64;
        Ok(())
    }
}

pub(super) fn valid_reference(record: &Record) -> bool {
    record.offset >= MAGIC.len() as u64
        && record.length > 0
        && record.length <= MAX_RECORD_LENGTH
        && record
            .offset
            .checked_add(record.length)
            .is_some_and(|end| end <= MAX_PACK_LENGTH)
        && match record.codec {
            Codec::Raw => record.decoded_length.is_none(),
            Codec::Zstandard => record.decoded_length.is_some_and(|length| {
                length <= BackupTuning::MAX_CHUNK_TARGET * 2 && length as u64 > record.length
            }),
        }
}

pub(super) async fn read_record(
    storage: &Storage,
    record: Record,
    digest: Digest,
    cache: &mut PackCache,
) -> Result<Vec<u8>, SnapshotError> {
    if !valid_reference(&record) {
        return Err(SnapshotError::Integrity(format!(
            "invalid pack range for chunk {digest}"
        )));
    }
    let key = format::object_key(format::PACK, record.pack);
    let length = record.length as usize;
    let bytes = storage
        .backend
        .read_pack_range(&key, record.pack.as_bytes(), record.offset, length, cache)
        .await
        .map_err(|error| format::storage_error(storage, &key, error))?;
    if bytes.len() != length {
        return Err(SnapshotError::Integrity(format!(
            "truncated chunk {digest} in {key}"
        )));
    }
    let expected = record.decoded_length.unwrap_or(length);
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
