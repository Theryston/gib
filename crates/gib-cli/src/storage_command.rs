mod s3;
mod webdav;

use std::ffi::OsString;
use std::future::Future;

use clap::{Arg, ArgMatches, Command};
use gib_core::storage::{
    StorageRegistration, StorageRegistrationError, ValidatedStorage, canonical_storage_name,
};

use crate::command::{CommandError, CommandOutput};
use crate::mode::Mode;
use crate::preferences::Preferences;
use crate::storage_preferences;
use crate::terminal::{Backend, StorageChoice};

#[derive(Clone, Copy)]
enum SensitiveOption {
    AccessKey,
    SecretKey,
    Endpoint,
    Url,
    Username,
    Password,
}

impl SensitiveOption {
    const ALL: [Self; 6] = [
        Self::AccessKey,
        Self::SecretKey,
        Self::Endpoint,
        Self::Url,
        Self::Username,
        Self::Password,
    ];

    fn spelling(self) -> (&'static str, Option<char>) {
        match self {
            Self::AccessKey => ("access-key", Some('a')),
            Self::SecretKey => ("secret-key", Some('s')),
            Self::Endpoint => ("endpoint", Some('e')),
            Self::Url => ("url", None),
            Self::Username => ("username", None),
            Self::Password => ("password", None),
        }
    }

    fn argument(self) -> Arg {
        let (name, short) = self.spelling();
        let argument = Arg::new(name).long(name);
        match short {
            Some(short) => argument.short(short),
            None => argument,
        }
    }

    fn value(self, arguments: &ArgMatches) -> Option<&str> {
        argument(arguments, self.spelling().0)
    }

    fn matches(self, bytes: &[u8], storage_command: bool) -> bool {
        let (name, short) = self.spelling();
        if let Some(long) = bytes.strip_prefix(b"--") {
            return long == name.as_bytes()
                || long
                    .strip_prefix(name.as_bytes())
                    .is_some_and(|rest| rest.starts_with(b"="));
        }
        storage_command && short.is_some_and(|short| bytes.starts_with(&[b'-', short as u8]))
    }
}

pub(crate) fn uses_sensitive_options(args: &[OsString]) -> bool {
    let mut arguments = args.iter().skip(1);
    // Restrict short aliases to storage because config also uses -a for the author.
    let storage_command = arguments.clone().any(|argument| argument == "storage");
    arguments.any(|argument| {
        SensitiveOption::ALL
            .iter()
            .any(|option| option.matches(argument.as_encoded_bytes(), storage_command))
    })
}

pub(crate) fn command() -> Command {
    Command::new("storage")
        .about("Open the storage dashboard or manage named destinations")
        .subcommand(
            Command::new("add")
                .about("Validate and register a storage destination")
                .arg(name_argument())
                .arg(
                    Arg::new("type")
                        .long("type")
                        .short('t')
                        .value_name("TYPE")
                        .help("Storage backend (local, s3, webdav)"),
                )
                .arg(
                    Arg::new("path")
                        .long("path")
                        .short('p')
                        .value_name("PATH")
                        .help("Local directory (created if missing)"),
                )
                .args(s3::arguments())
                .args(webdav::arguments()),
        )
        .subcommand(Command::new("list").about("List configured storage destinations"))
        .subcommand(
            Command::new("remove")
                .about("Remove a storage registration")
                .arg(name_argument()),
        )
}

fn name_argument() -> Arg {
    Arg::new("name")
        .long("name")
        .short('n')
        .value_name("NAME")
        .help("Storage registration name")
}

pub(crate) fn run(mode: Mode, matches: &ArgMatches) -> Result<CommandOutput, CommandError> {
    match matches.subcommand() {
        Some(("add", arguments)) => add(mode, arguments),
        Some(("list", _)) => Ok(CommandOutput::StorageList(registrations(
            &Preferences::discover()?,
        )?)),
        Some(("remove", arguments)) => remove(mode, arguments),
        None => crate::tui::storage::open(mode),
        Some(_) => unreachable!("unknown parsed storage subcommand"),
    }
}

