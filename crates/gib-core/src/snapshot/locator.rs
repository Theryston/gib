use std::collections::{BTreeMap, BTreeSet};

use futures_util::{StreamExt, TryStreamExt, stream};
use serde::{Deserialize, Serialize};

use super::SnapshotError;
use super::format::{self, Digest, Locator, Record};
use crate::Storage;

// A record has fixed-width digests and bounded numeric fields. This keeps the
// single leaf below 300 KiB even at maximum encoded record size.
pub(super) const INLINE_RECORDS: usize = 1024;

type Partitions = BTreeMap<String, Digest>;

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Index {
    Partitioned { partitions: Partitions },
    // The first vertical slice used a single locator object.
    Flat(Locator),
}

pub(super) fn partition(chunk: Digest) -> u8 {
    chunk.as_bytes()[0]
}

pub(super) struct Reader<'a> {
    storage: &'a Storage,
    root: Option<Digest>,
    index: Option<Index>,
    loaded: BTreeMap<Digest, Locator>,
}

impl<'a> Reader<'a> {
    pub(super) fn deferred(storage: &'a Storage, root: Option<Digest>) -> Self {
        Self {
            storage,
            root,
            index: None,
            loaded: BTreeMap::new(),
        }
    }

    pub(super) async fn open(
        storage: &'a Storage,
        root: Option<Digest>,
    ) -> Result<Self, SnapshotError> {
        let mut reader = Self::deferred(storage, root);
        reader.ensure_loaded().await?;
        Ok(reader)
    }

    async fn ensure_loaded(&mut self) -> Result<(), SnapshotError> {
        if self.index.is_none() {
            self.index = Some(match self.root {
                Some(root) => format::load_object(self.storage, format::LOCATOR, root).await?,
                None => Index::Flat(Locator::new()),
            });
        }
        Ok(())
    }

    /// A source window can span several independent remote index pages.
    pub(super) async fn prefetch(
        &mut self,
        chunks: impl Iterator<Item = Digest>,
    ) -> Result<(), SnapshotError> {
        let groups: BTreeSet<_> = chunks.map(partition).collect();
        if groups.is_empty() {
            return Ok(());
        }
        self.ensure_loaded().await?;
        let Some(Index::Partitioned { partitions }) = &self.index else {
            return Ok(());
        };
        let pages = groups
            .into_iter()
            .filter_map(|group| partitions.get(&format!("{group:02x}")).copied())
            .filter(|id| !self.loaded.contains_key(id))
            .collect::<BTreeSet<_>>();
        let storage = self.storage;
        let mut reads = stream::iter(pages)
            .map(|id| async move {
                let entries = format::load_object(storage, format::LOCATOR_PARTITION, id).await?;
                Ok::<_, SnapshotError>((id, entries))
            })
            .buffer_unordered(4);
        while let Some((id, entries)) = reads.try_next().await? {
            self.loaded.insert(id, entries);
        }
        Ok(())
    }

    pub(super) async fn get(&mut self, chunk: Digest) -> Result<Option<Record>, SnapshotError> {
        self.ensure_loaded().await?;
        if let Some(Index::Flat(entries)) = &self.index {
            return Ok(entries.get(&chunk).copied());
        }
        let Some(Index::Partitioned { partitions }) = &self.index else {
            unreachable!()
        };
        let Some(&id) = partitions.get(&format!("{:02x}", partition(chunk))) else {
            return Ok(None);
        };
        if let std::collections::btree_map::Entry::Vacant(slot) = self.loaded.entry(id) {
            let entries = format::load_object(self.storage, format::LOCATOR_PARTITION, id).await?;
            slot.insert(entries);
        }
        Ok(self.loaded[&id].get(&chunk).copied())
    }

