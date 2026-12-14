use std::path::{Path, PathBuf};

use clap::{ArgMatches, Command};
use gib_core::{
    BackupOverrides, Repository, RepositoryAccess, SnapshotError, SnapshotSummary, Storage,
};
use serde_json::{Value, json};
use time::{UtcOffset, format_description::well_known::Rfc3339};

use crate::command::{CommandError, CommandOutput};
use crate::credentials::{PASSWORD_FILE, read_password_file, repository_access};
use crate::mode::Mode;
use crate::project_config;
use crate::snapshot_command::{
    invalid_storage_name, path, repository_command, resolve_query_repository, run,
    skip_project_config,
};

pub(crate) fn command() -> Command {
    repository_command("log")
        .about("Browse backup history or list committed snapshots in JSON")
        .arg(
            path("config")
                .conflicts_with("no-config")
                .help("Use this project configuration file"),
        )
        .arg(skip_project_config())
}

pub(crate) fn log(mode: Mode, args: &ArgMatches) -> Result<CommandOutput, CommandError> {
    if mode == Mode::Interactive && !crate::terminal::interactive_output() {
        return Err(CommandError::Usage(
            "Use 'gib log --mode json' to query snapshot history.".into(),
        ));
    }

    let cwd = std::env::current_dir().map_err(|error| {
        CommandError::Usage(format!(
            "Could not determine the working directory: {error}"
        ))
    })?;
    let (project, project_directory) = project_config::load(
        &cwd,
        args.get_one::<PathBuf>("config").map(Path::new),
        args.get_flag("no-config"),
    )
    .map_err(CommandError::ProjectConfig)?;
    let (name, key, storage) = resolve_query_repository(mode, "log", args, &project, &cwd)?;
    if mode == Mode::Interactive {
        let password_file = args.get_one::<PathBuf>(PASSWORD_FILE);
        let access = match password_file {
            Some(path) => RepositoryAccess::default().with_password(read_password_file(path)?),
            None => RepositoryAccess::default(),
        };
        let target = project
            .restore_target(&project_directory)
            .unwrap_or_else(|| cwd.clone());
        let restore = crate::tui::log::RestoreDefaults {
            working_directory: cwd.clone(),
            target,
        };
        let selection = project
            .resolve_backup(&cwd, &project_directory, BackupOverrides::default())
            .map_err(invalid_storage_name)?;
        return crate::tui::log::open(
            name,
            key,
            storage,
            access,
            crate::tui::log::backup::Defaults::new(cwd, selection, password_file.is_some()),
            restore,
        );
    }
    let access = repository_access(mode, args, &storage, false)?;
    let (_, snapshots) = run(read_inventory(storage, &access))?;
    let entries = snapshots
        .into_iter()
        .map(json_entry)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(CommandOutput::SnapshotInventory(entries))
}

pub(crate) async fn read_inventory(
    storage: Storage,
    access: &RepositoryAccess,
) -> Result<(Repository, Vec<SnapshotSummary>), SnapshotError> {
    let repository = Repository::open_with_access(storage, access).await?;
    let snapshots = repository.snapshot_summaries().await?;
    Ok((repository, snapshots))
}

fn json_entry(snapshot: SnapshotSummary) -> Result<Value, SnapshotError> {
    let created_at = snapshot
        .created_at
        .map(|timestamp| {
            timestamp
                .checked_to_offset(UtcOffset::UTC)
                .and_then(|utc| utc.format(&Rfc3339).ok())
                .ok_or_else(|| {
                    SnapshotError::Integrity(format!(
                        "Invalid creation time for snapshot {}",
                        snapshot.id
                    ))
                })
        })
        .transpose()?;
    Ok(json!({
        "snapshot_id": snapshot.id,
        "comment": snapshot.comment,
        "created_at": created_at,
        "logical_bytes": snapshot.logical_bytes,
    }))
}
