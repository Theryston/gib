use std::error::Error;
use std::fmt;
use std::fs;
use std::io::{self, Cursor, Write};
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
        let mut document = self.read_document()?.unwrap_or_default();
        let mut replacement = Value::from(author);
        if let Some(previous) = document.get(AUTHOR).and_then(Item::as_value) {
            *replacement.decor_mut() = previous.decor().clone();
        }
        document[AUTHOR] = Item::Value(replacement);

        self.stage_document(&document)?
            .persist(&self.path)
            .map_err(|error| file_error(&self.path, "write", error.error))?;
        Ok(())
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
        let legacy_path = self.path.with_file_name("config.msgpack");
        if !is_existing_preference_file(&legacy_path)? {
            return Ok(());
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
        match self
            .stage_document(&document)?
            .persist_noclobber(&self.path)
        {
            Ok(_) => Ok(()),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(file_error(&self.path, "write", error.error)),
        }
    }

    fn read_document(&self) -> Result<Option<DocumentMut>, PreferencesError> {
        if !is_existing_preference_file(&self.path)? {
            return Ok(None);
        }

        let contents = fs::read_to_string(&self.path)
            .map_err(|error| file_error(&self.path, "read", error))?;
        contents
            .parse()
            .map(Some)
            .map_err(|error| file_error(&self.path, "parse", error))
    }

    fn stage_document(&self, document: &DocumentMut) -> Result<NamedTempFile, PreferencesError> {
        let directory = self.path.parent().expect("preferences path has a parent");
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