    pub(super) async fn extend(
        mut self,
        mut additions: Locator,
        uploaded: &mut u64,
    ) -> Result<Digest, SnapshotError> {
        if additions.is_empty()
            && let Some(root) = self.root
        {
            return Ok(root);
        }
        self.ensure_loaded().await?;
        self.prefetch(additions.keys().copied()).await?;
        let mut partitions = match self.index.take().expect("locator is loaded") {
            Index::Partitioned { partitions } => partitions,
            Index::Flat(entries) => {
                additions.extend(entries);
                if additions.len() <= INLINE_RECORDS {
                    return format::write_object(
                        self.storage,
                        format::LOCATOR,
                        &Index::Flat(additions),
                        uploaded,
                    )
                    .await;
                }
                Partitions::new()
            }
        };
        // Sixteen neighboring byte prefixes can share one small physical page.
        // Older readers already resolve each byte through this same directory.
        let mut bands = BTreeMap::<u8, Locator>::new();
        for (chunk, record) in additions {
            bands
                .entry(partition(chunk) & 0xf0)
                .or_default()
                .insert(chunk, record);
        }
        let mut pages = Vec::new();
        for (start, mut additions) in bands {
            let end = start | 15;
            let existing = |byte| partitions.get(&format!("{byte:02x}")).copied();
            let first = existing(start);
            let shared = (start..=end).all(|byte| existing(byte) == first);
            if shared {
                if let Some(id) = first {
                    additions.extend(
                        self.loaded[&id]
                            .iter()
                            .filter(|(chunk, _)| partition(**chunk) & 0xf0 == start)
                            .map(|(&chunk, &record)| (chunk, record)),
                    );
                }
                if additions.len() <= INLINE_RECORDS {
                    pages.push((start..=end, additions));
                    continue;
                }
                // Drop old routing for empty buckets when splitting a shared leaf.
                for byte in start..=end {
                    partitions.remove(&format!("{byte:02x}"));
                }
            }
            let mut by_byte = BTreeMap::<u8, Locator>::new();
            for (chunk, record) in additions {
                by_byte
                    .entry(partition(chunk))
                    .or_default()
                    .insert(chunk, record);
            }
            for (byte, mut entries) in by_byte {
                if !shared && let Some(id) = partitions.get(&format!("{byte:02x}")) {
                    entries.extend(
                        self.loaded[id]
                            .iter()
                            .filter(|(chunk, _)| partition(**chunk) == byte)
                            .map(|(&chunk, &record)| (chunk, record)),
                    );
                }
                pages.push((byte..=byte, entries));
            }
        }
        format::write_objects(
            self.storage,
            format::LOCATOR_PARTITION,
            pages
                .into_iter()
                .map(|(range, entries)| (range, std::future::ready(Ok(entries)))),
            uploaded,
            |range, digest| {
                for byte in range {
                    partitions.insert(format!("{byte:02x}"), digest);
                }
            },
        )
        .await?;
        format::write_object(
            self.storage,
            format::LOCATOR,
            &Index::Partitioned { partitions },
            uploaded,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::format::Codec;

    #[tokio::test]
    async fn compact_leaf_splits_preserve_old_and_new_lookups() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::local(dir.path()).unwrap();
        let mut keys = Vec::new();
        let mut leaf_keys = 0;
        for n in 0u32.. {
            let chunk = Digest::of(&n.to_le_bytes());
            if keys.len() < INLINE_RECORDS + 1 || partition(chunk) < 16 {
                keys.push(chunk);
                if partition(chunk) < 16 {
                    leaf_keys += 1;
                }
            }
            if leaf_keys > INLINE_RECORDS {
                break;
            }
        }
        let records = |keys: &[Digest]| -> Locator {
            keys.iter()
                .map(|&chunk| {
                    (
                        chunk,
                        Record {
                            pack: chunk,
                            offset: 8,
                            length: 1,
                            codec: Codec::Raw,
                            decoded_length: None,
                        },
                    )
                })
                .collect()
        };
        let mut bytes = 0;
        let mut index = Reader::deferred(&storage, None);
        let root = index
            .extend(records(&keys[..INLINE_RECORDS]), &mut bytes)
            .await
            .unwrap();
        index = Reader::open(&storage, Some(root)).await.unwrap();
        let promoted = index
            .extend(records(&keys[INLINE_RECORDS..=INLINE_RECORDS]), &mut bytes)
            .await
            .unwrap();
        let Index::Partitioned { partitions } =
            format::load_object(&storage, format::LOCATOR, promoted)
                .await
                .unwrap()
        else {
            panic!("expected partitioned root")
        };
        assert_eq!(partitions.values().collect::<BTreeSet<_>>().len(), 16);
        let split = Reader::open(&storage, Some(promoted))
            .await
            .unwrap()
            .extend(records(&keys[INLINE_RECORDS + 1..]), &mut bytes)
            .await
            .unwrap();
        let mut newest = Reader::open(&storage, Some(split)).await.unwrap();
        newest.prefetch(keys.iter().copied()).await.unwrap();
        for &chunk in &keys {
            assert_eq!(newest.get(chunk).await.unwrap().unwrap().pack, chunk);
        }
        for (root, size) in [(root, INLINE_RECORDS), (promoted, INLINE_RECORDS + 1)] {
            let mut previous = Reader::open(&storage, Some(root)).await.unwrap();
            assert!(previous.get(keys[size]).await.unwrap().is_none());
            assert!(previous.get(keys[size - 1]).await.unwrap().is_some());
        }
    }
}
