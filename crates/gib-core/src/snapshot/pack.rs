use std::collections::BTreeMap;

use super::SnapshotError;
use super::format::{self, Codec, Digest, Locator, Record};
use crate::Storage;

const MAGIC: &[u8] = b"GIBPACK\x01";

pub(super) struct PackBuilder {
    bytes: Vec<u8>,
    ranges: BTreeMap<Digest, (u64, u64)>,
}

impl PackBuilder {
    pub(super) fn new() -> Self {
        Self {
            bytes: MAGIC.to_vec(),
            ranges: BTreeMap::new(),
        }
    }

    pub(super) fn add(&mut self, content: Digest, bytes: &[u8]) {
        self.ranges.entry(content).or_insert_with(|| {
            let range = (self.bytes.len() as u64, bytes.len() as u64);
            self.bytes.extend_from_slice(bytes);
            range
        });
    }

    pub(super) async fn seal(self, storage: &Storage) -> Result<Locator, SnapshotError> {
        if self.ranges.is_empty() {
            return Ok(Locator::new());
        }
        let pack = format::put_bytes(storage, format::PACK, &self.bytes).await?;
        Ok(self
            .ranges
            .into_iter()
            .map(|(digest, (offset, length))| {
                (
                    digest,
                    Record {
                        pack,
                        offset,
                        length,
                        codec: Codec::Raw,
                    },
                )
            })
            .collect())
    }
}

pub(super) async fn read_record(
    storage: &Storage,
    locator: &Locator,
    digest: Digest,
) -> Result<Vec<u8>, SnapshotError> {
    let record = locator
        .get(&digest)
        .ok_or_else(|| SnapshotError::Integrity(format!("no pack location for chunk {digest}")))?;
    let length = usize::try_from(record.length).map_err(|_| {
        SnapshotError::Integrity(format!("chunk {digest} exceeds the supported record size"))
    })?;
    if !valid_reference(record) {
        return Err(SnapshotError::Integrity(format!(
            "invalid pack range for chunk {digest}"
        )));
    }
    let key = format::object_key(format::PACK, record.pack);
    let bytes = storage
        .backend
        .read_range(&key, record.offset, length)
        .await
        .map_err(|error| format::storage_error(storage, &key, error))?;
    let decoded = match record.codec {
        Codec::Raw => bytes,
    };
    if decoded.len() != length || Digest::of(&decoded) != digest {
        return Err(SnapshotError::Integrity(format!(
            "checksum mismatch for chunk {digest} in {key}"
        )));
    }
    Ok(decoded)
}

pub(super) fn valid_reference(record: &Record) -> bool {
    record.offset >= MAGIC.len() as u64
        && record.length > 0
        && usize::try_from(record.length).is_ok()
        && record.offset.checked_add(record.length).is_some()
}
