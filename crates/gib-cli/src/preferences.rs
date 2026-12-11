use std::error::Error;
use std::fmt;
use std::fs;
use std::io::{self, Write};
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
        let document = self
            .read_document()?
            .ok_or_else(|| PreferencesError::Missing(self.path.clone()))?;
        let Some(item) = document.get(AUTHOR) else {
            return Ok(None);
        };

        let author = item
            .as_str()
            .ok_or_else(|| self.file_error("read the author in", "expected a TOML string"))?;
        validate_author(author).map_err(|error| self.file_error("read the author in", error))?;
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
            .map_err(|error| self.file_error("write", error.error))?;
        Ok(())
    }

    fn read_document(&self) -> Result<Option<DocumentMut>, PreferencesError> {
        let metadata = match fs::symlink_metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(self.file_error("read", error)),
        };
        // Following an existing symlink here ensures a dangling link is a read failure.
        let metadata = if metadata.is_symlink() {
            fs::metadata(&self.path).map_err(|error| self.file_error("read", error))?
        } else {
            metadata
        };
        if !metadata.is_file() {
            return Err(self.file_error("read", "expected a regular file"));
        }

        let contents =
            fs::read_to_string(&self.path).map_err(|error| self.file_error("read", error))?;
        contents
            .parse()
            .map(Some)
            .map_err(|error| self.file_error("parse", error))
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
        staged.map_err(|error| self.file_error("write", error))
    }

    fn file_error(
        &self,
        action: &'static str,
        cause: impl Into<Box<dyn Error>>,
    ) -> PreferencesError {
        PreferencesError::File {
            action,
            path: self.path.clone(),
            cause: cause.into(),
        }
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
