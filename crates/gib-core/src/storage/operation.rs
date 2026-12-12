use std::fs::File;
use std::io;

use serde::{Deserialize, Serialize};

use super::{CreateOutcome, Storage, StorageBackend};
use crate::encryption::{Encryption, METADATA_OVERHEAD};

pub(crate) enum OperationLock {
    Local { _file: File },
    Remote(String),
    Busy,
}

enum Slot {
    Active,
    Abandoned(String),
    Available(u64),
}

const CLAIM_LIMIT: usize = 512;

#[derive(Deserialize, Serialize)]
struct Claim {
    token: [u8; 16],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    process: Option<ProcessIdentity>,
}

#[derive(Deserialize, Serialize)]
struct ProcessIdentity {
    scope: [u8; 32],
    pid: u32,
}

impl ProcessIdentity {
    #[cfg(target_os = "linux")]
    fn scope(id: &str) -> Option<[u8; 32]> {
        use std::os::unix::fs::MetadataExt;

        use sha2::{Digest, Sha256};

        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        let boot: uuid::Uuid = boot.trim().parse().ok()?;
        let namespace = std::fs::metadata("/proc/self/ns/pid").ok()?;
        let mut digest = Sha256::new();
        digest.update(boot.as_bytes());
        digest.update(namespace.dev().to_le_bytes());
        digest.update(namespace.ino().to_le_bytes());
        // Keep the process scope unlinkable across repository operations.
        digest.update(id.as_bytes());
        Some(digest.finalize().into())
    }

