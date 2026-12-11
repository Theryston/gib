mod s3;
mod webdav;

use std::future::Future;

use clap::{Arg, ArgMatches, Command};
use gib_core::storage::{
    StorageRegistration, StorageRegistrationError, StorageRegistry, StorageSettings,
    canonical_storage_name,
};

use crate::command::{CommandError, CommandOutput};
use crate::mode::Mode;
use crate::preferences::Preferences;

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
                        .value_name("TYPE")
                        .help("Storage backend (local, s3, webdav)"),
                )
                .arg(
                    Arg::new("path")
                        .long("path")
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
        .value_name("NAME")
        .help("Storage registration name")
}

pub(crate) fn run(mode: Mode, matches: &ArgMatches) -> Result<CommandOutput, CommandError> {
    match matches.subcommand() {
        Some(("add", arguments)) => add(mode, arguments),
        Some(("list", _)) => {
            let mut document = Preferences::discover()?
                .read_document()?
                .unwrap_or_default();
            Ok(CommandOutput::StorageList(
                StorageRegistry::new(&mut document).list()?,
            ))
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
                StorageRegistry::new(document).remove(&name)?;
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
            StorageSettings::local,
        )?,
        "s3" => s3::settings(mode, matches)?,
        "webdav" => webdav::settings(mode, matches)?,
        _ => unreachable!("storage backend already checked"),
    };

    let registration = StorageRegistration::new(&name, settings)?;
    Preferences::discover()?.edit_document(true, |document| {
        let mut registry = StorageRegistry::new(document);
        registry.add(registration, |name| mode.present_replacement_warning(name))?;
        Ok(CommandOutput::StorageAdded(registry.get(&name)?))
    })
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
