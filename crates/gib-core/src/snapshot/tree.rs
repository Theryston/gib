use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize, Serializer};

use super::SnapshotError;
use super::format::{
    self, ChangedEntry, Digest, EntryKind, PathChange, RelativePath, Tree, TreeChange, TreeEntry,
};
use super::native::{EntryMetadata, NativeString};
use crate::Storage;

const ENTRIES_PER_PAGE: usize = 64;
const MAX_COMPACT_LEAF_ENTRIES: usize = 128;
const MAX_COMPACT_LEAF_BYTES: usize = 32 * 1024;

// A directory is a compressed radix tree of bounded, name-ordered pages.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "page")]
enum Page {
    Entries {
        entries: Vec<PageEntry>,
    },
    Shards {
        depth: usize,
        first: NativeString,
        shards: Vec<(u8, Digest)>,
    },
}

#[derive(Clone, Deserialize, Serialize)]
struct PageEntry {
    name: NativeString,
    kind: EntryKind,
    #[serde(default, skip_serializing_if = "EntryMetadata::is_empty")]
    metadata: EntryMetadata,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    children: Option<Digest>,
}

#[derive(Serialize)]
struct EntriesPageRef<'a> {
    page: &'static str,
    #[serde(serialize_with = "serialize_keyed_entries")]
    entries: &'a [(Vec<u8>, PageEntry)],
}

fn serialize_keyed_entries<S: Serializer>(
    entries: &[(Vec<u8>, PageEntry)],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(entries.iter().map(|(_, entry)| entry))
}

impl PageEntry {
    fn reference(&self, include_children: bool) -> ChangedEntry {
        match self.kind {
            EntryKind::Directory => ChangedEntry::Directory {
                children: self.children.filter(|_| include_children),
            },
            EntryKind::File { .. } => ChangedEntry::File,
            EntryKind::Symlink { .. } => ChangedEntry::Symlink,
        }
    }

