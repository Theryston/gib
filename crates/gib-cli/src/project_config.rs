use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use gib_core::{ProjectConfig, ProjectConfigError};
use serde_json::{Map, Value, json};

const PROJECT_FILE: &str = "gib.toml";

pub(crate) fn load(
    working_directory: &Path,
    explicit: Option<&Path>,
    skip: bool,
) -> Result<(ProjectConfig, PathBuf), ConfigError> {
    let selected = if let Some(path) = explicit {
        Some(working_directory.join(path))
    } else if skip {
        None
    } else {
        discover(working_directory)?
    };
    let Some(selected) = selected else {
        return Ok((ProjectConfig::default(), working_directory.to_owned()));
    };
    let resolved = selected
        .canonicalize()
        .map_err(|error| ConfigError::read(&selected, error))?;
    let metadata = fs::metadata(&resolved).map_err(|error| ConfigError::read(&resolved, error))?;
    if !metadata.is_file() {
        return Err(ConfigError::read(
            &resolved,
            io::Error::new(io::ErrorKind::InvalidInput, "expected a regular file"),
        ));
    }
    let contents =
        fs::read_to_string(&resolved).map_err(|error| ConfigError::read(&resolved, error))?;
    let project = ProjectConfig::parse(&contents)
        .map_err(|error| ConfigError::Parse(resolved.clone(), error))?;
    let directory = resolved
        .parent()
        .expect("a resolved configuration file has a parent");
    Ok((project, directory.to_owned()))
}

fn discover(working_directory: &Path) -> Result<Option<PathBuf>, ConfigError> {
    for directory in working_directory.ancestors() {
        let candidate = directory.join(PROJECT_FILE);
        match fs::symlink_metadata(&candidate) {
            Ok(_) => return Ok(Some(candidate)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(ConfigError::read(&candidate, error)),
        }
    }
    Ok(None)
}

pub(crate) enum ConfigError {
    Read(PathBuf, io::Error),
    Parse(PathBuf, ProjectConfigError),
}

impl ConfigError {
    pub(crate) fn add_location(&self, data: &mut Map<String, Value>) {
        let path = match self {
            Self::Read(path, _) => path,
            Self::Parse(path, diagnostic) => {
                if let Some(field) = &diagnostic.field {
                    data.insert("field".to_owned(), json!(field));
                }
                if let Some(line) = diagnostic.line {
                    data.insert("line".to_owned(), json!(line));
                }
                if let Some(column) = diagnostic.column {
                    data.insert("column".to_owned(), json!(column));
                }
                path
            }
        };
        data.insert("path".to_owned(), json!(path.display().to_string()));
    }

    fn read(path: &Path, error: io::Error) -> Self {
        Self::Read(path.to_owned(), error)
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(path, error) => write!(output, "Could not read {}: {error}", path.display()),
            Self::Parse(path, error) => {
                write!(output, "{}", path.display())?;
                if let Some(line) = error.line {
                    write!(output, ":{line}")?;
                    if let Some(column) = error.column {
                        write!(output, ":{column}")?;
                    }
                }
                write!(output, ": {error}")
            }
        }
    }
}
