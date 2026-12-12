use std::fmt;
use std::io;
use std::str::FromStr;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::encryption::{self, Encryption};
use crate::storage::CreateOutcome;
use crate::{RepositoryAccess, Storage};

const MARKER_KEY: &str = ".gib-repository";
const MAGIC: &[u8; 8] = b"GIBREPO\0";
const FORMAT_VERSION: u32 = 2;
const LEGACY_MARKER_VERSION: u32 = 1;
const POLICY_KEY: &str = ".gib-protection";
const CLEAR: u8 = 0;
const ENCRYPTED: u8 = 1;
const ID_SIZE: usize = 16;
const MARKER_SIZE: usize = MAGIC.len() + size_of::<u32>() + ID_SIZE;
const HEADER_SIZE: usize = MARKER_SIZE + 1;
const MARKER_LIMIT: usize = HEADER_SIZE + encryption::ENVELOPE_SIZE + 1;

/// The observed protection policy of a repository location.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RepositoryProtection {
    /// The location can still choose its first backup policy.
    Uninitialized,
    /// The location already contains clear metadata.
    Clear,
    /// The location requires credentials.
    Encrypted,
}

/// The persistent identity of a repository.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RepositoryId(Uuid);

impl fmt::Display for RepositoryId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// A portable name selecting one repository within a storage root.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct RepositoryKey(String);

impl RepositoryKey {
    /// Returns the validated key.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for RepositoryKey {
    type Err = crate::storage::StorageRegistrationError;

    fn from_str(key: &str) -> Result<Self, Self::Err> {
        if key.is_empty()
            || !key
                .bytes()
                .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
        {
            return Err(Self::Err::InvalidRepositoryKey);
        }
        Ok(Self(key.to_owned()))
    }
}

/// A repository opened on a configured destination storage.
#[derive(Clone, Debug)]
pub struct Repository {
    pub(crate) storage: Storage,
    id: RepositoryId,
}

pub(crate) enum RepositoryInit {
    Open(Repository),
    Create { key: &'static str, id: RepositoryId },
}

impl Repository {
    /// Initializes a clear repository or opens an existing clear repository.
    pub async fn init(storage: Storage) -> Result<Self, RepositoryError> {
        Self::init_with_access(storage, &RepositoryAccess::default()).await
    }

    /// Initializes a repository with an explicit protection policy or unlocks
    /// the existing repository. Concurrent initializers use the winning policy.
    pub async fn init_with_access(
        storage: Storage,
        access: &RepositoryAccess,
    ) -> Result<Self, RepositoryError> {
        let prepared = Self::prepare_init(&storage, access).await?;
        Self::finish_init(storage, access, prepared).await
    }

    /// Validates the current repository and any supplied password without writing.
    pub(crate) async fn prepare_init(
        storage: &Storage,
        access: &RepositoryAccess,
    ) -> Result<RepositoryInit, RepositoryError> {
        let marker = read_marker(storage, MARKER_KEY).await?;
        let (key, id) = match marker {
            Some(marker) if !marker.is_legacy() => {
                if !marker.encrypted() {
                    require_clear(storage, access)?;
                    has_legacy_data(storage).await?;
                }
                return marker
                    .open(storage.clone(), access)
                    .await
                    .map(RepositoryInit::Open);
            }
            Some(marker) => {
                if let Some(policy) = read_policy(storage, marker.id).await? {
                    if !policy.encrypted() {
                        require_clear(storage, access)?;
                        has_legacy_data(storage).await?;
                    }
                    return policy
                        .open(storage.clone(), access)
                        .await
                        .map(RepositoryInit::Open);
                }
                if has_legacy_data(storage).await? {
                    return marker
                        .open(storage.clone(), access)
                        .await
                        .map(RepositoryInit::Open);
                }
                (POLICY_KEY, marker.id)
            }
            None => {
                reject_legacy_layout(storage).await?;
                let mut id_bytes = [0; ID_SIZE];
                getrandom::fill(&mut id_bytes)
                    .map_err(|source| RepositoryError::io(storage, source.into()))?;
                (
                    MARKER_KEY,
                    RepositoryId(uuid::Builder::from_random_bytes(id_bytes).into_uuid()),
                )
            }
        };
        Ok(RepositoryInit::Create { key, id })
    }

