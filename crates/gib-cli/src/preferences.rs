use std::error::Error;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};

use gib_core::validate_author;
use tempfile::NamedTempFile;
use toml_edit::{DocumentMut, Item, Value};

const AUTHOR: &str = "author";

pub(crate) struct Preferences {
    path: PathBuf,
}

impl Preferences {
    pub(crate) fn discover() -> Result<Self, PreferencesError> {
        let home = std::env::home_dir()
            .filter(|path| path.is_absolute())
            .ok_or(PreferencesError::HomeUnavailable)?;
        Ok(Self {
            path: home.join(".gib/config.toml"),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn author(&self) -> Result<Option<String>, PreferencesError> {
        let document = self.read_or_migrate_document()?;
        let Some(item) = document.get(AUTHOR) else {
            return Ok(None);
        };

        let author = item.as_str().ok_or_else(|| {
            file_error(&self.path, "read the author in", "expected a TOML string")
        })?;
        validate_author(author)
            .map_err(|error| file_error(&self.path, "read the author in", error))?;
        Ok(Some(author.to_owned()))
    }

    pub(crate) fn save_author(&self, author: &str) -> Result<(), PreferencesError> {
        self.edit_document(false, |document| {
            let mut replacement = Value::from(author);
            if let Some(previous) = document.get(AUTHOR).and_then(Item::as_value) {
                *replacement.decor_mut() = previous.decor().clone();
            }
            document[AUTHOR] = Item::Value(replacement);
            Ok(())
        })
    }

    pub(crate) fn edit_document<T, E: From<PreferencesError>>(
        &self,
        include_legacy_author: bool,
        edit: impl FnOnce(&mut DocumentMut) -> Result<T, E>,
    ) -> Result<T, E> {
        let target = self.edit_target()?;
        let directory = target.parent().expect("preferences path has a parent");
        let mut lock_name = OsString::from(".");
        lock_name.push(
            target
                .file_name()
                .expect("preferences path has a file name"),
        );
        lock_name.push(".lock");
        let lock = (|| {
            let lock = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(directory.join(lock_name))?;
            lock.lock()?;
            Ok::<_, io::Error>(lock)
        })()
        .map_err(|error| file_error(&self.path, "lock", error))?;

        if self.edit_target()? != target {
            return Err(file_error(&self.path, "edit", "preferences path changed").into());
        }
        let mut document = match self.read_document_at(&target)? {
            Some(document) => document,
            None if include_legacy_author => self.legacy_document()?.unwrap_or_default(),
            None => DocumentMut::new(),
        };
        let result = edit(&mut document)?;
        self.stage_document(directory, &document)?
            .persist(target)
            .map_err(|error| file_error(&self.path, "write", error.error))?;
        drop(lock);
        Ok(result)
    }

    // Follow an existing symlink before locking and staging so aliases of the
    // same preferences share one lock and are never replaced by an edit.
    fn edit_target(&self) -> Result<PathBuf, PreferencesError> {
        if is_existing_preference_file(&self.path)? {
            return self
                .path
                .canonicalize()
                .map_err(|error| file_error(&self.path, "resolve", error));
        }
        let directory = self.path.parent().expect("preferences path has a parent");
        fs::create_dir_all(directory).map_err(|error| file_error(&self.path, "write", error))?;
        directory
            .canonicalize()
            .map(|directory| {
                directory.join(
                    self.path
                        .file_name()
                        .expect("preferences path has a file name"),
                )
            })
            .map_err(|error| file_error(&self.path, "resolve", error))
    }

    fn read_or_migrate_document(&self) -> Result<DocumentMut, PreferencesError> {
        if let Some(document) = self.read_document()? {
            return Ok(document);
        }

        let migration = self.migrate_legacy_author();
        // A concurrently created TOML takes precedence even if the legacy file failed to load.
        if let Some(document) = self.read_document()? {
            return Ok(document);
        }
        migration?;
        Err(PreferencesError::Missing(self.path.clone()))
    }

    fn migrate_legacy_author(&self) -> Result<(), PreferencesError> {
        let Some(document) = self.legacy_document()? else {
            return Ok(());
        };
        match self
            .stage_document(
                self.path.parent().expect("preferences path has a parent"),
                &document,
            )?
            .persist_noclobber(&self.path)
        {
            Ok(_) => Ok(()),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(file_error(&self.path, "write", error.error)),
        }
    }

    fn legacy_document(&self) -> Result<Option<DocumentMut>, PreferencesError> {
        let legacy_path = self.path.with_file_name("config.msgpack");
        if !is_existing_preference_file(&legacy_path)? {
            return Ok(None);
        }

        let contents =
            fs::read(&legacy_path).map_err(|error| file_error(&legacy_path, "read", error))?;
        // 0.0.47 serialized its configuration as a one-element array containing the author.
        let mut encoded = Cursor::new(&contents);
        let (author,): (String,) = rmp_serde::from_read(&mut encoded)
            .map_err(|error| file_error(&legacy_path, "decode", error))?;
        if encoded.position() != contents.len() as u64 {
            return Err(file_error(
                &legacy_path,
                "decode",
                "unexpected trailing bytes",
            ));
        }
        validate_author(&author)
            .map_err(|error| file_error(&legacy_path, "read the author in", error))?;

        let mut document = DocumentMut::new();
        document[AUTHOR] = Item::Value(Value::from(author));
        Ok(Some(document))
    }

    pub(crate) fn read_document(&self) -> Result<Option<DocumentMut>, PreferencesError> {
        self.read_document_at(&self.path)
    }

    fn read_document_at(&self, path: &Path) -> Result<Option<DocumentMut>, PreferencesError> {
        if !is_existing_preference_file(path)? {
            return Ok(None);
        }

        let mut file = File::open(path).map_err(|error| file_error(&self.path, "read", error))?;
        let mut contents = String::new();
        file.read_to_string(&mut contents)
            .map_err(|error| file_error(&self.path, "read", error))?;
        let document = contents
            .parse()
            .map_err(|_| file_error(&self.path, "parse", "invalid TOML syntax"))?;
        #[cfg(unix)]
        self.check_credential_permissions(&file, &document)?;
        Ok(Some(document))
    }

    #[cfg(unix)]
    fn check_credential_permissions(
        &self,
        file: &File,
        document: &DocumentMut,
    ) -> Result<(), PreferencesError> {
        use std::os::unix::fs::MetadataExt;

        if !crate::storage_preferences::contains_credentials(document) {
            return Ok(());
        }
        let metadata = file
            .metadata()
            .map_err(|error| file_error(&self.path, "inspect", error))?;
        if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o077 != 0 {
            return Err(file_error(
                &self.path,
                "read",
                "storage credentials require a file owned by your user with owner-only permissions (chmod 600)",
            ));
        }
        Ok(())
    }

    fn stage_document(
        &self,
        directory: &Path,
        document: &DocumentMut,
    ) -> Result<NamedTempFile, PreferencesError> {
        let staged = (|| {
            fs::create_dir_all(directory)?;
            let mut file = NamedTempFile::new_in(directory)?;
            file.write_all(document.to_string().as_bytes())?;
            file.as_file().sync_all()?;
            Ok::<_, io::Error>(file)
        })();
        staged.map_err(|error| file_error(&self.path, "write", error))
    }
}

fn is_existing_preference_file(path: &Path) -> Result<bool, PreferencesError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(file_error(path, "read", error)),
    };
    // Following an existing symlink here ensures a dangling link is a read failure.
    let metadata = if metadata.is_symlink() {
        fs::metadata(path).map_err(|error| file_error(path, "read", error))?
    } else {
        metadata
    };
    if !metadata.is_file() {
        return Err(file_error(path, "read", "expected a regular file"));
    }
    Ok(true)
}

fn file_error(
    path: &Path,
    action: &'static str,
    cause: impl Into<Box<dyn Error>>,
) -> PreferencesError {
    PreferencesError::File {
        action,
        path: path.to_owned(),
        cause: cause.into(),
    }
}

#[derive(Debug)]
pub(crate) enum PreferencesError {
    HomeUnavailable,
    Missing(PathBuf),
    File {
        action: &'static str,
        path: PathBuf,
        cause: Box<dyn Error>,
    },
}

impl fmt::Display for PreferencesError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HomeUnavailable => {
                formatter.write_str("Could not locate the user's home directory")
            }
            Self::Missing(path) => write!(
                formatter,
                "No author preferences found at {}. Set your author with gib config --author.",
                path.display()
            ),
            Self::File {
                action,
                path,
                cause,
            } => write!(formatter, "Could not {action} {}: {cause}", path.display()),
        }
    }
}
