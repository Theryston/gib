use std::collections::BTreeSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, ErrorCode, OptionalExtension, TransactionBehavior, params};

use super::replay::{Cursor, Mutation};
use super::{PathEntryType, PathRevision, RestoreReference};
use crate::snapshot::format::{self, Digest, RelativePath};
use crate::{RepositoryId, SnapshotError, SnapshotId};

#[derive(Clone, PartialEq)]
pub(super) struct State {
    pub indexed: u64,
    cursor: Option<Vec<u8>>,
}

impl State {
    pub(super) fn cursor(&self) -> Result<Cursor, SnapshotError> {
        let Some(bytes) = &self.cursor else {
            return Ok(Cursor::default());
        };
        let Some((checksum, payload)) = bytes.split_first_chunk::<32>() else {
            return Err(invalid_index());
        };
        if Digest::of(payload).as_bytes() != checksum {
            return Err(invalid_index());
        }
        format::decode("catalog cursor", payload).map_err(|_| invalid_index())
    }
}

pub(super) struct Index {
    connection: Connection,
}

impl Index {
    pub(super) fn open(root: &Path, repository: RepositoryId) -> Result<Self, SnapshotError> {
        fs::create_dir_all(root).map_err(|error| SnapshotError::io(root, error))?;
        let path = root.join(format!("catalog-v1-{repository}.sqlite3"));
        // SQLite serializes writers. This guard additionally serializes a repair
        // against another process trying to open the same damaged index.
        let guard = path.with_extension("lock");
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&guard)
            .map_err(|error| SnapshotError::io(&guard, error))?;
        file.lock()
            .map_err(|error| SnapshotError::io(guard, error))?;
        match Self::open_file(&path) {
            Err(OpenError::Corrupt) => {
                for sidecar in [
                    path.clone(),
                    appended(&path, "-journal"),
                    appended(&path, "-wal"),
                    appended(&path, "-shm"),
                ] {
                    if let Err(error) = fs::remove_file(&sidecar)
                        && error.kind() != std::io::ErrorKind::NotFound
                    {
                        return Err(SnapshotError::io(sidecar, error));
                    }
                }
                Self::open_file(&path).map_err(OpenError::snapshot_error)
            }
            result => result.map_err(OpenError::snapshot_error),
        }
    }

    fn open_file(path: &Path) -> Result<Self, OpenError> {
        let index = Self::initialize(Connection::open(path)?)?;
        let state = read_state(&index.connection)?;
        state.cursor().map_err(|_| OpenError::Corrupt)?;
        // Validate the edge that bounds every visible query without running a
        // linear integrity check over healthy catalogs at each startup.
        let newest: Option<u64> =
            index
                .connection
                .query_row("SELECT max(sequence) FROM snapshots", [], |row| row.get(0))?;
        if newest.unwrap_or(0) != state.indexed {
            return Err(OpenError::Corrupt);
        }
        Ok(index)
    }

    /// Keep all pages, journals and temporary state in memory.
    pub(super) fn transient() -> Result<Self, SnapshotError> {
        Self::initialize(Connection::open_in_memory().map_err(sql_error)?)
            .map_err(OpenError::snapshot_error)
    }

    fn initialize(connection: Connection) -> Result<Self, OpenError> {
        connection.busy_timeout(Duration::from_secs(2))?;
        connection.execute_batch("PRAGMA temp_store = MEMORY; PRAGMA trusted_schema = OFF;")?;
        let version: u32 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        match version {
            0 => connection.execute_batch(
                "BEGIN IMMEDIATE;
                 CREATE TABLE IF NOT EXISTS state (
                    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                    indexed INTEGER NOT NULL,
                    cursor BLOB
                 );
                 INSERT OR IGNORE INTO state VALUES (1, 0, NULL);
                 CREATE TABLE IF NOT EXISTS snapshots (sequence INTEGER PRIMARY KEY, id TEXT UNIQUE NOT NULL);
                 CREATE TABLE IF NOT EXISTS paths (key BLOB PRIMARY KEY, path BLOB NOT NULL) WITHOUT ROWID;
                 CREATE TABLE IF NOT EXISTS periods (
                    key BLOB NOT NULL,
                    start INTEGER NOT NULL,
                    end INTEGER,
                    kind INTEGER NOT NULL,
                    PRIMARY KEY (key, start)
                 ) WITHOUT ROWID;
                 CREATE UNIQUE INDEX IF NOT EXISTS active_periods ON periods (key) WHERE end IS NULL;
                 CREATE INDEX IF NOT EXISTS period_starts ON periods (start);
                 CREATE INDEX IF NOT EXISTS period_ends ON periods (end) WHERE end IS NOT NULL;
                 PRAGMA user_version = 1;
                 COMMIT;",
            )?,
            1 => {}
            _ => return Err(OpenError::Corrupt),
        }
        // The retained inventory belongs to the view this connection is querying.
        connection
            .execute_batch("CREATE TEMP TABLE removed (id TEXT PRIMARY KEY) WITHOUT ROWID;")?;
        Ok(Self { connection })
    }

    pub(super) fn state(&self) -> Result<State, SnapshotError> {
        read_state(&self.connection).map_err(sql_error)
    }

    pub(super) fn apply(
        &mut self,
        previous: &State,
        snapshot: SnapshotId,
        mutations: Vec<Mutation>,
        cursor: Option<&Cursor>,
        discard_pending: bool,
    ) -> Result<bool, SnapshotError> {
        let next = previous.indexed + 1;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_error)?;
        if &read_state(&transaction).map_err(sql_error)? != previous {
            return Ok(false);
        }
        if discard_pending {
            transaction
                .execute("DELETE FROM periods WHERE start = ?1", [next])
                .map_err(sql_error)?;
            transaction
                .execute("UPDATE periods SET end = NULL WHERE end = ?1", [next])
                .map_err(sql_error)?;
        }
        {
            let mut add_path = transaction
                .prepare_cached("INSERT OR IGNORE INTO paths VALUES (?1, ?2)")
                .map_err(sql_error)?;
            let mut add = transaction
                .prepare_cached("INSERT INTO periods VALUES (?1, ?2, NULL, ?3)")
                .map_err(sql_error)?;
            let mut remove = transaction
                .prepare_cached("UPDATE periods SET end = ?2 WHERE key = ?1 AND end IS NULL")
                .map_err(sql_error)?;
            for mutation in mutations {
                match mutation {
                    Mutation::Add(path, kind) => {
                        let key = path_key(&path);
                        add_path
                            .execute(params![key, format::encode(&path)?])
                            .map_err(sql_error)?;
                        add.execute(params![key, next, kind as u8])
                            .map_err(sql_error)?;
                    }
                    Mutation::Remove(path) => {
                        if remove
                            .execute(params![path_key(&path), next])
                            .map_err(sql_error)?
                            != 1
                        {
                            return Err(invalid_index());
                        }
                    }
                }
            }
        }
        if let Some(cursor) = cursor {
            let payload = format::encode(cursor)?;
            let sealed = [Digest::of(&payload).as_bytes().as_slice(), &payload].concat();
            transaction
                .execute("UPDATE state SET cursor = ?1", [sealed])
                .map_err(sql_error)?;
        } else {
            transaction
                .execute(
                    "INSERT INTO snapshots VALUES (?1, ?2)",
                    params![next, snapshot.to_string()],
                )
                .map_err(sql_error)?;
            transaction
                .execute("UPDATE state SET indexed = ?1, cursor = NULL", [next])
                .map_err(sql_error)?;
        }
        transaction.commit().map_err(sql_error)?;
        Ok(true)
    }

    pub(super) fn retain(&mut self, removed: &BTreeSet<SnapshotId>) -> Result<(), SnapshotError> {
        let transaction = self.connection.transaction().map_err(sql_error)?;
        transaction
            .execute("DELETE FROM removed", [])
            .map_err(sql_error)?;
        {
            let mut insert = transaction
                .prepare("INSERT INTO removed VALUES (?1)")
                .map_err(sql_error)?;
            for id in removed {
                insert.execute([id.to_string()]).map_err(sql_error)?;
            }
        }
        transaction.commit().map_err(sql_error)
    }

    pub(super) fn snapshots(
        &self,
        after: u64,
        indexed: u64,
    ) -> Result<Vec<SnapshotId>, SnapshotError> {
        let mut query = self
            .connection
            .prepare_cached(
                "SELECT id FROM snapshots WHERE sequence > ?1 AND sequence <= ?2
             AND NOT EXISTS (SELECT 1 FROM removed WHERE removed.id = snapshots.id)
             ORDER BY sequence",
            )
            .map_err(sql_error)?;
        let mut rows = query.query([after, indexed]).map_err(sql_error)?;
        let mut snapshots = Vec::new();
        while let Some(row) = rows.next().map_err(sql_error)? {
            snapshots.push(snapshot_id(row.get(0).map_err(sql_error)?)?);
        }
        Ok(snapshots)
    }

    pub(super) fn revisions(
        &self,
        path: &RelativePath,
        after: u64,
        indexed: u64,
        limit: i64,
    ) -> Result<Vec<(u64, PathRevision)>, SnapshotError> {
        let mut query = self
            .connection
            .prepare_cached(
                "SELECT p.start, p.kind, first.id, last.id, target.id
             FROM periods p
             JOIN snapshots first ON first.sequence = p.start
             JOIN snapshots last ON last.sequence = min(coalesce(p.end - 1, ?3), ?3)
             JOIN snapshots target ON target.sequence = (
                SELECT s.sequence FROM snapshots s
                WHERE s.sequence BETWEEN p.start AND last.sequence
                  AND NOT EXISTS (SELECT 1 FROM removed WHERE removed.id = s.id)
                ORDER BY s.sequence DESC LIMIT 1
             )
             WHERE p.key = ?1 AND p.start > ?2 AND p.start <= ?3
             ORDER BY p.start LIMIT ?4",
            )
            .map_err(sql_error)?;
        let mut rows = query
            .query(params![path_key(path), after, indexed, limit])
            .map_err(sql_error)?;
        let path = path.to_path()?;
        let mut revisions = Vec::new();
        while let Some(row) = rows.next().map_err(sql_error)? {
            let kind: u8 = row.get(1).map_err(sql_error)?;
            let revision = PathRevision {
                first_snapshot: snapshot_id(row.get(2).map_err(sql_error)?)?,
                last_snapshot: snapshot_id(row.get(3).map_err(sql_error)?)?,
                entry_type: match kind {
                    0 => PathEntryType::Directory,
                    1 => PathEntryType::File,
                    2 => PathEntryType::Symlink,
                    _ => return Err(invalid_index()),
                },
                restore: RestoreReference {
                    snapshot_id: snapshot_id(row.get(4).map_err(sql_error)?)?,
                    path: path.clone(),
                },
            };
            revisions.push((row.get(0).map_err(sql_error)?, revision));
        }
        Ok(revisions)
    }

    pub(super) fn paths(
        &self,
        prefix: &RelativePath,
        after: Option<&RelativePath>,
        indexed: u64,
        limit: i64,
    ) -> Result<Vec<PathBuf>, SnapshotError> {
        let prefix = path_key(prefix);
        let after = after.map_or_else(|| prefix.clone(), path_key);
        let mut upper = prefix;
        upper.push(u8::MAX);
        let mut query = self
            .connection
            .prepare_cached(
                "SELECT path FROM paths
             WHERE key > ?1 AND key < ?2 AND EXISTS (
                SELECT 1 FROM periods p
                WHERE p.key = paths.key AND p.start <= ?3 AND EXISTS (
                    SELECT 1 FROM snapshots s
                    WHERE s.sequence BETWEEN p.start AND min(coalesce(p.end - 1, ?3), ?3)
                      AND NOT EXISTS (SELECT 1 FROM removed WHERE removed.id = s.id)
                )
             )
             ORDER BY key LIMIT ?4",
            )
            .map_err(sql_error)?;
        let mut rows = query
            .query(params![after, upper, indexed, limit])
            .map_err(sql_error)?;
        let mut paths = Vec::new();
        while let Some(row) = rows.next().map_err(sql_error)? {
            let bytes: Vec<u8> = row.get(0).map_err(sql_error)?;
            let path: RelativePath =
                format::decode("catalog path", &bytes).map_err(|_| invalid_index())?;
            paths.push(path.to_path()?);
        }
        Ok(paths)
    }
}

