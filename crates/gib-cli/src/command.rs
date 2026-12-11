use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};
use gib_core::validate_author;

use crate::mode::Mode;
use crate::preferences::{Preferences, PreferencesError};

pub(crate) fn config_command() -> Command {
    Command::new("config")
        .about("Set your author preference")
        .arg(
            Arg::new("author")
                .long("author")
                .short('a')
                .value_name("AUTHOR")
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
        "config" => {
            let author = mode.resolve_text(
                matches.get_one::<String>("author").map(String::as_str),
                "config",
                "--author <AUTHOR>",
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
        _ => unreachable!("unknown parsed command: {name}"),
    }
}

pub(crate) enum CommandOutput {
    AuthorSaved { author: String, path: PathBuf },
    Author { author: Option<String> },
}

pub(crate) enum CommandError {
    Usage(String),
    Prompt(inquire::InquireError),
    Preferences(PreferencesError),
}

impl CommandError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Usage(_) => "cli_error",
            Self::Prompt(_) => "prompt_error",
            Self::Preferences(_) => "preferences_error",
        }
    }

    pub(crate) fn exit_code(&self) -> ExitCode {
        match self {
            Self::Usage(_) => ExitCode::from(2),
            Self::Prompt(_) => ExitCode::FAILURE,
            Self::Preferences(_) => ExitCode::FAILURE,
        }
    }
}

impl fmt::Display for CommandError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message) => formatter.write_str(message),
            Self::Prompt(error) => write!(formatter, "{error}"),
            Self::Preferences(error) => error.fmt(formatter),
        }
    }
}

impl From<PreferencesError> for CommandError {
    fn from(error: PreferencesError) -> Self {
        Self::Preferences(error)
    }
}