pub(crate) fn registrations(
    preferences: &Preferences,
) -> Result<Vec<StorageRegistration>, CommandError> {
    let document = preferences.read_document()?.unwrap_or_default();
    Ok(storage_preferences::list(&document)?)
}

fn remove(mode: Mode, matches: &ArgMatches) -> Result<CommandOutput, CommandError> {
    let preferences = Preferences::discover()?;
    let name = if let Some(name) = argument(matches, "name") {
        canonical_storage_name(name).map_err(|error| {
            CommandError::Usage(format!("invalid value for --name <NAME>: {error}"))
        })?
    } else {
        let storages = registrations(&preferences)?;
        if storages.is_empty() {
            return Err(StorageRegistrationError::NoRegistrations.into());
        }
        let choices = storages.iter().map(StorageChoice).collect();
        mode.select(
            "Storage to remove",
            "storage remove",
            "--name <NAME>",
            choices,
        )?
        .0
        .name()
        .to_owned()
    };
    preferences.edit_document(false, |document| {
        storage_preferences::remove(document, &name)?;
        Ok(CommandOutput::StorageRemoved { name })
    })
}

fn add(mode: Mode, matches: &ArgMatches) -> Result<CommandOutput, CommandError> {
    let name = mode.resolve_text(
        argument(matches, "name"),
        "storage add",
        "--name <NAME>",
        "Storage name",
        canonical_storage_name,
    )?;
    let backend = match argument(matches, "type") {
        Some("local") => Backend::Local,
        Some("s3") => Backend::S3,
        Some("webdav") => Backend::WebDav,
        Some(_) => {
            return Err(CommandError::Usage(
                "invalid value for --type <TYPE>: expected local, s3 or webdav".to_owned(),
            ));
        }
        None => mode.select(
            "Storage type",
            "storage add",
            "--type <TYPE>",
            Backend::ALL.to_vec(),
        )?,
    };
    let settings = match backend {
        Backend::Local => mode.resolve_text(
            argument(matches, "path"),
            "storage add",
            "--path <PATH>",
            "Local directory",
            local_directory,
        )?,
        Backend::S3 => s3::settings(mode, matches)?,
        Backend::WebDav => webdav::settings(mode, matches)?,
    };

    Preferences::discover()?.edit_document(true, |document| {
        let registration = storage_preferences::add(document, &name, settings, |name| {
            mode.present_replacement_warning(name);
        })?;
        Ok(CommandOutput::StorageAdded(registration))
    })
}

pub(crate) fn local_directory(path: &str) -> Result<ValidatedStorage, CommandError> {
    let expanded = std::path::Path::new(path).strip_prefix("~").ok();
    if let Some(relative) = expanded {
        let home = std::env::home_dir()
            .filter(|path| path.is_absolute())
            .ok_or(crate::preferences::PreferencesError::HomeUnavailable)?;
        let destination = home.join(relative);
        let destination = destination
            .to_str()
            .ok_or(StorageRegistrationError::InvalidLocalPath)?;
        return Ok(ValidatedStorage::prepare_local(destination)?);
    }
    Ok(ValidatedStorage::prepare_local(path)?)
}

fn probe_with_retry<T>(
    mode: Mode,
    prompted: bool,
    mut probe: impl FnMut() -> Result<T, CommandError>,
) -> Result<T, CommandError> {
    loop {
        match probe() {
            Err(CommandError::Storage(
                error @ (StorageRegistrationError::S3Access(_)
                | StorageRegistrationError::WebDavAccess(_)),
            )) if prompted => mode.present_storage_retry(&error),
            result => return result,
        }
    }
}

pub(crate) fn validate<T>(
    future: impl Future<Output = Result<T, StorageRegistrationError>>,
) -> Result<T, CommandError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| {
            CommandError::Usage("could not start the storage validation runtime".to_owned())
        })?;
    Ok(runtime.block_on(future)?)
}

fn argument<'a>(matches: &'a ArgMatches, name: &str) -> Option<&'a str> {
    matches.get_one::<String>(name).map(String::as_str)
}
