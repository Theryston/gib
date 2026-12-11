use std::fs::File;
use std::io;

use super::{CreateOutcome, StorageBackend};

pub(crate) enum OperationLock {
    Local { _file: File },
    Remote(String),
    Busy,
}

enum Slot {
    Active,
    Available(u64),
}

pub(super) async fn acquire(
    storage: &(impl StorageBackend + ?Sized),
    id: &str,
) -> io::Result<OperationLock> {
    loop {
        let Slot::Available(sequence) = latest_slot(storage, id).await? else {
            return Ok(OperationLock::Busy);
        };
        let mut token = [0; 16];
        getrandom::fill(&mut token).map_err(io::Error::other)?;
        let claim = claim_key(id, sequence);
        let release = release_key(id, sequence, token);
        match storage.create_if_absent(&claim, &token).await {
            Ok(CreateOutcome::Created) => return Ok(OperationLock::Remote(release)),
            Ok(CreateOutcome::AlreadyExists) => continue,
            Err(error) => {
                if matches!(read_claim(storage, &claim).await, Ok(Some(owner)) if owner == token) {
                    return Ok(OperationLock::Remote(release));
                }
                // If the create is still in flight, release only this token.
                let _ = release_remote(storage, &release).await;
                return Err(error);
            }
        }
    }
}

pub(super) async fn active(storage: &(impl StorageBackend + ?Sized), id: &str) -> io::Result<bool> {
    Ok(matches!(latest_slot(storage, id).await?, Slot::Active))
}

impl OperationLock {
    pub(crate) async fn release(self, storage: &dyn StorageBackend) -> io::Result<()> {
        if let Self::Remote(key) = self {
            return release_remote(storage, &key).await;
        }
        Ok(())
    }
}

async fn latest_slot(storage: &(impl StorageBackend + ?Sized), id: &str) -> io::Result<Slot> {
    let mut sequence = 1_u64;
    // Each release names its claim and is immutable. A delayed request
    // from an old owner cannot remove or release a successor's claim.
    loop {
        let Some(token) = read_claim(storage, &claim_key(id, sequence)).await? else {
            return Ok(Slot::Available(sequence));
        };
        if !released(storage, &release_key(id, sequence, token)).await? {
            return Ok(Slot::Active);
        }
        sequence = sequence
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Operation ownership slots exhausted"))?;
    }
}

async fn read_claim(
    storage: &(impl StorageBackend + ?Sized),
    key: &str,
) -> io::Result<Option<[u8; 16]>> {
    storage
        .read_prefix(key, 17)
        .await?
        .map(|token| {
            token
                .try_into()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid operation claim"))
        })
        .transpose()
}

async fn released(storage: &(impl StorageBackend + ?Sized), key: &str) -> io::Result<bool> {
    match storage.read_prefix(key, 2).await?.as_deref() {
        Some(b"1") => Ok(true),
        None => Ok(false),
        Some(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid operation release",
        )),
    }
}

async fn release_remote(storage: &(impl StorageBackend + ?Sized), key: &str) -> io::Result<()> {
    match storage.create_if_absent(key, b"1").await {
        Ok(CreateOutcome::Created) => Ok(()),
        previous => {
            if released(storage, key).await? {
                return Ok(());
            }
            Err(previous
                .err()
                .unwrap_or_else(|| io::Error::other("Operation release could not be confirmed")))
        }
    }
}

fn claim_key(id: &str, sequence: u64) -> String {
    format!("operation-locks/{id}/claim-{sequence:020}")
}

fn release_key(id: &str, sequence: u64, token: [u8; 16]) -> String {
    let token = uuid::Uuid::from_bytes(token);
    format!("operation-locks/{id}/release-{sequence:020}-{token}")
}
