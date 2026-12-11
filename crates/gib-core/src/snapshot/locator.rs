use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::SnapshotError;
use super::format::{self, Digest, Locator, Record};
use crate::Storage;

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
    index: Index,
    loaded: BTreeMap<u8, Locator>,
}

impl<'a> Reader<'a> {
    pub(super) async fn open(
        storage: &'a Storage,
        root: Option<Digest>,
    ) -> Result<Self, SnapshotError> {
        let index = match root {
            Some(root) => format::load_object(storage, format::LOCATOR, root).await?,
            None => Index::Partitioned {
                partitions: Partitions::new(),
            },
        };
        Ok(Self {
            storage,
            root,
            index,
            loaded: BTreeMap::new(),
        })
    }

    pub(super) async fn get(&mut self, chunk: Digest) -> Result<Option<Record>, SnapshotError> {
        if let Index::Flat(entries) = &self.index {
            return Ok(entries.get(&chunk).copied());
        }
        let group = partition(chunk);
        if !self.loaded.contains_key(&group) {
            let entries = self.load(group).await?;
            self.loaded.insert(group, entries);
        }
        Ok(self.loaded[&group].get(&chunk).copied())
    }

    pub(super) async fn load(&self, group: u8) -> Result<Locator, SnapshotError> {
        match &self.index {
            Index::Flat(entries) => Ok(entries
                .iter()
                .filter(|(chunk, _)| partition(**chunk) == group)
                .map(|(chunk, record)| (*chunk, *record))
                .collect()),
            Index::Partitioned { partitions } => {
                if let Some(digest) = partitions.get(&format!("{group:02x}")) {
                    format::load_object(self.storage, format::LOCATOR_PARTITION, *digest).await
                } else {
                    Ok(Locator::new())
                }
            }
        }
    }

    pub(super) async fn extend(
        self,
        additions: Locator,
        uploaded: &mut u64,
    ) -> Result<Digest, SnapshotError> {
        if additions.is_empty()
            && let Some(root) = self.root
        {
            return Ok(root);
        }
        let mut groups = BTreeMap::<u8, Locator>::new();
        for (chunk, record) in additions {
            groups
                .entry(partition(chunk))
                .or_default()
                .insert(chunk, record);
        }
        let mut partitions = match &self.index {
            Index::Partitioned { partitions } => partitions.clone(),
            Index::Flat(entries) => {
                for (&chunk, &record) in entries {
                    groups
                        .entry(partition(chunk))
                        .or_default()
                        .entry(chunk)
                        .or_insert(record);
                }
                Partitions::new()
            }
        };
        let reader = &self;
        let updated = groups.into_iter().map(|(group, records)| {
            (group, async move {
                let mut entries = match reader.index {
                    Index::Partitioned { .. } => reader.load(group).await?,
                    Index::Flat(_) => Locator::new(),
                };
                entries.extend(records);
                Ok(entries)
            })
        });
        format::write_objects(
            self.storage,
            format::LOCATOR_PARTITION,
            updated,
            uploaded,
            |group, digest| {
                partitions.insert(format!("{group:02x}"), digest);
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
