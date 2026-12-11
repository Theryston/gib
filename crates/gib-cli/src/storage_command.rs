mod s3;
mod webdav;

use std::ffi::OsString;
use std::future::Future;

use clap::{Arg, ArgMatches, Command};
use gib_core::storage::{StorageRegistrationError, ValidatedStorage, canonical_storage_name};

use crate::command::{CommandError, CommandOutput};
use crate::mode::Mode;
use crate::preferences::Preferences;
use crate::storage_preferences;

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
        .about("Manage named storage destinations")
        .subcommand_required(true)
        .arg_required_else_help(true)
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
                        .help("Local directory"),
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
        Some(("list", _)) => {
            let document = Preferences::discover()?
                .read_document()?
                .unwrap_or_default();
            Ok(CommandOutput::StorageList(storage_preferences::list(
                &document,
            )?))
        }
        Some(("remove", arguments)) => {
            let name = mode.resolve_text(
                argument(arguments, "name"),
                "storage remove",
                "--name <NAME>",
                "Storage name",
                canonical_storage_name,
            )?;
            Preferences::discover()?.edit_document(false, |document| {
                storage_preferences::remove(document, &name)?;
                Ok(CommandOutput::StorageRemoved { name })
            })
        }
        _ => unreachable!("storage requires a subcommand"),
    }
}

fn add(mode: Mode, matches: &ArgMatches) -> Result<CommandOutput, CommandError> {
    let name = mode.resolve_text(
        argument(matches, "name"),
        "storage add",
        "--name <NAME>",
        "Storage name",
        canonical_storage_name,
    )?;
    let backend = mode.resolve_text(
        argument(matches, "type"),
        "storage add",
        "--type <TYPE>",
        "Storage type (local, s3, webdav)",
        |input| match input {
            "local" => Ok("local"),
            "s3" => Ok("s3"),
            "webdav" => Ok("webdav"),
            _ => Err("expected local, s3 or webdav"),
        },
    )?;
    let settings = match backend {
        "local" => mode.resolve_text(
            argument(matches, "path"),
            "storage add",
            "--path <PATH>",
            "Local directory",
            ValidatedStorage::local,
        )?,
        "s3" => s3::settings(mode, matches)?,
        "webdav" => webdav::settings(mode, matches)?,
        _ => unreachable!("storage backend already checked"),
    };

    Preferences::discover()?.edit_document(true, |document| {
        let registration = storage_preferences::add(document, &name, settings, |name| {
            mode.present_replacement_warning(name);
        })?;
        Ok(CommandOutput::StorageAdded(registration))
    })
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

pub(super) fn validate<T>(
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
