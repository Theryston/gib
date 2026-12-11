use std::future::Future;
use std::path::{Path, PathBuf};

use clap::builder::{OsStringValueParser, TypedValueParser};
use clap::{Arg, ArgAction, ArgMatches, Command, value_parser};
use gib_core::storage::{StorageRegistration, StorageRegistrationError, canonical_storage_name};
use gib_core::{
    BackupCancellation, BackupExclusion, BackupOverrides, BackupRequest, BackupSize,
    BackupTuningOverrides, ContinueBackupRequest, RepositoryKey, RestoreRequest, SnapshotError,
    Storage,
};

use crate::command::{CommandError, CommandOutput};
use crate::credentials::{PASSWORD_FILE, repository_access};
use crate::mode::Mode;
use crate::preferences::{Preferences, PreferencesError};
use crate::project_config;
use crate::storage_command;

pub(crate) fn backup_command() -> Command {
    repository_command("backup")
        .about("Create a complete snapshot of a directory")
        .subcommand(
            repository_command("pending")
                .about("List pending backups in an existing repository")
                .arg(path("config").conflicts_with("no-config"))
                .arg(skip_project_config()),
        )
        .arg(
            Arg::new("encrypt")
                .long("encrypt")
                .action(ArgAction::SetTrue)
                .conflicts_with("continue")
                .help("Initialize the repository with encryption"),
        )
        .arg(
            Arg::new("continue")
                .long("continue")
                .value_name("OPERATION")
                .help("Continue a pending backup by operation ID or unique prefix"),
        )
        .arg(
            Arg::new("compress")
                .long("compress")
                .short('z')
                .value_name("LEVEL")
                .value_parser(value_parser!(i32).range(0..=22))
                .help("Zstandard compression level, or 0 for raw chunks"),
        )
        .arg(
            Arg::new("concurrency")
                .long("concurrency")
                .short('c')
                .value_name("WORKERS")
                .value_parser(value_parser!(usize))
                .help("Ceiling for parallel processing of source data"),
        )
        .arg(
            Arg::new("progress")
                .long("progress")
                .action(ArgAction::SetTrue)
                .help("Emit structured progress in JSON mode"),
        )
        .arg(size("chunk-size").help("Content-defined chunk target (such as 256 KiB)"))
        .arg(size("memory-budget").help("Backup processing buffer budget (such as 128 MiB)"))
        .arg(
            Arg::new("ignore")
                .long("ignore")
                .short('i')
                .value_name("NAME")
                .action(ArgAction::Append)
                .value_parser(value_parser!(BackupExclusion))
                .help("Exclude this literal entry name at every depth"),
        )
        .arg(
            Arg::new("message")
                .long("message")
                .short('m')
                .value_name("MESSAGE")
                .help("Optional snapshot message"),
        )
        .arg(
            path("config")
                .conflicts_with("no-config")
                .help("Use this project configuration file"),
        )
        .arg(
            Arg::new("no-cache")
                .long("no-cache")
                .action(ArgAction::SetTrue)
                .help("Read source files again and deduplicate their contents in the repository"),
        )
        .arg(skip_project_config())
        .arg(
            path("root-path")
                .short('r')
                .help("Source directory (defaults to the working directory)"),
        )
}

fn skip_project_config() -> Arg {
    Arg::new("no-config")
        .long("no-config")
        .action(ArgAction::SetTrue)
        .help("Skip project configuration discovery")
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
        .arg(
            Arg::new("overwrite")
                .long("overwrite")
                .action(ArgAction::SetTrue)
                .help("Replace existing files that differ from the snapshot"),
        )
}

fn repository_command(name: &'static str) -> Command {
    Command::new(name)
        .arg(path(PASSWORD_FILE).help("Read the repository password from a file, or - for stdin"))
        .arg(
            Arg::new("storage")
                .long("storage")
                .short('s')
                .required(name == "restore")
                .value_name("NAME")
                .help("Registered destination"),
        )
        .arg(
            Arg::new("key")
                .long("key")
                .short('k')
                .required(name == "restore")
                .value_name("KEY")
                .value_parser(value_parser!(RepositoryKey))
                .help("Repository key within the storage"),
        )
}

fn size(name: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .value_name("SIZE")
        .value_parser(value_parser!(BackupSize))
}

