use std::cell::Cell;
use std::future::Future;
use std::path::{Path, PathBuf};

use clap::builder::{OsStringValueParser, TypedValueParser};
use clap::{Arg, ArgAction, ArgMatches, Command, value_parser};
use gib_core::storage::{StorageRegistration, StorageRegistrationError, canonical_storage_name};
use gib_core::{
    BackupCancellation, BackupExclusion, BackupOverrides, BackupRequest, BackupSelection,
    BackupSize, BackupTuningOverrides, ContinueBackupRequest, ProjectConfig, RepositoryKey,
    SnapshotError, Storage,
};

use crate::command::{CommandError, CommandOutput};
use crate::credentials::{PASSWORD_FILE, repository_access};
use crate::mode::Mode;
use crate::preferences::{Preferences, PreferencesError};
use crate::project_config;
use crate::storage_command;
use crate::terminal::backup::BackupDisplay;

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
            Arg::new("comment")
                .long("comment")
                .alias("message")
                .short('m')
                .value_name("COMMENT")
                .help("Optional comment for finding this snapshot later"),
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

pub(crate) fn skip_project_config() -> Arg {
    Arg::new("no-config")
        .long("no-config")
        .action(ArgAction::SetTrue)
        .help("Skip project configuration discovery")
}

pub(crate) fn repository_command(name: &'static str) -> Command {
    Command::new(name)
        .arg(path(PASSWORD_FILE).help("Read the repository password from a file, or - for stdin"))
        .arg(
            Arg::new("storage")
                .long("storage")
                .short('s')
                .value_name("NAME")
                .help("Registered destination"),
        )
        .arg(
            Arg::new("key")
                .long("key")
                .short('k')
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

pub(crate) fn path(name: &'static str) -> Arg {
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
        message: args.get_one::<String>("comment").cloned(),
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
    let mut selection = project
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
    let storage_name = match selection.storage.take() {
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
    let key = match selection.key.take() {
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
    let latest = Cell::new(None);
    let report = |event| {
        latest.set(Some(event));
        mode.present_backup_progress(event, show_progress);
    };
    let resume = args.get_one::<String>("continue");
    let display = BackupDisplay::new(
        mode,
        resume.map_or(Some(selection.source.as_path()), |_| {
            overrides.source.as_deref()
        }),
        &storage_name,
        &key,
        resume.is_some(),
    );
    if let Some(reference) = resume {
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
        let outcome = run(display.drive(
            &latest,
            cancellable(
                cancellation,
                gib_core::continue_backup_with_progress(request, report),
            ),
        ))?;
        return Ok(CommandOutput::SnapshotCommitted(outcome));
    }
    let mut request = backup_request(
        storage,
        selection.source.clone(),
        &selection,
        &preferences,
        &registrations,
    )?
    .with_access(access)
    .with_cancellation(cancellation.clone());
    if args.get_flag("no-cache") {
        request = request.without_cache();
    }
    let comment = match selection.message {
        Some(comment) => Some(comment),
        None if mode.can_prompt() => Some(mode.resolve_text(
            None,
            "backup",
            "--comment <COMMENT>",
            "Comment (optional, Enter to skip)",
            |input| Ok::<_, std::convert::Infallible>(input.trim().to_owned()),
        )?),
        None => None,
    };
    if let Some(comment) = comment.filter(|comment| !comment.trim().is_empty()) {
        request = request.with_message(comment);
    }
    let outcome = run(display.drive(
        &latest,
        cancellable(
            cancellation,
            gib_core::backup_with_progress(request, report),
        ),
    ))?;
    Ok(CommandOutput::SnapshotCommitted(outcome))
}

pub(crate) fn backup_request(
    storage: Storage,
    source: PathBuf,
    selection: &BackupSelection,
    preferences: &Preferences,
    registrations: &[StorageRegistration],
) -> Result<BackupRequest, PreferencesError> {
    let request = BackupRequest::new(storage, source)
        .with_tuning(selection.tuning)
        .with_source_cache_directory(preferences.path().with_file_name("source-cache"))
        .with_exclusions(selection.exclusions.iter().cloned())
        .with_registered_storages(registrations);
    match preferences.author() {
        Ok(Some(author)) => Ok(request.with_author(author)),
        Ok(None) | Err(PreferencesError::Missing(_)) => Ok(request),
        Err(error) => Err(error),
    }
}

pub(crate) fn resolve_query_repository(
    mode: Mode,
    command: &str,
    args: &ArgMatches,
    project: &ProjectConfig,
    cwd: &Path,
) -> Result<(String, RepositoryKey, Storage), CommandError> {
    let key = project
        .resolve_repository_key(args.get_one::<RepositoryKey>("key"), cwd)
        .ok_or_else(|| {
            CommandError::Usage(
            "The working directory name cannot be used as a repository key. Specify --key <KEY>."
                .to_owned(),
        )
        })?;
    let registrations = storage_command::registrations(&Preferences::discover()?)?;
    let name = match args
        .get_one::<String>("storage")
        .map(String::as_str)
        .or_else(|| project.storage())
    {
        Some(name) => canonical_storage_name(name).map_err(invalid_storage_name)?,
        None if mode.can_prompt() && registrations.is_empty() => {
            return Err(StorageRegistrationError::NoRegistrations.into());
        }
        None => mode.select(
            "Select storage",
            command,
            "--storage <NAME>",
            registrations
                .iter()
                .map(|item| item.name().to_owned())
                .collect(),
        )?,
    };
    let storage = select_repository(&registrations, &name, &key)?;
    Ok((name, key, storage))
}

pub(crate) fn invalid_storage_name(error: StorageRegistrationError) -> CommandError {
    CommandError::Usage(format!("invalid value for --storage <NAME>: {error}"))
}

pub(crate) fn select_repository(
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
    Ok(runtime()?.block_on(future)?)
}

pub(crate) fn runtime() -> Result<tokio::runtime::Runtime, SnapshotError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|source| SnapshotError::Io {
            path: PathBuf::from("Snapshot runtime"),
            source,
        })
}
