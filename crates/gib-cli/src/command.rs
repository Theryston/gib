use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};
use gib_core::storage::{StorageRegistration, StorageRegistrationError};
use gib_core::{
    BackupOutcome, PendingBackups, RepositoryError, RestoreOutcome, SnapshotError, validate_author,
};

use crate::mode::Mode;
use crate::preferences::{Preferences, PreferencesError};

const CONFIG: &str = "config";
const AUTHOR: &str = "author";
const AUTHOR_VALUE_NAME: &str = "AUTHOR";

pub(crate) fn config_command() -> Command {
    Command::new(CONFIG)
        .about("Set your author preference")
        .arg(
            Arg::new(AUTHOR)
                .long(AUTHOR)
                .short('a')
                .value_name(AUTHOR_VALUE_NAME)
                .help("Author in the form Name <email>"),
        )
}

pub(crate) fn whoami_command() -> Command {
    Command::new("whoami").about("Show your author preference")
}

pub(crate) fn run(
    mode: Mode,
    name: &str,
    matches: &ArgMatches,
) -> Result<CommandOutput, CommandError> {
    match name {
        CONFIG => {
            let author = mode.resolve_text(
                matches.get_one::<String>(AUTHOR).map(String::as_str),
                CONFIG,
                &format!("--{AUTHOR} <{AUTHOR_VALUE_NAME}>"),
                "Author (Name <email>)",
                |input| validate_author(input).map(str::to_owned),
            )?;
            let preferences = Preferences::discover()?;
            preferences.save_author(&author)?;
            Ok(CommandOutput::AuthorSaved {
                author,
                path: preferences.path().to_owned(),
            })
        }
        "whoami" => Ok(CommandOutput::Author {
            author: Preferences::discover()?.author()?,
        }),
        "backup" => crate::snapshot_command::backup(mode, matches),
        "restore" => crate::restore_command::restore(mode, matches),
        "log" => crate::log_command::log(mode, matches),
        "storage" => crate::storage_command::run(mode, matches),
        _ => unreachable!("unknown parsed command: {name}"),
    }
}

pub(crate) enum CommandOutput {
    AuthorSaved { author: String, path: PathBuf },
    Author { author: Option<String> },
    StorageAdded(StorageRegistration),
    StorageList(Vec<StorageRegistration>),
    StorageRemoved { name: String },
    SnapshotCommitted(BackupOutcome),
    PendingBackups(PendingBackups),
    SnapshotRestored(RestoreOutcome),
    SnapshotInventory(Vec<serde_json::Value>),
    TuiClosed,
}

pub(crate) enum CommandError {
    Usage(String),
    Prompt(inquire::InquireError),
    Preferences(PreferencesError),
    Storage(StorageRegistrationError),
    Terminal(std::io::Error),
    Snapshot(SnapshotError),
    ProjectConfig(crate::project_config::ConfigError),
}

impl CommandError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Usage(_) => "cli_error",
            Self::Prompt(_) => "prompt_error",
            Self::Preferences(_) => "preferences_error",
            Self::Storage(_) => "storage_error",
            Self::Terminal(_) => "terminal_error",
            Self::Snapshot(error) => error.code(),
            Self::ProjectConfig(_) => "project_config_error",
        }
    }

    pub(crate) fn exit_code(&self) -> ExitCode {
        match self {
            Self::Usage(_) | Self::ProjectConfig(_) => ExitCode::from(2),
            Self::Snapshot(SnapshotError::BackupCanceled { .. }) => ExitCode::from(130),
            Self::Snapshot(
                SnapshotError::ConflictingBackupOption(_)
                | SnapshotError::Repository(
                    RepositoryError::ProtectionConflict { .. }
                    | RepositoryError::PasswordRequired { .. }
                    | RepositoryError::InvalidPassword { .. },
                ),
            ) => ExitCode::from(2),
            Self::Prompt(_) => ExitCode::FAILURE,
            Self::Preferences(_) | Self::Storage(_) | Self::Terminal(_) | Self::Snapshot(_) => {
                ExitCode::FAILURE
            }
        }
    }
}

impl fmt::Display for CommandError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message) => formatter.write_str(message),
            Self::Prompt(error) => write!(formatter, "{error}"),
            Self::Preferences(error) => error.fmt(formatter),
            Self::Storage(error) => error.fmt(formatter),
            Self::Terminal(error) => write!(formatter, "Could not use the terminal: {error}"),
            Self::Snapshot(error) => error.fmt(formatter),
            Self::ProjectConfig(error) => error.fmt(formatter),
        }
    }
}

impl From<PreferencesError> for CommandError {
    fn from(error: PreferencesError) -> Self {
        Self::Preferences(error)
    }
}

impl From<StorageRegistrationError> for CommandError {
    fn from(error: StorageRegistrationError) -> Self {
        Self::Storage(error)
    }
}

impl From<SnapshotError> for CommandError {
    fn from(error: SnapshotError) -> Self {
        Self::Snapshot(error)
    }
}