fn path(name: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .value_name("PATH")
        .value_parser(OsStringValueParser::new().try_map(|path| {
            if path.is_empty() {
                Err("expected a non-empty path")
            } else {
                Ok(PathBuf::from(path))
            }
        }))
}

pub(crate) fn backup(mode: Mode, args: &ArgMatches) -> Result<CommandOutput, CommandError> {
    let pending_args = args.subcommand_matches("pending");
    let selection_args = pending_args.unwrap_or(args);
    let working_directory = std::env::current_dir().map_err(|error| {
        CommandError::Usage(format!(
            "Could not determine the working directory: {error}"
        ))
    })?;
    let config = selection_args
        .get_one::<PathBuf>("config")
        .or_else(|| args.get_one("config"));
    let no_config = selection_args.get_flag("no-config") || args.get_flag("no-config");
    if config.is_some() && no_config {
        return Err(CommandError::Usage(
            "--config conflicts with --no-config".to_owned(),
        ));
    }
    let (project, directory) =
        project_config::load(&working_directory, config.map(Path::new), no_config)
            .map_err(CommandError::ProjectConfig)?;
    let exclusions = args
        .get_many::<BackupExclusion>("ignore")
        .into_iter()
        .flatten()
        .cloned()
        .collect();
    let overrides = BackupOverrides {
        storage: selection_args
            .get_one::<String>("storage")
            .or_else(|| args.get_one("storage"))
            .cloned(),
        key: selection_args
            .get_one::<RepositoryKey>("key")
            .or_else(|| args.get_one("key"))
            .cloned(),
        source: args.get_one::<PathBuf>("root-path").cloned(),
        message: args.get_one::<String>("message").cloned(),
        tuning: BackupTuningOverrides {
            compress: args.get_one::<i32>("compress").copied(),
            chunk_size: args
                .get_one::<BackupSize>("chunk-size")
                .map(|size| size.bytes()),
            concurrency: args.get_one::<usize>("concurrency").copied(),
            memory_budget: args
                .get_one::<BackupSize>("memory-budget")
                .map(|size| size.bytes()),
        },
        exclusions,
    };
    let selection = project
        .resolve_backup(
            &working_directory,
            &directory,
            BackupOverrides {
                storage: overrides.storage.clone(),
                key: overrides.key.clone(),
                source: overrides.source.clone(),
                message: overrides.message.clone(),
                tuning: overrides.tuning,
                exclusions: overrides.exclusions.clone(),
            },
        )
        .map_err(invalid_storage_name)?;
    let preferences = Preferences::discover()?;
    let registrations = storage_command::registrations(&preferences)?;
    let storage_name = match selection.storage {
        Some(name) => name,
        None if mode.can_prompt() && registrations.is_empty() => {
            return Err(StorageRegistrationError::NoRegistrations.into());
        }
        None => mode.select(
            "Select storage",
            "backup",
            "--storage <NAME>",
            registrations
                .iter()
                .map(|registration| registration.name().to_owned())
                .collect(),
        )?,
    };
    let key = match selection.key {
        Some(key) => key,
        None if mode.can_prompt() => {
            mode.resolve_text(None, "backup", "--key <KEY>", "Repository key", str::parse)?
        }
        None => return Err(CommandError::Usage(
            "The working directory name cannot be used as a repository key. Specify --key <KEY>."
                .to_owned(),
        )),
    };
    let storage = select_repository(&registrations, &storage_name, &key)?;
    if pending_args.is_some() {
        if args.get_one::<String>("continue").is_some()
            || overrides.source.is_some()
            || overrides.message.is_some()
            || !overrides.exclusions.is_empty()
            || overrides.tuning.compress.is_some()
            || overrides.tuning.chunk_size.is_some()
            || overrides.tuning.memory_budget.is_some()
            || overrides.tuning.concurrency.is_some()
            || args.get_flag("no-cache")
            || args.get_flag("encrypt")
            || args.get_flag("progress")
        {
            return Err(CommandError::Usage(
                "Pending listing accepts repository selection and project configuration options"
                    .to_owned(),
            ));
        }
        let credential_args = if selection_args.get_one::<PathBuf>(PASSWORD_FILE).is_some() {
            selection_args
        } else {
            args
        };
        let access = repository_access(mode, credential_args, &storage, false)?;
        return Ok(CommandOutput::PendingBackups(run(
            gib_core::pending_backups_with_access(storage, &access),
        )?));
    }
    let access = repository_access(mode, args, &storage, args.get_flag("encrypt"))?;
    let show_progress = args.get_flag("progress");
    let cancellation = BackupCancellation::default();
    let report = |event| mode.present_backup_progress(event, show_progress);
    if let Some(reference) = args.get_one::<String>("continue") {
        let mut request = ContinueBackupRequest::new(storage, reference)
            .with_access(access)
            .with_tuning(BackupTuningOverrides {
                concurrency: Some(selection.tuning.concurrency),
                memory_budget: Some(selection.tuning.memory_budget),
                ..overrides.tuning
            })
            .with_cancellation(cancellation.clone());
        if let Some(path) = overrides.source {
            request = request.with_source(working_directory.join(path));
        }
        if let Some(message) = overrides.message {
            request = request.with_message(message);
        }
        if !overrides.exclusions.is_empty() {
            request = request.with_exclusions(overrides.exclusions);
        }
        if args.get_flag("no-cache") {
            request = request.without_cache();
        }
        let outcome = run(cancellable(
            cancellation,
            gib_core::continue_backup_with_progress(request, report),
        ))?;
        return Ok(CommandOutput::SnapshotCommitted(outcome));
    }
    let mut request = BackupRequest::new(storage, selection.source)
        .with_access(access)
        .with_cancellation(cancellation.clone())
        .with_tuning(selection.tuning)
        .with_exclusions(selection.exclusions)
        .with_registered_storages(&registrations);
    if args.get_flag("no-cache") {
        request = request.without_cache();
    }
    match preferences.author() {
        Ok(Some(author)) => request = request.with_author(author),
        Ok(None) | Err(PreferencesError::Missing(_)) => {}
        Err(error) => return Err(error.into()),
    }
    if let Some(message) = selection.message {
        request = request.with_message(message);
    }
    let outcome = run(cancellable(
        cancellation,
        gib_core::backup_with_progress(request, report),
    ))?;
    Ok(CommandOutput::SnapshotCommitted(outcome))
}

