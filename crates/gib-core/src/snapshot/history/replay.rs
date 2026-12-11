use std::cmp::Ordering;

use serde::{Deserialize, Serialize};

use super::PathEntryType;
use crate::Storage;
use crate::snapshot::format::{self, ChangeRecord, Manifest, RelativePath, TreeChange, TreeEntry};
use crate::snapshot::{SnapshotError, tree};

// Bound the number of mutations between durable checkpoints, including when a
// single change record references a large subtree.
const WORK_PER_BATCH: usize = 128;

pub(super) enum Mutation {
    Add(RelativePath, PathEntryType),
    Remove(RelativePath),
}

#[derive(Default, Deserialize, Serialize)]
pub(super) enum Cursor {
    #[default]
    Start,
    Initial(tree::Walk),
    Delta {
        next: usize,
        subtrees: Vec<(bool, tree::Walk)>,
    },
    Compare {
        before: tree::Walk,
        after: tree::Walk,
        old: Box<Option<TreeEntry>>,
        new: Box<Option<TreeEntry>>,
    },
}

pub(super) async fn committed_change(
    storage: &Storage,
    previous: Option<&Manifest>,
    snapshot: &Manifest,
) -> Result<TreeChange, SnapshotError> {
    let record =
        format::load_object::<ChangeRecord>(storage, format::CHANGES, snapshot.changes).await;
    let before = previous.map(|snapshot| snapshot.tree);
    let after = snapshot.tree;
    match record {
        Ok(record)
            if record.snapshot == snapshot.id
                && record.predecessor == previous.map(|snapshot| snapshot.id) =>
        {
            let valid = match &record.change {
                TreeChange::Initial { tree } => before.is_none() && *tree == after,
                TreeChange::Unchanged => before == Some(after),
                TreeChange::Delta {
                    before: old,
                    after: new,
                    ..
                }
                | TreeChange::Compare {
                    before: old,
                    after: new,
                } => before == Some(*old) && after == *new,
            };
            if valid {
                return Ok(record.change);
            }
        }
        Ok(_) | Err(SnapshotError::Integrity(_)) => {}
        Err(error) => return Err(error),
    }
    Ok(match before {
        None => TreeChange::Initial { tree: after },
        Some(before) if before == after => TreeChange::Unchanged,
        Some(before) => TreeChange::Compare { before, after },
    })
}

impl Cursor {
    pub(super) fn matches(&self, change: &TreeChange) -> bool {
        matches!(
            (self, change),
            (Self::Start, _)
                | (Self::Initial(_), TreeChange::Initial { .. })
                | (Self::Delta { .. }, TreeChange::Delta { .. })
                | (Self::Compare { .. }, TreeChange::Compare { .. })
        )
    }

    pub(super) async fn batch(
        &mut self,
        storage: &Storage,
        change: &TreeChange,
    ) -> Result<(Vec<Mutation>, bool), SnapshotError> {
        if matches!(self, Self::Start) {
            *self = match change {
                TreeChange::Initial { tree } => {
                    Self::Initial(tree::Walk::new(*tree, RelativePath::default()))
                }
                TreeChange::Unchanged => return Ok((Vec::new(), true)),
                TreeChange::Delta { .. } => Self::Delta {
                    next: 0,
                    subtrees: Vec::new(),
                },
                TreeChange::Compare { before, after } => Self::Compare {
                    before: tree::Walk::new(*before, RelativePath::default()),
                    after: tree::Walk::new(*after, RelativePath::default()),
                    old: Box::default(),
                    new: Box::default(),
                },
            };
        }
        let mut mutations = Vec::new();
        for _ in 0..WORK_PER_BATCH {
            let complete = match (&mut *self, change) {
                (Self::Initial(walk), TreeChange::Initial { .. }) => {
                    let Some(entry) = walk.next(storage).await? else {
                        return Ok((mutations, true));
                    };
                    mutations.push(Mutation::Add(entry.path, (&entry.kind).into()));
                    false
                }
                (Self::Delta { next, subtrees }, TreeChange::Delta { paths, .. }) => {
                    while let Some((adding, walk)) = subtrees.last_mut() {
                        if let Some(entry) = walk.next(storage).await? {
                            let mutation = if *adding {
                                Mutation::Add(entry.path, (&entry.kind).into())
                            } else {
                                Mutation::Remove(entry.path)
                            };
                            mutations.push(mutation);
                            break;
                        }
                        subtrees.pop();
                    }
                    if !subtrees.is_empty() {
                        continue;
                    }
                    let Some(path) = paths.get(*next) else {
                        return Ok((mutations, true));
                    };
                    *next += 1;
                    if let Some(before) = &path.before {
                        mutations.push(Mutation::Remove(path.path.clone()));
                        if let Some(tree) = before.children() {
                            subtrees.push((false, tree::Walk::new(tree, path.path.clone())));
                        }
                    }
                    if let Some(after) = &path.after {
                        mutations.push(Mutation::Add(path.path.clone(), after.into()));
                        if let Some(tree) = after.children() {
                            subtrees.push((true, tree::Walk::new(tree, path.path.clone())));
                        }
                    }
                    false
                }
                (
                    Self::Compare {
                        before,
                        after,
                        old,
                        new,
                    },
                    TreeChange::Compare { .. },
                ) => {
                    if old.is_none() {
                        **old = before.next(storage).await?;
                    }
                    if new.is_none() {
                        **new = after.next(storage).await?;
                    }
                    compare(&mut mutations, old, new)
                }
                _ => {
                    return Err(SnapshotError::Integrity(
                        "catalog replay source changed".to_owned(),
                    ));
                }
            };
            if complete {
                return Ok((mutations, true));
            }
        }
        Ok((mutations, false))
    }
}

fn compare(
    mutations: &mut Vec<Mutation>,
    old: &mut Option<TreeEntry>,
    new: &mut Option<TreeEntry>,
) -> bool {
    let order = match (old.as_ref(), new.as_ref()) {
        (Some(old), Some(new)) => old.path.cmp(&new.path),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => return true,
    };
    match order {
        Ordering::Less => mutations.push(Mutation::Remove(old.take().unwrap().path)),
        Ordering::Greater => {
            let new = new.take().unwrap();
            mutations.push(Mutation::Add(new.path, (&new.kind).into()));
        }
        Ordering::Equal => {
            let old = old.take().unwrap();
            let new = new.take().unwrap();
            if old.metadata != new.metadata || !old.kind.same_revision(&new.kind) {
                mutations.push(Mutation::Remove(old.path));
                mutations.push(Mutation::Add(new.path, (&new.kind).into()));
            }
        }
    }
    false
}