    #[cfg(target_os = "linux")]
    fn current(id: &str) -> Option<Self> {
        Some(Self {
            scope: Self::scope(id)?,
            pid: std::process::id(),
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn current(_id: &str) -> Option<Self> {
        None
    }

    #[cfg(target_os = "linux")]
    fn has_exited(&self, id: &str) -> bool {
        use rustix::{
            io::Errno,
            process::{Pid, test_kill_process},
        };

        if Self::scope(id) != Some(self.scope) {
            return false;
        }
        i32::try_from(self.pid)
            .ok()
            .filter(|pid| *pid > 0)
            .and_then(Pid::from_raw)
            .is_some_and(|pid| test_kill_process(pid) == Err(Errno::SRCH))
    }

    #[cfg(not(target_os = "linux"))]
    fn has_exited(&self, _id: &str) -> bool {
        false
    }
}

pub(super) async fn acquire(
    storage: &(impl StorageBackend + ?Sized),
    id: &str,
    encryption: Option<&Encryption>,
) -> io::Result<OperationLock> {
    // A backup starts with a fresh random ID. The conditional claim protects
    // the first slot even when two callers start with the same ID.
    let mut sequence = 1;
    loop {
        let mut token = [0; 16];
        getrandom::fill(&mut token).map_err(io::Error::other)?;
        let claim = claim_key(id, sequence);
        let release = release_key(id, sequence, token);
        let record = Claim {
            token,
            process: ProcessIdentity::current(id),
        };
        let bytes = serde_json::to_vec(&record).map_err(io::Error::other)?;
        let bytes = encode_owner(&claim, bytes, encryption)?;
        match storage.create_if_absent(&claim, &bytes).await {
            Ok(CreateOutcome::Created) => return Ok(OperationLock::Remote(release)),
            Ok(CreateOutcome::AlreadyExists) => {}
            Err(error) => {
                if matches!(read_claim(storage, &claim, encryption).await, Ok(Some(owner)) if owner.token == token)
                {
                    return Ok(OperationLock::Remote(release));
                }
                // If the create is still in flight, release only this token.
                let _ = release_remote(storage, &release, encryption).await;
                return Err(error);
            }
        }
        sequence = loop {
            match latest_slot(storage, id, encryption).await? {
                Slot::Active => return Ok(OperationLock::Busy),
                Slot::Abandoned(release) => release_remote(storage, &release, encryption).await?,
                Slot::Available(sequence) => break sequence,
            }
        };
    }
}

pub(super) async fn active(
    storage: &(impl StorageBackend + ?Sized),
    id: &str,
    encryption: Option<&Encryption>,
) -> io::Result<bool> {
    Ok(matches!(
        latest_slot(storage, id, encryption).await?,
        Slot::Active
    ))
}

impl OperationLock {
    pub(crate) async fn release(self, storage: &Storage) -> io::Result<()> {
        if let Self::Remote(key) = self {
            return release_remote(
                storage.backend.as_ref(),
                &key,
                storage.encryption.as_deref(),
            )
            .await;
        }
        Ok(())
    }
}

async fn latest_slot(
    storage: &(impl StorageBackend + ?Sized),
    id: &str,
    encryption: Option<&Encryption>,
) -> io::Result<Slot> {
    let mut sequence = 1_u64;
    // Each release names its claim and is immutable. A delayed request
    // from an old owner cannot remove or release a successor's claim.
    loop {
        let Some(claim) = read_claim(storage, &claim_key(id, sequence), encryption).await? else {
            return Ok(Slot::Available(sequence));
        };
        let release = release_key(id, sequence, claim.token);
        if !released(storage, &release, encryption).await? {
            if claim.process.is_some_and(|owner| owner.has_exited(id)) {
                return Ok(Slot::Abandoned(release));
            }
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
    encryption: Option<&Encryption>,
) -> io::Result<Option<Claim>> {
    let Some(mut bytes) = read_owner(storage, key, CLAIM_LIMIT, encryption).await? else {
        return Ok(None);
    };
    let body = decode_owner(key, &mut bytes, CLAIM_LIMIT, encryption)?;
    serde_json::from_slice(body)
        .map(Some)
        .map_err(io::Error::other)
}

async fn released(
    storage: &(impl StorageBackend + ?Sized),
    key: &str,
    encryption: Option<&Encryption>,
) -> io::Result<bool> {
    let Some(mut bytes) = read_owner(storage, key, 1, encryption).await? else {
        return Ok(false);
    };
    if decode_owner(key, &mut bytes, 1, encryption)? == b"1" {
        return Ok(true);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid operation release",
    ))
}

async fn release_remote(
    storage: &(impl StorageBackend + ?Sized),
    key: &str,
    encryption: Option<&Encryption>,
) -> io::Result<()> {
    let bytes = encode_owner(key, vec![b'1'], encryption)?;
    match storage.create_if_absent(key, &bytes).await {
        Ok(CreateOutcome::Created) => Ok(()),
        previous => {
            if released(storage, key, encryption).await? {
                return Ok(());
            }
            Err(previous
                .err()
                .unwrap_or_else(|| io::Error::other("Operation release could not be confirmed")))
        }
    }
}

async fn read_owner(
    storage: &(impl StorageBackend + ?Sized),
    key: &str,
    limit: usize,
    encryption: Option<&Encryption>,
) -> io::Result<Option<Vec<u8>>> {
    let overhead = encryption.map_or(0, |_| METADATA_OVERHEAD);
    storage.read_prefix(key, limit + overhead + 1).await
}

fn encode_owner(key: &str, bytes: Vec<u8>, encryption: Option<&Encryption>) -> io::Result<Vec<u8>> {
    match encryption {
        Some(encryption) => encryption.seal_metadata(key, bytes),
        None => Ok(bytes),
    }
}

fn decode_owner<'a>(
    key: &str,
    bytes: &'a mut [u8],
    limit: usize,
    encryption: Option<&Encryption>,
) -> io::Result<&'a [u8]> {
    match encryption {
        Some(encryption) => encryption.open_metadata(key, bytes, limit),
        None if bytes.len() <= limit => Ok(bytes),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid operation object",
        )),
    }
}

fn claim_key(id: &str, sequence: u64) -> String {
    format!("operation-locks/{id}/claim-{sequence:020}")
}

fn release_key(id: &str, sequence: u64, token: [u8; 16]) -> String {
    let token = uuid::Uuid::from_bytes(token);
    format!("operation-locks/{id}/release-{sequence:020}-{token}")
}
