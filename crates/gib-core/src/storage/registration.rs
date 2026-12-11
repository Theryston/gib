use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{self, Path};

use super::Storage;
#[cfg(feature = "s3")]
use super::s3::{S3Settings, S3Storage};
#[cfg(feature = "webdav")]
use super::webdav::WebDavSettings;

/// The backend settings for a named destination root.
pub enum StorageSettings {
    /// An absolute directory path.
    Local { path: String },
    /// An S3 bucket.
    #[cfg(feature = "s3")]
    S3(S3Settings),
    /// A WebDAV collection and its Basic authentication settings.
    #[cfg(feature = "webdav")]
    WebDav(WebDavSettings),
}

/// Destination settings checked and ready for registration.
pub struct ValidatedStorage(pub(super) StorageSettings);

impl ValidatedStorage {
    /// Resolves and checks an existing directory without modifying it.
    pub fn local(path: &str) -> Result<Self, StorageRegistrationError> {
        Self::local_directory(path, false)
    }

    /// Resolves and, if necessary, creates the directory without initializing a Repository.
    pub fn prepare_local(path: &str) -> Result<Self, StorageRegistrationError> {
        Self::local_directory(path, true)
    }

    fn local_directory(path: &str, create_missing: bool) -> Result<Self, StorageRegistrationError> {
        use StorageRegistrationError::{InvalidLocalPath, LocalAccess};

        if path.is_empty() {
            return Err(InvalidLocalPath);
        }
        let absolute = path::absolute(path).map_err(LocalAccess)?;
        let path = absolute.to_str().ok_or(InvalidLocalPath)?;
        match fs::metadata(&absolute) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(LocalAccess(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    "the destination is not a directory",
                )));
            }
            Err(error) if create_missing && error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(&absolute).map_err(LocalAccess)?;
            }
            Err(error) => return Err(LocalAccess(error)),
        }
        // Resolving "." checks search access even when the directory is empty.
        #[cfg(unix)]
        fs::metadata(absolute.join(".")).map_err(LocalAccess)?;
        fs::read_dir(&absolute)
            .map_err(LocalAccess)?
            .next()
            .transpose()
            .map_err(LocalAccess)?;
        Ok(Self(StorageSettings::Local {
            path: path.to_owned(),
        }))
    }
}

/// A reusable destination root, separate from any one Repository.
pub struct StorageRegistration {
    name: String,
    settings: StorageSettings,
}

impl StorageRegistration {
    /// Loads previously configured settings without contacting the destination.
    pub fn from_config(
        name: &str,
        settings: StorageSettings,
    ) -> Result<Self, StorageRegistrationError> {
        match &settings {
            StorageSettings::Local { path } if !Path::new(path).is_absolute() => {
                return Err(StorageRegistrationError::InvalidConfig(
                    "Local storage needs an absolute path",
                ));
            }
            _ => {}
        }
        Ok(Self {
            name: canonical_storage_name(name)?,
            settings,
        })
    }

    /// Returns the lowercase name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the destination settings.
    pub fn settings(&self) -> &StorageSettings {
        &self.settings
    }

    /// Selects the repository named by a validated portable key.
    pub fn select_repository(
        &self,
        key: &crate::RepositoryKey,
    ) -> Result<Storage, StorageRegistrationError> {
        self.repository_storage(key.as_str())
    }

    /// Selects a single child as a Repository destination without initializing it.
    pub fn repository_storage(&self, child: &str) -> Result<Storage, StorageRegistrationError> {
        let component = Path::new(child);
        if component.file_name() != Some(component.as_os_str()) {
            return Err(StorageRegistrationError::InvalidRepositoryName);
        }
        match &self.settings {
            StorageSettings::Local { path } => {
                let location = Path::new(path).join(component);
                match fs::symlink_metadata(&location) {
                    Ok(metadata) if metadata.is_symlink() => {
                        return Err(StorageRegistrationError::InvalidRepositoryName);
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(StorageRegistrationError::LocalAccess(error)),
                }
                Storage::local(location).map_err(StorageRegistrationError::LocalAccess)
            }
            #[cfg(feature = "s3")]
            StorageSettings::S3(settings) => S3Storage::select(settings, child),
            #[cfg(feature = "webdav")]
            StorageSettings::WebDav(settings) => settings.repository_storage(child),
        }
    }
}

/// Indexes named destinations while preserving their original configuration keys.
pub struct StorageRegistry {
    names: BTreeMap<String, String>,
}

impl StorageRegistry {
    /// Indexes the names supplied by the host's configuration without contacting destinations.
    pub fn new<'a>(
        keys: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, StorageRegistrationError> {
        let mut names = BTreeMap::new();
        for key in keys {
            let name = canonical_storage_name(key)?;
            if names.insert(name, key.to_owned()).is_some() {
                return Err(StorageRegistrationError::InvalidConfig(
                    "storage names must be unique regardless of case",
                ));
            }
        }
        Ok(Self { names })
    }

    /// Resolves a storage name to the host's original configuration key.
    pub fn get(&self, name: &str) -> Result<&str, StorageRegistrationError> {
        let name = canonical_storage_name(name)?;
        self.names
            .get(&name)
            .map(String::as_str)
            .ok_or(StorageRegistrationError::UnknownName(name))
    }