    pub(crate) async fn finish_init(
        storage: Storage,
        access: &RepositoryAccess,
        prepared: RepositoryInit,
    ) -> Result<Self, RepositoryError> {
        let (key, id) = match prepared {
            RepositoryInit::Open(repository) => return Ok(repository),
            RepositoryInit::Create { key, id } => (key, id),
        };
        let encrypted = access.create_encrypted;
        let mut bytes = Vec::with_capacity(HEADER_SIZE + encryption::ENVELOPE_SIZE);
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        bytes.extend_from_slice(id.0.as_bytes());
        bytes.push(if encrypted { ENCRYPTED } else { CLEAR });
        let encryption = if encrypted {
            let password = checked_password(&storage, access)?;
            let header = bytes.clone();
            let (envelope, encryption) = tokio::task::spawn_blocking(move || {
                encryption::create_envelope(&password, &header)
            })
            .await
            .map_err(|error| RepositoryError::io(&storage, error.into()))?
            .map_err(|source| RepositoryError::io(&storage, source))?;
            bytes.extend_from_slice(&envelope);
            Some(Arc::new(encryption))
        } else {
            require_clear(&storage, access)?;
            None
        };
        match storage
            .backend
            .create_if_absent(key, &bytes)
            .await
            .map_err(|source| RepositoryError::io(&storage, source))?
        {
            CreateOutcome::Created => Ok(Self::new(storage, id, encryption)),
            CreateOutcome::AlreadyExists => Self::open_with_access(storage, access).await,
        }
    }

    /// Opens an initialized clear repository using the configured storage.
    pub async fn open(storage: Storage) -> Result<Self, RepositoryError> {
        Self::open_with_access(storage, &RepositoryAccess::default()).await
    }

    /// Opens an existing repository and unlocks its key for this session.
    pub async fn open_with_access(
        storage: Storage,
        access: &RepositoryAccess,
    ) -> Result<Self, RepositoryError> {
        let marker = read_marker(&storage, MARKER_KEY).await?.ok_or_else(|| {
            RepositoryError::NotInitialized {
                location: storage.location().to_owned(),
            }
        })?;
        if marker.is_legacy() {
            if let Some(policy) = read_policy(&storage, marker.id).await? {
                return policy.open(storage, access).await;
            }
            has_legacy_data(&storage).await?;
        }
        marker.open(storage, access).await
    }

    /// Inspects the bootstrap without unlocking or writing repository data.
    pub async fn protection(storage: &Storage) -> Result<RepositoryProtection, RepositoryError> {
        let Some(marker) = read_marker(storage, MARKER_KEY).await? else {
            reject_legacy_layout(storage).await?;
            return Ok(RepositoryProtection::Uninitialized);
        };
        let marker = if marker.is_legacy() {
            let Some(policy) = read_policy(storage, marker.id).await? else {
                return Ok(if has_legacy_data(storage).await? {
                    RepositoryProtection::Clear
                } else {
                    RepositoryProtection::Uninitialized
                });
            };
            policy
        } else {
            marker
        };
        Ok(if marker.encrypted() {
            RepositoryProtection::Encrypted
        } else {
            RepositoryProtection::Clear
        })
    }

    fn new(mut storage: Storage, id: RepositoryId, encryption: Option<Arc<Encryption>>) -> Self {
        storage.encryption = encryption;
        Self { storage, id }
    }

    /// Returns a display label for the destination storage.
    pub fn location(&self) -> &str {
        self.storage.location()
    }

    /// Returns the identity recorded at initialization.
    pub fn id(&self) -> RepositoryId {
        self.id
    }

    /// Indicates whether repository data is encrypted.
    pub fn is_encrypted(&self) -> bool {
        self.storage.encryption.is_some()
    }
}

struct Marker {
    id: RepositoryId,
    bytes: Vec<u8>,
}

impl Marker {
    fn is_legacy(&self) -> bool {
        self.bytes.len() == MARKER_SIZE
    }

    fn encrypted(&self) -> bool {
        self.bytes.get(MARKER_SIZE) == Some(&ENCRYPTED)
    }

