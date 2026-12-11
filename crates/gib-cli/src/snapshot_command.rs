use std::future::Future;
use std::path::PathBuf;

use clap::{Arg, ArgMatches, Command, value_parser};
use gib_core::storage::{StorageRegistrationError, canonical_storage_name};
use gib_core::{BackupRequest, RepositoryKey, RestoreRequest, SnapshotError, Storage};

use crate::command::{CommandError, CommandOutput};
use crate::preferences::Preferences;
use crate::storage_command;

pub(crate) fn backup_command() -> Command {
    repository_command("backup")
        .about("Create a complete snapshot of a directory")
        .arg(
            path("root-path")
                .short('r')
                .help("Source directory (defaults to the working directory)"),
        )
}

pub(crate) fn restore_command() -> Command {
    repository_command("restore")
        .about("Restore verified files from one committed snapshot")
        .arg(
            Arg::new("backup")
                .long("backup")
                .required(true)
                .value_name("ID")
                .help("Exact snapshot ID or latest"),
        )
        .arg(
            path("target-path")
                .required(true)
                .help("Restore destination"),
        )
        .arg(path("only").help("Restore only this literal relative path or subtree"))
}

fn repository_command(name: &'static str) -> Command {
    Command::new(name)
        .arg(
            Arg::new("storage")
                .long("storage")
                .short('s')
                .required(true)
                .value_name("NAME")
                .help("Registered destination"),
        )
        .arg(
            Arg::new("key")
                .long("key")
                .short('k')
                .required(true)
                .value_name("KEY")
                .value_parser(value_parser!(RepositoryKey))
                .help("Repository key within the storage"),
        )
}

fn path(name: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .value_name("PATH")
        .value_parser(value_parser!(PathBuf))
}

pub(crate) fn backup(args: &ArgMatches) -> Result<CommandOutput, CommandError> {
    let storage = repository(args)?;
    let source = args
        .get_one::<PathBuf>("root-path")
        .cloned()
        .unwrap_or_else(|| PathBuf::from("."));
    let request = BackupRequest::new(storage, source);
    Ok(CommandOutput::SnapshotCommitted(run(gib_core::backup(
        request,
    ))?))
}

pub(crate) fn restore(args: &ArgMatches) -> Result<CommandOutput, CommandError> {
    let storage = repository(args)?;
    let reference = args
        .get_one::<String>("backup")
        .expect("required snapshot reference");
    let target = args
        .get_one::<PathBuf>("target-path")
        .expect("required restore destination");
    let mut request = RestoreRequest::new(storage, reference, target);
    if let Some(only) = args.get_one::<PathBuf>("only") {
        request = request.only(only);
    }
    Ok(CommandOutput::SnapshotRestored(run(gib_core::restore(
        request,
    ))?))
}

fn repository(args: &ArgMatches) -> Result<Storage, CommandError> {
    let name = args
        .get_one::<String>("storage")
        .expect("required storage name");
    let key = args
        .get_one::<RepositoryKey>("key")
        .expect("required repository key");
    let name = canonical_storage_name(name).map_err(|error| {
        CommandError::Usage(format!("invalid value for --storage <NAME>: {error}"))
    })?;
    let registrations = storage_command::registrations(&Preferences::discover()?)?;
    let storage = registrations
        .iter()
        .find(|storage| storage.name() == name)
        .ok_or(StorageRegistrationError::UnknownName(name))?;
    Ok(storage.select_repository(key)?)
}

fn run<T>(future: impl Future<Output = Result<T, SnapshotError>>) -> Result<T, CommandError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|source| SnapshotError::Io {
            path: PathBuf::from("Snapshot runtime"),
            source,
        })?;
    Ok(runtime.block_on(future)?)
}
