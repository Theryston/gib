use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{self, Path};

use toml_edit::{DocumentMut, Item, Table, TableLike, value};

use super::{Storage, WebDavSettings};

const REGISTRY: &str = "storage";

/// The backend settings for a named destination root.
pub enum StorageSettings {
    /// An absolute directory path.
    Local { path: String },
    /// A WebDAV collection and its Basic authentication settings.
    WebDav(WebDavSettings),
}

impl StorageSettings {
    /// Resolves and reads a directory without creating or opening a Repository.
    pub fn local(path: &str) -> Result<Self, StorageRegistrationError> {
        use StorageRegistrationError::{InvalidLocalPath, LocalAccess};

        if path.is_empty() {
            return Err(InvalidLocalPath);
        }
        let absolute = path::absolute(path).map_err(LocalAccess)?;
        let path = absolute.to_str().ok_or(InvalidLocalPath)?;
        fs::read_dir(&absolute)
            .map_err(LocalAccess)?
            .next()
            .transpose()
            .map_err(LocalAccess)?;
        Ok(Self::Local {
            path: path.to_owned(),
        })
    }

    /// Verifies read access to the collection without modifying it.
    pub async fn webdav(settings: WebDavSettings) -> Result<Self, StorageRegistrationError> {
        settings
            .validate_access()
            .await
            .map_err(StorageRegistrationError::WebDavAccess)?;
        Ok(Self::WebDav(settings))
    }

    fn from_table(table: &dyn TableLike) -> Result<Self, StorageRegistrationError> {
        use StorageRegistrationError::InvalidConfig;

        match table.get("type").and_then(Item::as_str) {
            Some("local") => {
                let path = table
                    .get("path")
                    .and_then(Item::as_str)
                    .filter(|path| Path::new(path).is_absolute())
                    .ok_or(InvalidConfig("Local storage needs an absolute path"))?;
                Ok(Self::Local {
                    path: path.to_owned(),
                })
            }
            Some("webdav") => {
                let field = |name| {
                    table.get(name).and_then(Item::as_str).ok_or(InvalidConfig(
                        "WebDAV storage needs a URL, username and password",
                    ))
                };
                WebDavSettings::new(field("url")?, field("username")?, field("password")?)
                    .map(Self::WebDav)
            }
            _ => Err(InvalidConfig("storage needs a supported backend type")),
        }
    }

    fn into_table(self) -> Table {
        let mut table = Table::new();
        match self {
            Self::Local { path } => {
                table["type"] = value("local");
                table["path"] = value(path);
            }
            Self::WebDav(settings) => {
                table["type"] = value("webdav");
                table["url"] = value(settings.url());
                table["username"] = value(settings.username);
                table["password"] = value(settings.password);
            }
        }
        table
    }
}

/// A reusable destination root, separate from any one Repository.
pub struct StorageRegistration {
    name: String,
    settings: StorageSettings,
}

impl StorageRegistration {
    /// Binds the settings to a canonical storage name.
    pub fn new(name: &str, settings: StorageSettings) -> Result<Self, StorageRegistrationError> {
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

    /// Selects a single child as a Repository destination without initializing it.
    pub fn repository_storage(&self, child: &str) -> Result<Storage, StorageRegistrationError> {
        let child_path = Path::new(child);
        if child_path.file_name() != Some(child_path.as_os_str()) {
            return Err(StorageRegistrationError::InvalidRepositoryName);
        }
        match &self.settings {
            StorageSettings::Local { path } => {
                let location = Path::new(path).join(child_path);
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
            StorageSettings::WebDav(settings) => settings.repository_storage(child),
        }
    }
}

/// Reads and stages named destinations in a caller-supplied general TOML document.
pub struct StorageRegistry<'a> {
    document: &'a mut DocumentMut,
}

impl<'a> StorageRegistry<'a> {
    /// Uses the supplied document without discovering or writing a file.
    pub fn new(document: &'a mut DocumentMut) -> Self {
        Self { document }
    }