    fn at(self, parent: &RelativePath) -> TreeEntry {
        TreeEntry {
            path: parent.child(self.name),
            kind: self.kind,
            metadata: self.metadata,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredTree {
    Paged(Page),
    Flat(Tree),
}

// Bucket zero is the end of a name. It sorts before any continuation.
fn bucket(key: &[u8], depth: usize) -> u8 {
    key.get(depth / 2).map_or(0, |byte| {
        if depth.is_multiple_of(2) {
            (byte >> 4) + 1
        } else {
            (byte & 15) + 1
        }
    })
}

fn shard(shards: &[(u8, Digest)], key: u8) -> Option<Digest> {
    shards
        .binary_search_by_key(&key, |(key, _)| *key)
        .ok()
        .map(|index| shards[index].1)
}

struct Prepared<'a> {
    storage: &'a Storage,
    pages: BTreeMap<Digest, Page>,
}

impl<'a> Prepared<'a> {
    fn build(storage: &'a Storage, tree: Tree) -> Result<(Self, Digest), SnapshotError> {
        let mut built = Self {
            storage,
            pages: BTreeMap::new(),
        };
        let mut directories = BTreeMap::<RelativePath, Vec<PageEntry>>::new();
        // Every descendant sorts after its parent, so the reverse walk seals
        // each child directory before the page which references it.
        for entry in tree.entries.into_iter().rev() {
            let children = if matches!(entry.kind, EntryKind::Directory) {
                Some(built.directory(directories.remove(&entry.path).unwrap_or_default())?)
            } else {
                None
            };
            let (parent, name) = entry.path.split_parent()?;
            directories.entry(parent).or_default().push(PageEntry {
                name,
                kind: entry.kind,
                metadata: entry.metadata,
                children,
            });
        }
        let root = built.directory(
            directories
                .remove(&RelativePath::default())
                .unwrap_or_default(),
        )?;
        if !directories.is_empty() {
            return Err(SnapshotError::Integrity(
                "tree entries have no parent directory".to_owned(),
            ));
        }
        Ok((built, root))
    }

    fn directory(&mut self, mut entries: Vec<PageEntry>) -> Result<Digest, SnapshotError> {
        entries.reverse();
        let keyed = entries
            .into_iter()
            .map(|entry| (entry.name.ordering_key(), entry))
            .collect();
        self.shard(keyed, 0)
    }

    fn shard(
        &mut self,
        entries: Vec<(Vec<u8>, PageEntry)>,
        mut depth: usize,
    ) -> Result<Digest, SnapshotError> {
        // Keep existing small and large-record leaves intact. Only replace a
        // radix split when the wider leaf stays within the read budget.
        if (ENTRIES_PER_PAGE + 1..=MAX_COMPACT_LEAF_ENTRIES).contains(&entries.len()) {
            let leaf = EntriesPageRef {
                page: "entries",
                entries: &entries,
            };
            if let Ok(bytes) = format::encode_limited(&leaf, MAX_COMPACT_LEAF_BYTES) {
                let digest = Digest::object(self.storage, format::TREE, &bytes);
                let page = Page::Entries {
                    entries: entries.into_iter().map(|(_, entry)| entry).collect(),
                };
                self.pages.insert(digest, page);
                return Ok(digest);
            }
        }
        let page = if entries.len() <= ENTRIES_PER_PAGE {
            Page::Entries {
                entries: entries.into_iter().map(|(_, entry)| entry).collect(),
            }
        } else {
            let (first_key, first) = &entries[0];
            let (last_key, _) = &entries[entries.len() - 1];
            if first_key == last_key {
                return Err(SnapshotError::Integrity(
                    "duplicate tree entry names".to_owned(),
                ));
            }
            let first = first.name.clone();
            while bucket(first_key, depth) == bucket(last_key, depth) {
                depth += 1;
            }
            let mut groups = BTreeMap::<_, Vec<_>>::new();
            for item in entries {
                groups.entry(bucket(&item.0, depth)).or_default().push(item);
            }
            let mut shards = Vec::new();
            for (key, group) in groups {
                shards.push((key, self.shard(group, depth + 1)?));
            }
            Page::Shards {
                depth,
                first,
                shards,
            }
        };
        let digest = Digest::object(self.storage, format::TREE, &format::encode(&page)?);
        self.pages.insert(digest, page);
        Ok(digest)
    }

    fn include_subtree(&self, needed: &mut BTreeSet<Digest>, root: Digest) {
        let mut pending = vec![root];
        while let Some(digest) = pending.pop() {
            if !needed.insert(digest) {
                continue;
            }
            match &self.pages[&digest] {
                Page::Entries { entries } => {
                    pending.extend(entries.iter().filter_map(|entry| entry.children));
                }
                Page::Shards { shards, .. } => pending.extend(shards.iter().map(|(_, id)| *id)),
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Pages(Vec<Page>);

impl Pages {
    pub(super) async fn write(
        self,
        storage: &Storage,
        uploaded: &mut u64,
    ) -> Result<(), SnapshotError> {
        let pages = self
            .0
            .into_iter()
            .map(|page| ((), std::future::ready(Ok(page))));
        format::write_objects(storage, format::TREE, pages, uploaded, |(), _| {}).await
    }
}

pub(super) async fn prepare(
    storage: &Storage,
    tree: Tree,
    previous: Option<Digest>,
    cached_tree: Option<Tree>,
) -> Result<(Digest, TreeChange, Pages), SnapshotError> {
    let (mut prepared, root) = Prepared::build(storage, tree)?;
    if previous == Some(root) {
        return Ok((root, TreeChange::Unchanged, Pages::default()));
    }

    // A remote comparison can use pages reconstructed from the authenticated
    // cache only when their root exactly matches the committed tree.
    let previous_pages = if storage.backend.local_root().is_none() {
        cached_tree
            .and_then(|tree| {
                let (built, root) = Prepared::build(storage, tree).ok()?;
                (Some(root) == previous).then_some(built.pages)
            })
            .unwrap_or_default()
    } else {
        BTreeMap::new()
    };
    let mut needed = BTreeSet::new();
    let change = match previous {
        None => {
            prepared.include_subtree(&mut needed, root);
            TreeChange::Initial { tree: root }
        }
        Some(before) => match if let Some(page) = previous_pages.get(&before) {
            StoredTree::Paged(page.clone())
        } else {
            format::load_object(storage, format::TREE, before).await?
        } {
            StoredTree::Paged(page) => {
                let mut comparison = Comparison {
                    storage,
                    prepared: &prepared,
                    previous_pages: &previous_pages,
                    needed: &mut needed,
                };
                let paths = comparison.compare(before, page, root).await?;
                TreeChange::Delta {
                    before,
                    after: root,
                    paths,
                }
            }
            StoredTree::Flat(_) => {
                // A flat tree from before directory pages can still be compared by readers.
                prepared.include_subtree(&mut needed, root);
                TreeChange::Compare {
                    before,
                    after: root,
                }
            }
        },
    };
    let pages = needed
        .into_iter()
        .map(|digest| {
            prepared
                .pages
                .remove(&digest)
                .expect("required page was prepared")
        })
        .collect();
    Ok((root, change, Pages(pages)))
}

struct Comparison<'a> {
    storage: &'a Storage,
    prepared: &'a Prepared<'a>,
    needed: &'a mut BTreeSet<Digest>,
    previous_pages: &'a BTreeMap<Digest, Page>,
}

impl Comparison<'_> {
    async fn previous_page(&self, id: Digest) -> Result<Page, SnapshotError> {
        match self.previous_pages.get(&id) {
            Some(page) => Ok(page.clone()),
            None => format::load_object(self.storage, format::TREE, id).await,
        }
    }

    async fn compare(
        &mut self,
        before: Digest,
        before_page: Page,
        after: Digest,
    ) -> Result<Vec<PathChange>, SnapshotError> {
        let mut directories = vec![(RelativePath::default(), before, Some(before_page), after)];
        let mut changes = Vec::new();
        while let Some((parent, before, page, after)) = directories.pop() {
            if before == after {
                continue;
            }
            let mut left = BTreeMap::new();
            let mut right = BTreeMap::new();
            self.changed_entries(before, page, after, &mut left, &mut right)
                .await?;
            let names: BTreeSet<_> = left.keys().chain(right.keys()).cloned().collect();
            for name in names {
                let path = parent.child(name.clone());
                let before = left.remove(&name);
                let after = right.remove(&name);
                let before_tree = before.as_ref().and_then(|entry| entry.children);
                let after_tree = after.as_ref().and_then(|entry| entry.children);
                if let (Some(old), Some(new)) = (before_tree, after_tree) {
                    directories.push((path.clone(), old, None, new));
                } else if let Some(tree) = after_tree {
                    self.prepared.include_subtree(self.needed, tree);
                }
                if let (Some(left), Some(right)) = (&before, &after)
                    && left.metadata == right.metadata
                    && left.kind.same_revision(&right.kind)
                {
                    continue;
                }
                changes.push(PathChange {
                    path,
                    before: before.map(|entry| entry.reference(after_tree.is_none())),
                    after: after.map(|entry| entry.reference(before_tree.is_none())),
                });
            }
        }
        changes.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        Ok(changes)
    }

    async fn changed_entries(
        &mut self,
        before: Digest,
        before_page: Option<Page>,
        after: Digest,
        left: &mut BTreeMap<NativeString, PageEntry>,
        right: &mut BTreeMap<NativeString, PageEntry>,
    ) -> Result<(), SnapshotError> {
        let mut pending = vec![(Some((before, before_page)), Some(after))];
        while let Some((old, new)) = pending.pop() {
            if old.as_ref().map(|(id, _)| *id) == new {
                continue;
            }
            let old = match old {
                Some((id, page)) => Some((
                    id,
                    match page {
                        Some(page) => page,
                        None => self.previous_page(id).await?,
                    },
                )),
                None => None,
            };
            let new = new.map(|id| {
                self.needed.insert(id);
                (id, &self.prepared.pages[&id])
            });
            match (&old, new) {
                (
                    Some((
                        _,
                        Page::Shards {
                            depth: a,
                            shards: left,
                            ..
                        },
                    )),
                    Some((
                        _,
                        Page::Shards {
                            depth: b,
                            shards: right,
                            ..
                        },
                    )),
                ) if a == b => {
                    let keys: BTreeSet<_> = left.iter().chain(right).map(|(key, _)| *key).collect();
                    for key in keys {
                        pending.push((shard(left, key).map(|id| (id, None)), shard(right, key)));
                    }
                }
                (
                    Some((
                        _,
                        Page::Shards {
                            depth: a, first, ..
                        },
                    )),
                    Some((
                        _,
                        Page::Shards {
                            depth: b, shards, ..
                        },
                    )),
                ) if a > b => {
                    let old_key = bucket(&first.ordering_key(), *b);
                    let peer = shard(shards, old_key);
                    for (key, id) in shards {
                        if *key != old_key {
                            pending.push((None, Some(*id)));
                        }
                    }
                    pending.push((old.map(|(id, page)| (id, Some(page))), peer));
                }
                (
                    Some((
                        _,
                        Page::Shards {
                            depth: a, shards, ..
                        },
                    )),
                    Some((
                        id,
                        Page::Shards {
                            depth: b, first, ..
                        },
                    )),
                ) if a < b => {
                    let new_key = bucket(&first.ordering_key(), *a);
                    let mut matched = false;
                    for (key, before) in shards {
                        let after = (*key == new_key).then_some(id);
                        matched |= after.is_some();
                        pending.push((Some((*before, None)), after));
                    }
                    if !matched {
                        pending.push((None, Some(id)));
                    }
                }
                _ => {
                    if let Some((_, page)) = old {
                        let entries = self.previous_entries(page).await?;
                        left.extend(entries.into_iter().map(|entry| (entry.name.clone(), entry)));
                    }
                    if let Some((_, page)) = new {
                        let mut pages = vec![page];
                        while let Some(page) = pages.pop() {
                            match page {
                                Page::Entries { entries } => {
                                    right.extend(
                                        entries
                                            .iter()
                                            .cloned()
                                            .map(|entry| (entry.name.clone(), entry)),
                                    );
                                }
                                Page::Shards { shards, .. } => {
                                    self.needed.extend(shards.iter().map(|(_, id)| *id));
                                    pages.extend(
                                        shards.iter().map(|(_, id)| &self.prepared.pages[id]),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn previous_entries(&self, page: Page) -> Result<Vec<PageEntry>, SnapshotError> {
        let mut entries = Vec::new();
        let mut pending = Vec::new();
        let mut next = Some(page);
        loop {
            match next.take() {
                Some(Page::Entries { entries: page }) => entries.extend(page),
                Some(Page::Shards { shards, .. }) => {
                    pending.extend(shards.into_iter().rev().map(|(_, id)| id))
                }
                None => {}
            }
            let Some(digest) = pending.pop() else {
                return Ok(entries);
            };
            next = Some(self.previous_page(digest).await?);
        }
    }
}

/// Walk a subtree in page-sized increments. File payloads are never opened.
pub(super) async fn visit(
    storage: &Storage,
    digest: Digest,
    parent: RelativePath,
    mut visitor: impl FnMut(TreeEntry) -> Result<(), SnapshotError>,
) -> Result<(), SnapshotError> {
    let mut pending = vec![(digest, parent)];
    while let Some((digest, parent)) = pending.pop() {
        let tree = format::load_object(storage, format::TREE, digest).await?;
        match tree {
            StoredTree::Flat(tree) if parent.components().is_empty() => {
                for entry in tree.entries {
                    visitor(entry)?;
                }
            }
            StoredTree::Flat(_) => {
                return Err(SnapshotError::Integrity(
                    "flat tree referenced as a directory page".to_owned(),
                ));
            }
            StoredTree::Paged(Page::Shards { shards, .. }) => {
                pending.extend(
                    shards
                        .into_iter()
                        .rev()
                        .map(|(_, id)| id)
                        .map(|id| (id, parent.clone())),
                );
            }
            StoredTree::Paged(Page::Entries { entries }) => {
                for entry in entries {
                    let children = entry.children;
                    let entry = entry.at(&parent);
                    if let Some(tree) = children {
                        pending.push((tree, entry.path.clone()));
                    }
                    visitor(entry)?;
                }
            }
        }
    }
    Ok(())
}

// Positions refer only to sealed objects, so a later process can resume
// without rereading any of the preceding tree pages.
#[derive(Default, Deserialize, Serialize)]
pub(super) struct Walk {
    positions: Vec<WalkPosition>,
    #[serde(skip)]
    loaded: Option<(Digest, StoredTree)>,
}

#[derive(Deserialize, Serialize)]
struct WalkPosition {
    digest: Digest,
    parent: RelativePath,
    offset: usize,
}

impl Walk {
    pub(super) fn new(digest: Digest, parent: RelativePath) -> Self {
        let mut walk = Self::default();
        walk.push(digest, parent);
        walk
    }

    fn push(&mut self, digest: Digest, parent: RelativePath) {
        self.positions.push(WalkPosition {
            digest,
            parent,
            offset: 0,
        });
    }

    pub(super) async fn next(
        &mut self,
        storage: &Storage,
    ) -> Result<Option<TreeEntry>, SnapshotError> {
        while let Some(position) = self.positions.last_mut() {
            let digest = position.digest;
            if self
                .loaded
                .as_ref()
                .is_none_or(|(loaded, _)| *loaded != digest)
            {
                self.loaded = Some((
                    digest,
                    format::load_object(storage, format::TREE, digest).await?,
                ));
            }
            let tree = &self.loaded.as_ref().expect("the tree page was loaded").1;
            let offset = position.offset;
            position.offset += 1;
            match tree {
                StoredTree::Flat(tree) if position.parent.components().is_empty() => {
                    if let Some(entry) = tree.entries.get(offset) {
                        return Ok(Some(entry.clone()));
                    }
                }
                StoredTree::Flat(_) => {
                    return Err(SnapshotError::Integrity(
                        "flat tree referenced as a directory page".to_owned(),
                    ));
                }
                StoredTree::Paged(Page::Shards { shards, .. }) => {
                    if let Some((_, child)) = shards.get(offset) {
                        let parent = position.parent.clone();
                        let child = *child;
                        self.push(child, parent);
                        continue;
                    }
                }
                StoredTree::Paged(Page::Entries { entries }) => {
                    if let Some(entry) = entries.get(offset).cloned() {
                        let children = entry.children;
                        let entry = entry.at(&position.parent);
                        if let Some(children) = children {
                            self.push(children, entry.path.clone());
                        }
                        return Ok(Some(entry));
                    }
                }
            }
            self.positions.pop();
        }
        Ok(None)
    }
}

pub(super) async fn load(storage: &Storage, digest: Digest) -> Result<Tree, SnapshotError> {
    let mut entries = Vec::new();
    visit(storage, digest, RelativePath::default(), |entry| {
        entries.push(entry);
        Ok(())
    })
    .await?;
    Ok(Tree { entries })
}

pub(super) async fn load_selection(
    storage: &Storage,
    digest: Digest,
    selections: BTreeSet<RelativePath>,
) -> Result<(Tree, Vec<RelativePath>), SnapshotError> {
    let root = format::load_object(storage, format::TREE, digest).await?;
    let mut disjoint: Vec<RelativePath> = Vec::new();
    let mut entries = Vec::new();
    match root {
        StoredTree::Flat(tree) => {
            let available: BTreeSet<_> = tree.entries.iter().map(|entry| &entry.path).collect();
            for path in selections {
                if !available.contains(&path) {
                    return Err(SnapshotError::PathNotFound(path.to_path()?));
                }
                if disjoint
                    .last()
                    .is_none_or(|parent| !path.starts_with(parent))
                {
                    disjoint.push(path);
                }
            }
            entries = tree
                .entries
                .into_iter()
                .filter(|entry| disjoint.iter().any(|path| entry.path.starts_with(path)))
                .collect();
        }
        StoredTree::Paged(root) => {
            for path in selections {
                let (parent, name) = path.clone().split_parent()?;
                let mut page = root.clone();
                for component in parent.components() {
                    let Some(child) = find_entry(storage, page, component)
                        .await?
                        .and_then(|entry| entry.children)
                    else {
                        return Err(SnapshotError::PathNotFound(path.to_path()?));
                    };
                    page = format::load_object(storage, format::TREE, child).await?;
                }
                let Some(entry) = find_entry(storage, page, &name).await? else {
                    return Err(SnapshotError::PathNotFound(path.to_path()?));
                };
                if disjoint
                    .last()
                    .is_some_and(|parent| path.starts_with(parent))
                {
                    continue;
                }
                let children = entry.children;
                entries.push(entry.at(&parent));
                if let Some(children) = children {
                    visit(storage, children, path.clone(), |entry| {
                        entries.push(entry);
                        Ok(())
                    })
                    .await?;
                }
                disjoint.push(path);
            }
        }
    }
    Ok((Tree { entries }, disjoint))
}

pub(super) async fn directory_entries(
    storage: &Storage,
    root: Digest,
    directory: &RelativePath,
    after: Option<&NativeString>,
    limit: usize,
) -> Result<Vec<TreeEntry>, SnapshotError> {
    let missing = || directory.to_path().map(SnapshotError::PathNotFound);
    let tree = format::load_object(storage, format::TREE, root).await?;
    match tree {
        StoredTree::Flat(tree) => {
            let selected = (!directory.components().is_empty()).then_some(directory);
            if selected.is_some()
                && !tree.entries.iter().any(|entry| {
                    entry.path == *directory && matches!(entry.kind, EntryKind::Directory)
                })
            {
                return Err(missing()?);
            }
            Ok(tree
                .entries
                .into_iter()
                .filter(|entry| entry.path.has_parent(selected))
                .filter(|entry| {
                    after.is_none_or(|after| entry.path.components().last() > Some(after))
                })
                .take(limit)
                .collect())
        }
        StoredTree::Paged(mut page) => {
            for name in directory.components() {
                let Some(child) = find_entry(storage, page, name)
                    .await?
                    .and_then(|entry| entry.children)
                else {
                    return Err(missing()?);
                };
                page = format::load_object(storage, format::TREE, child).await?;
            }
            let mut pending = Vec::new();
            let mut entries = Vec::new();
            let after_key = after.map(NativeString::ordering_key);
            loop {
                match page {
                    Page::Entries { entries: leaf } => {
                        entries.extend(
                            leaf.into_iter()
                                .filter(|entry| after.is_none_or(|after| entry.name > *after))
                                .take(limit - entries.len())
                                .map(|entry| entry.at(directory)),
                        );
                        if entries.len() == limit {
                            break;
                        }
                    }
                    Page::Shards {
                        depth,
                        first,
                        shards,
                    } => {
                        let first_bucket = after_key.as_ref().map_or(0, |after| {
                            let first = first.ordering_key();
                            match (0..depth).find_map(|index| {
                                let order = bucket(after, index).cmp(&bucket(&first, index));
                                order.is_ne().then_some(order)
                            }) {
                                Some(std::cmp::Ordering::Less) => 0,
                                Some(std::cmp::Ordering::Greater) => u8::MAX,
                                _ => bucket(after, depth),
                            }
                        });
                        pending.extend(
                            shards
                                .into_iter()
                                .rev()
                                .filter(|(key, _)| *key >= first_bucket)
                                .map(|(_, digest)| digest),
                        );
                    }
                }
                let Some(digest) = pending.pop() else {
                    break;
                };
                page = format::load_object(storage, format::TREE, digest).await?;
            }
            Ok(entries)
        }
    }
}

async fn find_entry(
    storage: &Storage,
    mut page: Page,
    name: &NativeString,
) -> Result<Option<PageEntry>, SnapshotError> {
    let key = name.ordering_key();
    loop {
        match page {
            Page::Entries { entries } => {
                return Ok(entries
                    .binary_search_by(|entry| entry.name.cmp(name))
                    .ok()
                    .map(|index| entries[index].clone()));
            }
            Page::Shards { depth, shards, .. } => {
                let Some(digest) = shard(&shards, bucket(&key, depth)) else {
                    return Ok(None);
                };
                page = format::load_object(storage, format::TREE, digest).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    fn file_entries(count: usize, chunks_per_file: usize) -> Vec<PageEntry> {
        let digest = Digest::of(b"fixture");
        (0..count)
            .rev()
            .map(|index| PageEntry {
                name: NativeString::from_os(OsStr::new(&format!("file-{index:03}"))),
                kind: EntryKind::File {
                    content: digest,
                    length: 512 * chunks_per_file as u64,
                    chunks: vec![digest; chunks_per_file],
                },
                metadata: EntryMetadata::default(),
                children: None,
            })
            .collect()
    }

    #[test]
    fn compacts_short_entries_without_changing_the_page_encoding() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::local(directory.path()).unwrap();
        let mut prepared = Prepared {
            storage: &storage,
            pages: BTreeMap::new(),
        };
        for count in [30, 100] {
            let digest = prepared.directory(file_entries(count, 1)).unwrap();
            let page = &prepared.pages[&digest];
            assert!(matches!(page, Page::Entries { entries } if entries.len() == count));
            let bytes = format::encode(page).unwrap();
            assert!(bytes.len() <= MAX_COMPACT_LEAF_BYTES);
            assert_eq!(digest, Digest::object(&storage, format::TREE, &bytes));
        }
    }

    #[test]
    fn keeps_radix_for_entries_that_exceed_the_compaction_budget() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::local(directory.path()).unwrap();
        let mut prepared = Prepared {
            storage: &storage,
            pages: BTreeMap::new(),
        };
        let large_leaf = prepared.directory(file_entries(30, 20)).unwrap();
        assert!(matches!(prepared.pages[&large_leaf], Page::Entries { .. }));
        assert!(
            format::encode(&prepared.pages[&large_leaf]).unwrap().len() > MAX_COMPACT_LEAF_BYTES
        );

        let wide = prepared.directory(file_entries(100, 20)).unwrap();
        assert!(matches!(prepared.pages[&wide], Page::Shards { .. }));
    }
}