    /// Returns the original configuration keys in canonical name order.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.names.values().map(String::as_str)
    }

    /// Stages an access-validated registration for the host to save.
    ///
    /// Calls the warning hook before staging a replacement and returns the old key for removal.
    ///
    /// ```compile_fail
    /// use gib_core::storage::{StorageRegistry, StorageSettings};
    ///
    /// let mut registry = StorageRegistry::new([]).unwrap();
    /// let unchecked = StorageSettings::Local { path: "/backups".to_owned() };
    /// registry.add("backups", unchecked, |_| {}).unwrap();
    /// ```
    pub fn add(
        &mut self,
        name: &str,
        settings: ValidatedStorage,
        warn_if_replacing: impl FnOnce(&str),
    ) -> Result<(StorageRegistration, Option<String>), StorageRegistrationError> {
        let name = canonical_storage_name(name)?;
        if self.names.contains_key(&name) {
            warn_if_replacing(&name);
        }
        let previous = self.names.insert(name.clone(), name.clone());
        Ok((
            StorageRegistration {
                name,
                settings: settings.0,
            },
            previous,
        ))
    }

    /// Stages a new or edited registration, preserving other registered names.
    /// An edit may change the name. Only the explicitly selected entry can be replaced.
    pub fn save(
        &mut self,
        previous_name: Option<&str>,
        name: &str,
        settings: ValidatedStorage,
    ) -> Result<(StorageRegistration, Option<String>), StorageRegistrationError> {
        let name = canonical_storage_name(name)?;
        let previous_name = previous_name.map(canonical_storage_name).transpose()?;
        if self.names.contains_key(&name) && previous_name.as_ref() != Some(&name) {
            return Err(StorageRegistrationError::NameAlreadyRegistered(name));
        }
        let previous = previous_name
            .as_ref()
            .map(|previous| {
                self.names
                    .remove(previous)
                    .ok_or_else(|| StorageRegistrationError::UnknownName(previous.clone()))
            })
            .transpose()?;
        self.names.insert(name.clone(), name.clone());
        Ok((
            StorageRegistration {
                name,
                settings: settings.0,
            },
            previous,
        ))
    }

    /// Stages removal and returns the original configuration key for the host to delete.
    pub fn remove(&mut self, name: &str) -> Result<String, StorageRegistrationError> {
        if self.names.is_empty() {
            return Err(StorageRegistrationError::NoRegistrations);
        }
        let name = canonical_storage_name(name)?;
        self.names
            .remove(&name)
            .ok_or(StorageRegistrationError::UnknownName(name))
    }
}

/// Validates a storage name and returns its canonical spelling.
pub fn canonical_storage_name(name: &str) -> Result<String, StorageRegistrationError> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(StorageRegistrationError::InvalidName);
    }
    Ok(name.to_ascii_lowercase())
}

/// Invalid storage settings, destination access or a missing registration.
#[derive(Debug)]
#[non_exhaustive]
pub enum StorageRegistrationError {
    InvalidName,
    InvalidRepositoryName,
    InvalidRepositoryKey,
    InvalidLocalPath,
    LocalAccess(io::Error),
    #[cfg(feature = "s3")]
    InvalidS3Settings(&'static str),
    #[cfg(feature = "s3")]
    S3Access(io::Error),
    #[cfg(feature = "webdav")]
    InvalidWebDav(&'static str),
    #[cfg(feature = "webdav")]
    WebDavAccess(io::Error),
    InvalidConfig(&'static str),
    NoRegistrations,
    NameAlreadyRegistered(String),
    UnknownName(String),
}

impl fmt::Display for StorageRegistrationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => formatter.write_str(
                "storage names need at least one ASCII letter, digit, underscore or hyphen and can contain only those characters",
            ),
            Self::InvalidRepositoryName => formatter.write_str("expected a Repository child name"),
            Self::InvalidRepositoryKey => formatter.write_str(
                "repository keys need at least one lowercase ASCII letter, digit, underscore or hyphen and can contain only those characters",
            ),
            Self::InvalidLocalPath => formatter.write_str("expected a nonempty UTF-8 directory path"),
            Self::LocalAccess(error) => write!(formatter, "could not prepare the Local directory: {error}"),
            #[cfg(feature = "s3")]
            Self::S3Access(error) => write!(formatter, "could not read the S3 bucket: {error}"),
            #[cfg(feature = "webdav")]
            Self::WebDavAccess(error) => write!(formatter, "{error}"),
            Self::InvalidConfig(message) => formatter.write_str(message),
            Self::NoRegistrations => formatter.write_str("No storage destinations are registered. Add one with `gib storage add`."),
            Self::NameAlreadyRegistered(name) => write!(formatter, "storage '{name}' is already registered"),
            #[cfg(feature = "s3")]
            Self::InvalidS3Settings(message) => formatter.write_str(message),
            #[cfg(feature = "webdav")]
            Self::InvalidWebDav(message) => formatter.write_str(message),
            Self::UnknownName(name) => write!(formatter, "storage '{name}' is not registered"),
        }
    }
}

impl std::error::Error for StorageRegistrationError {}
