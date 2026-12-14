use std::path::{Path, PathBuf};

use clap::{ArgMatches, Command};
use gib_core::{Repository, SnapshotError, SnapshotSummary};
use serde_json::{Value, json};
use time::{UtcOffset, format_description::well_known::Rfc3339};

use crate::command::{CommandError, CommandOutput};
use crate::credentials::repository_access;
use crate::mode::Mode;
use crate::project_config;
use crate::snapshot_command::{
    path, repository_command, resolve_query_repository, run, skip_project_config,
};

pub(crate) fn command() -> Command {
    repository_command("log")
        .about("List committed snapshots")
        .arg(
            path("config")
                .conflicts_with("no-config")
                .help("Use this project configuration file"),
        )
        .arg(skip_project_config())
}

pub(crate) fn log(mode: Mode, args: &ArgMatches) -> Result<CommandOutput, CommandError> {
    if mode == Mode::Interactive {
        return Err(CommandError::Usage(
            "Use 'gib log --mode json' to query snapshot history.".into(),
        ));
    }

    let cwd = std::env::current_dir().map_err(|error| {
        CommandError::Usage(format!(
            "Could not determine the working directory: {error}"
        ))
    })?;
    let (project, _) = project_config::load(
        &cwd,
        args.get_one::<PathBuf>("config").map(Path::new),
        args.get_flag("no-config"),
    )
    .map_err(CommandError::ProjectConfig)?;
    let (_, _, storage) = resolve_query_repository(mode, "log", args, &project, &cwd)?;
    let access = repository_access(mode, args, &storage, false)?;
    let snapshots = run(async {
        let repository = Repository::open_with_access(storage, &access).await?;
        repository.snapshot_summaries().await
    })?;
    let entries = snapshots
        .into_iter()
        .map(json_entry)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(CommandOutput::SnapshotInventory(entries))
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