    async fn open(
        self,
        storage: Storage,
        access: &RepositoryAccess,
    ) -> Result<Repository, RepositoryError> {
        let encryption = if self.encrypted() {
            let password = checked_password(&storage, access)?;
            let bytes = self.bytes;
            let key = tokio::task::spawn_blocking(move || {
                let (header, envelope) = bytes.split_at(HEADER_SIZE);
                encryption::unlock(&password, header, envelope)
            })
            .await
            .map_err(|error| RepositoryError::io(&storage, error.into()))?
            .map_err(|error| {
                if error.kind() == io::ErrorKind::InvalidData {
                    RepositoryError::AuthenticationFailed {
                        location: storage.location().to_owned(),
                    }
                } else {
                    RepositoryError::io(&storage, error)
                }
            })?;
            Some(Arc::new(key))
        } else {
            require_clear(&storage, access)?;
            None
        };
        Ok(Repository::new(storage, self.id, encryption))
    }
}

fn require_clear(storage: &Storage, access: &RepositoryAccess) -> Result<(), RepositoryError> {
    if access.create_encrypted || access.password.is_some() {
        return Err(RepositoryError::ProtectionConflict {
            location: storage.location().to_owned(),
        });
    }
    Ok(())
}

fn checked_password(
    storage: &Storage,
    access: &RepositoryAccess,
) -> Result<Arc<zeroize::Zeroizing<Vec<u8>>>, RepositoryError> {
    let location = || storage.location().to_owned();
    match access.passphrase() {
        Some(password)
            if !password.is_empty() && password.len() <= RepositoryAccess::MAX_PASSWORD_BYTES =>
        {
            Ok(Arc::clone(
                access.password.as_ref().expect("password is present"),
            ))
        }
        Some(_) => Err(RepositoryError::InvalidPassword {
            location: location(),
        }),
        None => Err(RepositoryError::PasswordRequired {
            location: location(),
        }),
    }
}

async fn read_policy(
    storage: &Storage,
    id: RepositoryId,
) -> Result<Option<Marker>, RepositoryError> {
    let policy = read_marker(storage, POLICY_KEY).await?;
    if policy
        .as_ref()
        .is_some_and(|policy| policy.id != id || policy.is_legacy())
    {
        return Err(invalid_metadata(storage));
    }
    Ok(policy)
}

async fn read_marker(storage: &Storage, key: &str) -> Result<Option<Marker>, RepositoryError> {
    let invalid = || invalid_metadata(storage);
    let bytes = match storage.backend.read_prefix(key, MARKER_LIMIT).await {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => return Err(invalid()),
        Err(error) => return Err(RepositoryError::io(storage, error)),
    };
    let (version, body) = bytes
        .strip_prefix(MAGIC)
        .and_then(|body| body.split_first_chunk::<4>())
        .ok_or_else(invalid)?;
    let version = u32::from_le_bytes(*version);
    if !matches!(version, LEGACY_MARKER_VERSION | FORMAT_VERSION) {
        return Err(RepositoryError::UnsupportedFormat {
            location: storage.location().to_owned(),
            version,
        });
    }
    let (id, policy) = body.split_first_chunk::<ID_SIZE>().ok_or_else(invalid)?;
    let id = Uuid::from_bytes(*id);
    if id.get_version() != Some(uuid::Version::Random) || id.get_variant() != uuid::Variant::RFC4122
    {
        return Err(invalid());
    }
    match (version, policy) {
        (LEGACY_MARKER_VERSION, []) | (FORMAT_VERSION, [CLEAR]) => {}
        (FORMAT_VERSION, [ENCRYPTED, envelope @ ..]) if encryption::valid_envelope(envelope) => {}
        _ => return Err(invalid()),
    }
    Ok(Some(Marker {
        id: RepositoryId(id),
        bytes,
    }))
}

fn invalid_metadata(storage: &Storage) -> RepositoryError {
    RepositoryError::InvalidMetadata {
        location: storage.location().to_owned(),
    }
}

async fn has_legacy_data(storage: &Storage) -> Result<bool, RepositoryError> {
    if !storage.backend.supports_snapshot_publication() {
        return Ok(false);
    }
    if let Some(bytes) = storage
        .backend
        .read_prefix(
            "generation-00000000000000000001",
            encryption::METADATA_MAGIC.len(),
        )
        .await
        .map_err(|source| RepositoryError::io(storage, source))?
    {
        if bytes.starts_with(encryption::METADATA_MAGIC) {
            return Err(invalid_metadata(storage));
        }
        return Ok(true);
    }
    let keys = storage
        .backend
        .list_keys("pending/")
        .await
        .map_err(|source| RepositoryError::io(storage, source))?;
    let mut found = false;
    for key in keys {
        if key
            .strip_prefix("pending/")
            .and_then(|id| id.parse::<crate::BackupOperationId>().ok())
            .is_none()
        {
            continue;
        }
        if let Some(bytes) = storage
            .backend
            .read_prefix(&key, encryption::METADATA_MAGIC.len())
            .await
            .map_err(|source| RepositoryError::io(storage, source))?
        {
            if bytes.starts_with(encryption::METADATA_MAGIC) {
                return Err(invalid_metadata(storage));
            }
            found = true;
        }
    }
    Ok(found)
}

async fn reject_legacy_layout(storage: &Storage) -> Result<(), RepositoryError> {
    // These are specific to a saved 0.0.47 repository, whereas a directory
    // called "backups" on its own may contain unrelated user data.
    for key in ["indexes/backups", "indexes/chunks"] {
        match storage.backend.read_prefix(key, 1).await {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => return Ok(()),
            Err(error) => return Err(RepositoryError::io(storage, error)),
        }
    }
    Err(RepositoryError::Legacy {
        location: storage.location().to_owned(),
    })
}

/// An error while initializing or opening a repository.
#[derive(Debug)]
#[non_exhaustive]
pub enum RepositoryError {
    /// The configured storage has no repository marker.
    NotInitialized { location: String },
    /// This location contains a legacy repository that needs migration.
    Legacy { location: String },
    /// The repository marker is malformed.
    InvalidMetadata { location: String },
    /// The repository marker requires a different format reader.
    UnsupportedFormat { location: String, version: u32 },
    /// The repository policy conflicts with the requested access.
    ProtectionConflict { location: String },
    /// Opening or creating the repository requires a password.
    PasswordRequired { location: String },
    /// The supplied password has an invalid length.
    InvalidPassword { location: String },
    /// The password or the authenticated key envelope is invalid.
    AuthenticationFailed { location: String },
    /// A storage operation or repository setup failed.
    Io { location: String, source: io::Error },
}

impl RepositoryError {
    fn io(storage: &Storage, source: io::Error) -> Self {
        Self::Io {
            location: storage.location().to_owned(),
            source,
        }
    }
}

impl fmt::Display for RepositoryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInitialized { location } => {
                write!(formatter, "No Gib repository at {location}")
            }
            Self::Legacy { location } => write!(
                formatter,
                "Legacy Gib repository at {location}. Use 'gib migrate' to import its history to a separate destination."
            ),
            Self::InvalidMetadata { location } => write!(
                formatter,
                "Invalid Gib repository metadata at {location}. To import a legacy repository to a separate destination, use 'gib migrate'."
            ),
            Self::UnsupportedFormat { location, version } => write!(
                formatter,
                "Unsupported Gib repository format {version} at {location}. To import a legacy repository to a separate destination, use 'gib migrate'.",
            ),
            Self::ProtectionConflict { location } => write!(
                formatter,
                "Clear repository policy at {location} does not accept a password or --encrypt"
            ),
            Self::PasswordRequired { location } => write!(
                formatter,
                "A repository password is required at {location}. Supply --password-file <PATH> or --password-file -."
            ),
            Self::InvalidPassword { location } => write!(
                formatter,
                "Repository passwords must contain 1 to {} bytes at {location}",
                RepositoryAccess::MAX_PASSWORD_BYTES
            ),
            Self::AuthenticationFailed { location } => write!(
                formatter,
                "Could not authenticate the repository key at {location}. Check the password and repository metadata."
            ),
            Self::Io { location, source } => write!(formatter, "{location}: {source}"),
        }
    }
}

impl std::error::Error for RepositoryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;
