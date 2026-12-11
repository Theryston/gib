use std::fmt;
use std::io;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::Storage;
use crate::storage::CreateOutcome;

const MARKER_KEY: &str = ".gib-repository";
const MAGIC: &[u8; 8] = b"GIBREPO\0";
const FORMAT_VERSION: u32 = 1;
const ID_SIZE: usize = 16;
const MARKER_SIZE: usize = MAGIC.len() + size_of::<u32>() + ID_SIZE;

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
    storage: Storage,
    id: RepositoryId,
}

impl Repository {
    /// Initializes a repository on `storage`, or opens the existing repository.
    /// Concurrent initializers observe the same repository ID.
    pub async fn init(storage: Storage) -> Result<Self, RepositoryError> {
        if let Some(id) = read_marker(&storage).await? {
            return Ok(Self { storage, id });
        }

        reject_legacy_layout(&storage).await?;

        let mut id_bytes = [0; ID_SIZE];
        getrandom::fill(&mut id_bytes)
            .map_err(|source| RepositoryError::io(&storage, source.into()))?;
        let id = RepositoryId(uuid::Builder::from_random_bytes(id_bytes).into_uuid());

        let mut marker = Vec::with_capacity(MARKER_SIZE);
        marker.extend_from_slice(MAGIC);
        marker.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        marker.extend_from_slice(id.0.as_bytes());

        match storage
            .backend
            .create_if_absent(MARKER_KEY, &marker)
            .await
            .map_err(|source| RepositoryError::io(&storage, source))?
        {
            CreateOutcome::Created => Ok(Self { storage, id }),
            CreateOutcome::AlreadyExists => Self::open(storage).await,
        }
    }

    /// Opens an initialized repository using the configured storage.
    pub async fn open(storage: Storage) -> Result<Self, RepositoryError> {
        let id = read_marker(&storage)
            .await?
            .ok_or_else(|| RepositoryError::NotInitialized {
                location: storage.location().to_owned(),
            })?;
        Ok(Self { storage, id })
    }

    /// Returns a display label for the destination storage.
    pub fn location(&self) -> &str {
        self.storage.location()
    }

    /// Returns the identity recorded at initialization.
    pub fn id(&self) -> RepositoryId {
        self.id
    }
}

async fn read_marker(storage: &Storage) -> Result<Option<RepositoryId>, RepositoryError> {
    let invalid_metadata = || RepositoryError::InvalidMetadata {
        location: storage.location().to_owned(),
    };
    // One extra byte distinguishes a valid marker from one with trailing data.
    let bytes = match storage
        .backend
        .read_prefix(MARKER_KEY, MARKER_SIZE + 1)
        .await
    {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => return Err(invalid_metadata()),
        Err(error) => return Err(RepositoryError::io(storage, error)),
    };

    let (version, id_bytes) = bytes
        .strip_prefix(MAGIC)
        .and_then(|body| body.split_first_chunk::<4>())
        .ok_or_else(invalid_metadata)?;
    let version = u32::from_le_bytes(*version);
    if version != FORMAT_VERSION {
        return Err(RepositoryError::UnsupportedFormat {
            location: storage.location().to_owned(),
            version,
        });
    }

    let id = Uuid::from_slice(id_bytes).map_err(|_| invalid_metadata())?;
    if id.get_version() != Some(uuid::Version::Random) || id.get_variant() != uuid::Variant::RFC4122
    {
        return Err(invalid_metadata());
    }

    Ok(Some(RepositoryId(id)))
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