    /// Resolves a configured name without contacting the destination.
    pub fn get(&self, name: &str) -> Result<StorageRegistration, StorageRegistrationError> {
        let name = canonical_storage_name(name)?;
        let key = self
            .keys()?
            .remove(&name)
            .ok_or_else(|| StorageRegistrationError::UnknownName(name.clone()))?;
        self.registration(name, &key)
    }

    /// Stages a validated registration. Calls the warning hook before replacing an existing name.
    pub fn add(
        &mut self,
        registration: StorageRegistration,
        warn_if_replacing: impl FnOnce(&str),
    ) -> Result<(), StorageRegistrationError> {
        let name = &registration.name;
        let previous = self.keys()?.remove(name);
        if previous.is_some() {
            warn_if_replacing(name);
        }

        if self.document.get(REGISTRY).is_none() {
            self.document[REGISTRY] = Item::Table(Table::new());
        }
        let registry = self.registry_mut();
        if let Some(previous) = previous {
            registry.remove(&previous);
        }
        registry.insert(name, Item::Table(registration.settings.into_table()));
        Ok(())
    }

    /// Returns configured destinations in canonical name order, without contacting their roots.
    pub fn list(&self) -> Result<Vec<StorageRegistration>, StorageRegistrationError> {
        self.keys()?
            .into_iter()
            .map(|(name, key)| self.registration(name, &key))
            .collect()
    }

    /// Stages removal of a configured name without contacting its destination.
    pub fn remove(&mut self, name: &str) -> Result<(), StorageRegistrationError> {
        let name = canonical_storage_name(name)?;
        let key = self
            .keys()?
            .remove(&name)
            .ok_or(StorageRegistrationError::UnknownName(name))?;
        let registry = self.registry_mut();
        registry.remove(&key);
        if registry.is_empty() {
            self.document.remove(REGISTRY);
        }
        Ok(())
    }

    fn keys(&self) -> Result<BTreeMap<String, String>, StorageRegistrationError> {
        let Some(registry) = self.document.get(REGISTRY) else {
            return Ok(BTreeMap::new());
        };
        let table = registry
            .as_table_like()
            .ok_or(StorageRegistrationError::InvalidConfig(
                "expected a storage table",
            ))?;
        let mut names = BTreeMap::new();
        for (key, _) in table.iter() {
            let name = canonical_storage_name(key)?;
            if names.insert(name, key.to_owned()).is_some() {
                return Err(StorageRegistrationError::InvalidConfig(
                    "storage names must be unique regardless of case",
                ));
            }
        }
        Ok(names)
    }

    fn registration(
        &self,
        name: String,
        key: &str,
    ) -> Result<StorageRegistration, StorageRegistrationError> {
        let table = self.document[REGISTRY][key].as_table_like().ok_or(
            StorageRegistrationError::InvalidConfig("expected a storage entry table"),
        )?;
        let settings = StorageSettings::from_table(table)?;
        Ok(StorageRegistration { name, settings })
    }

    fn registry_mut(&mut self) -> &mut dyn TableLike {
        self.document[REGISTRY]
            .as_table_like_mut()
            .expect("registry table already checked")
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
    InvalidLocalPath,
    LocalAccess(io::Error),
    InvalidWebDav(&'static str),
    WebDavAccess(io::Error),
    InvalidConfig(&'static str),
    UnknownName(String),
}

impl fmt::Display for StorageRegistrationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => formatter.write_str(
                "storage names need at least one ASCII letter, digit, underscore or hyphen and can contain only those characters",
            ),
            Self::InvalidRepositoryName => formatter.write_str("expected a Repository child name"),
            Self::InvalidLocalPath => formatter.write_str("expected a nonempty UTF-8 directory path"),
            Self::LocalAccess(error) => write!(formatter, "could not read the Local directory: {error}"),
            Self::InvalidWebDav(message) | Self::InvalidConfig(message) => formatter.write_str(message),
            Self::WebDavAccess(error) => write!(formatter, "{error}"),
            Self::UnknownName(name) => write!(formatter, "storage '{name}' is not registered"),
        }
    }
}

impl std::error::Error for StorageRegistrationError {}