fn read_state(connection: &Connection) -> rusqlite::Result<State> {
    connection
        .query_row(
            "SELECT indexed, cursor FROM state WHERE singleton = 1",
            [],
            |row| {
                Ok(State {
                    indexed: row.get(0)?,
                    cursor: row.get(1)?,
                })
            },
        )
        .optional()?
        .ok_or(rusqlite::Error::QueryReturnedNoRows)
}

fn path_key(path: &RelativePath) -> Vec<u8> {
    let mut key = Vec::new();
    for name in path.components() {
        for byte in name.ordering_key() {
            key.push((byte >> 4) + 1);
            key.push((byte & 15) + 1);
        }
        key.push(0);
    }
    key
}

fn snapshot_id(id: String) -> Result<SnapshotId, SnapshotError> {
    id.parse().map_err(|_| invalid_index())
}

fn appended(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

fn invalid_index() -> SnapshotError {
    SnapshotError::Catalog("invalid local index".to_owned())
}

fn sql_error(error: rusqlite::Error) -> SnapshotError {
    SnapshotError::Catalog(error.to_string())
}

enum OpenError {
    Corrupt,
    Other(SnapshotError),
}

impl OpenError {
    fn snapshot_error(self) -> SnapshotError {
        match self {
            Self::Corrupt => invalid_index(),
            Self::Other(error) => error,
        }
    }
}

impl From<rusqlite::Error> for OpenError {
    fn from(error: rusqlite::Error) -> Self {
        if matches!(
            error.sqlite_error_code(),
            Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
        ) || matches!(
            error,
            rusqlite::Error::QueryReturnedNoRows | rusqlite::Error::InvalidColumnType(..)
        ) {
            return Self::Corrupt;
        }
        Self::Other(sql_error(error))
    }
}