pub(crate) fn restore(mode: Mode, args: &ArgMatches) -> Result<CommandOutput, CommandError> {
    let storage = repository(args)?;
    let reference = args
        .get_one::<String>("backup")
        .expect("required snapshot reference");
    let target = args
        .get_one::<PathBuf>("target-path")
        .expect("required restore destination");
    let access = repository_access(mode, args, &storage, false)?;
    let mut request = RestoreRequest::new(storage, reference, target).with_access(access);
    if let Some(only) = args.get_one::<PathBuf>("only") {
        request = request.only(only);
    }
    if args.get_flag("overwrite") {
        request = request.with_overwrite();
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
    let name = canonical_storage_name(name).map_err(invalid_storage_name)?;
    let registrations = storage_command::registrations(&Preferences::discover()?)?;
    select_repository(&registrations, &name, key)
}

fn invalid_storage_name(error: StorageRegistrationError) -> CommandError {
    CommandError::Usage(format!("invalid value for --storage <NAME>: {error}"))
}

fn select_repository(
    registrations: &[StorageRegistration],
    name: &str,
    key: &RepositoryKey,
) -> Result<Storage, CommandError> {
    let registration = registrations
        .iter()
        .find(|storage| storage.name() == name)
        .ok_or_else(|| StorageRegistrationError::UnknownName(name.to_owned()))?;
    Ok(registration.select_repository(key)?)
}

async fn cancellable<T>(
    cancellation: BackupCancellation,
    future: impl Future<Output = Result<T, SnapshotError>>,
) -> Result<T, SnapshotError> {
    tokio::pin!(future);
    tokio::select! {
        biased;
        signal = tokio::signal::ctrl_c() => {
            signal.map_err(|source| SnapshotError::Io {
                path: PathBuf::from("Backup interrupt handler"),
                source,
            })?;
            cancellation.cancel();
            future.await
        }
        result = &mut future => result,
    }
}

pub(crate) fn run<T>(
    future: impl Future<Output = Result<T, SnapshotError>>,
) -> Result<T, CommandError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|source| SnapshotError::Io {
            path: PathBuf::from("Snapshot runtime"),
            source,
        })?;
    Ok(runtime.block_on(future)?)
}
