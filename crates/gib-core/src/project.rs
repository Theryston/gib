use std::collections::BTreeSet;
use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};

use toml_edit::{Document, Item};

use crate::storage::{StorageRegistrationError, canonical_storage_name};
use crate::{BackupExclusion, BackupSize, BackupTuning, BackupTuningOverrides, RepositoryKey};

/// The backup settings supplied by an invocation before applying project defaults.
#[derive(Debug, Default)]
pub struct BackupOverrides {
    pub storage: Option<String>,
    pub key: Option<RepositoryKey>,
    pub source: Option<PathBuf>,
    pub message: Option<String>,
    pub exclusions: BTreeSet<BackupExclusion>,
    pub tuning: BackupTuningOverrides,
}

/// Backup settings resolved without reading the environment or prompting.
#[derive(Debug)]
pub struct BackupSelection {
    pub storage: Option<String>,
    pub key: Option<RepositoryKey>,
    pub source: PathBuf,
    pub message: Option<String>,
    pub exclusions: BTreeSet<BackupExclusion>,
    pub tuning: BackupTuning,
}

/// A validated version 1 project configuration.
#[derive(Debug, Default)]
pub struct ProjectConfig {
    storage: Option<String>,
    key: Option<RepositoryKey>,
    source: Option<PathBuf>,
    restore_target: Option<PathBuf>,
    message: Option<String>,
    exclusions: BTreeSet<BackupExclusion>,
    tuning: BackupTuningOverrides,
}

impl ProjectConfig {
    /// Parses project configuration from caller-supplied TOML.
    pub fn parse(contents: &str) -> Result<Self, ProjectConfigError> {
        let document = Document::parse(contents).map_err(|error| {
            ProjectConfigError::new(contents, None, error.span(), error.message())
        })?;
        let mut project = Self::default();
        for (table, item) in document.iter() {
            if table == "version" {
                if item.as_integer() != Some(1) {
                    return Err(invalid(contents, table, item, "expected project version 1"));
                }
                continue;
            }
            if !matches!(table, "repository" | "backup" | "live" | "restore") {
                return Err(invalid(
                    contents,
                    table,
                    item,
                    "unknown project table or field",
                ));
            }
            let fields = item
                .as_table_like()
                .ok_or_else(|| invalid(contents, table, item, "expected a table"))?;
            for (field, item) in fields.iter() {
                let name = format!("{table}.{field}");
                let invalid = |reason| invalid(contents, &name, item, reason);
                match (table, field) {
                    ("repository", "storage") => {
                        let value = item
                            .as_str()
                            .ok_or_else(|| invalid("expected a storage name"))?;
                        project.storage =
                            Some(canonical_storage_name(value).map_err(|_| {
                                invalid("expected a valid registered storage name")
                            })?);
                    }
                    ("repository", "key") => {
                        let value = item
                            .as_str()
                            .ok_or_else(|| invalid("expected a repository key"))?;
                        project.key = Some(value.parse().map_err(|_| {
                            invalid("expected lowercase ASCII letters, digits, '_' or '-'")
                        })?);
                    }
                    ("backup", "root_path") => {
                        project.source = Some(
                            path(item)
                                .ok_or_else(|| invalid("expected a non-empty path string"))?,
                        );
                    }
                    ("backup", "comment" | "message") => {
                        if project.message.is_some() {
                            return Err(invalid(
                                "set only one of backup.comment and backup.message",
                            ));
                        }
                        project.message = Some(
                            item.as_str()
                                .ok_or_else(|| invalid("expected a comment string"))?
                                .to_owned(),
                        );
                    }
                    ("backup", "ignore") => {
                        let array = item
                            .as_array()
                            .ok_or_else(|| invalid("expected an array of literal names"))?;
                        for (index, item) in array.iter().enumerate() {
                            let exclusion = item
                                .as_str()
                                .and_then(|name| name.parse().ok())
                                .ok_or_else(|| {
                                    ProjectConfigError::new(
                                        contents,
                                        Some(format!("{name}[{index}]")),
                                        item.span(),
                                        "expected a literal name without any path separators",
                                    )
                                })?;
                            project.exclusions.insert(exclusion);
                        }
                    }
                    ("live", "message") => {
                        item.as_str()
                            .ok_or_else(|| invalid("expected a message string"))?;
                    }
                    ("restore", "target_path") => {
                        project.restore_target = Some(
                            path(item)
                                .ok_or_else(|| invalid("expected a non-empty path string"))?,
                        );
                    }
                    ("backup", "compress") => {
                        project.tuning.compress = Some(
                            item.as_integer()
                                .and_then(|value| i32::try_from(value).ok())
                                .filter(|value| (0..=22).contains(value))
                                .ok_or_else(|| {
                                    invalid("expected an integer compression level from 0 to 22")
                                })?,
                        );
                    }
                    ("backup", "concurrency") => {
                        project.tuning.concurrency = Some(
                            positive_integer(item)
                                .and_then(|value| usize::try_from(value).ok())
                                .ok_or_else(|| {
                                    invalid("expected a supported positive worker count")
                                })?,
                        );
                    }
                    ("live", "debounce_ms" | "poll_ms") => {
                        positive_integer(item)
                            .ok_or_else(|| invalid("expected positive integer milliseconds"))?;
                    }
                    ("backup", "chunk_size") => {
                        project.tuning.chunk_size = Some(
                            byte_size(item)
                                .filter(|&value| value <= BackupTuning::MAX_CHUNK_TARGET)
                                .ok_or_else(|| {
                                    invalid("expected a positive chunk target up to 8 MiB")
                                })?,
                        );
                    }
                    ("backup", "memory_budget") => {
                        project.tuning.memory_budget =
                            Some(byte_size(item).ok_or_else(|| {
                                invalid("expected a supported positive byte size")
                            })?);
                    }
                    _ => return Err(invalid("unknown project field")),
                }
            }
        }
        Ok(project)
    }

    /// The default registered storage, if configured.
    pub fn storage(&self) -> Option<&str> {
        self.storage.as_deref()
    }

    /// The default repository key, if configured.
    pub fn key(&self) -> Option<&RepositoryKey> {
        self.key.as_ref()
    }

    /// Selects an explicit key, project key, or the invoking directory's lowercase name.
    pub fn resolve_repository_key(
        &self,
        key: Option<&RepositoryKey>,
        working_directory: &Path,
    ) -> Option<RepositoryKey> {
        key.or(self.key()).cloned().or_else(|| {
            working_directory
                .file_name()?
                .to_str()?
                .to_ascii_lowercase()
                .parse()
                .ok()
        })
    }

    /// Resolves the default restore target relative to the selected project's directory.
    pub fn restore_target(&self, project_directory: &Path) -> Option<PathBuf> {
        self.restore_target
            .as_ref()
            .map(|path| project_directory.join(path))
    }

    /// Resolves backup options relative to the supplied invocation and project directories.
    pub fn resolve_backup(
        self,
        working_directory: &Path,
        project_directory: &Path,
        overrides: BackupOverrides,
    ) -> Result<BackupSelection, StorageRegistrationError> {
        let storage = overrides
            .storage
            .as_deref()
            .map(canonical_storage_name)
            .transpose()?;
        let key = self.resolve_repository_key(overrides.key.as_ref(), working_directory);
        let source = overrides
            .source
            .map(|path| working_directory.join(path))
            .or_else(|| self.source.map(|path| project_directory.join(path)))
            .unwrap_or_else(|| working_directory.to_owned());
        Ok(BackupSelection {
            storage: storage.or(self.storage),
            key,
            source,
            message: overrides.message.or(self.message),
            tuning: overrides.tuning.resolve(self.tuning),
            exclusions: self
                .exclusions
                .into_iter()
                .chain(overrides.exclusions)
                .collect(),
        })
    }
}

fn path(item: &Item) -> Option<PathBuf> {
    let path = item.as_str()?;
    (!path.is_empty() && !path.contains('\0')).then(|| PathBuf::from(path))
}

fn positive_integer(item: &Item) -> Option<u64> {
    let value = u64::try_from(item.as_integer()?).ok()?;
    (value > 0).then_some(value)
}

fn byte_size(item: &Item) -> Option<usize> {
    if let Some(text) = item.as_str() {
        return text
            .bytes()
            .any(|byte| byte.is_ascii_alphabetic())
            .then(|| text.parse::<BackupSize>().ok().map(BackupSize::bytes))
            .flatten();
    }
    positive_integer(item).and_then(|number| usize::try_from(number).ok())
}

/// A project configuration diagnostic with a source location when available.
#[derive(Debug)]
pub struct ProjectConfigError {
    pub field: Option<String>,
    pub line: Option<usize>,
    pub column: Option<usize>,
    reason: String,
}

impl ProjectConfigError {
    fn new(
        contents: &str,
        field: Option<String>,
        span: Option<Range<usize>>,
        reason: &str,
    ) -> Self {
        let location = span.map(|span| {
            let start = contents.floor_char_boundary(span.start.min(contents.len()));
            let prefix = &contents[..start];
            let line = prefix.bytes().filter(|&byte| byte == b'\n').count() + 1;
            let column = prefix.rsplit('\n').next().unwrap_or("").chars().count() + 1;
            (line, column)
        });
        Self {
            field,
            line: location.map(|(line, _)| line),
            column: location.map(|(_, column)| column),
            reason: reason.to_owned(),
        }
    }
}

impl fmt::Display for ProjectConfigError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(field) = &self.field {
            write!(output, "{field}: ")?;
        }
        output.write_str(&self.reason)
    }
}

impl std::error::Error for ProjectConfigError {}

fn invalid(contents: &str, field: &str, item: &Item, reason: &str) -> ProjectConfigError {
    ProjectConfigError::new(contents, Some(field.to_owned()), item.span(), reason)
}
