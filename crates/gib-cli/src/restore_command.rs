use std::cell::Cell;
use std::io::{self, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use clap::builder::{OsStringValueParser, TypedValueParser};
use clap::{Arg, ArgAction, ArgMatches, Command};
use gib_core::storage::{StorageRegistrationError, canonical_storage_name};
use gib_core::{
    Repository, RepositoryKey, RestoreOutcome, RestorePlan, RestoreSnapshot, SnapshotError,
};
use inquire::{Confirm, InquireError};

use crate::command::{CommandError, CommandOutput};
use crate::credentials::repository_access;
use crate::mode::Mode;
use crate::preferences::Preferences;
use crate::snapshot_command::{
    invalid_storage_name, path, repository_command, run, select_repository, skip_project_config,
};
use crate::terminal::display_path;
use crate::{project_config, storage_command, terminal};

const BARE_ONLY: &str = "\0";

#[derive(Clone)]
enum OnlyArgument {
    Selector,
    Path(PathBuf),
}

enum Selection {
    Full,
    Paths(Vec<PathBuf>),
    Selector,
}

pub(crate) fn command() -> Command {
    repository_command("restore")
        .about("Restore verified entries from one committed snapshot")
        .arg(
            Arg::new("backup")
                .long("backup")
                .value_name("ID|PREFIX|latest")
                .help("Select a committed snapshot"),
        )
        .arg(path("target-path").help("Restore destination"))
        .arg(
            Arg::new("only")
                .long("only")
                .value_name("PATH")
                .num_args(0..=1)
                .action(ArgAction::Append)
                .default_missing_value(BARE_ONLY)
                .value_parser(OsStringValueParser::new().try_map(|value| {
                    if value == BARE_ONLY {
                        Ok(OnlyArgument::Selector)
                    } else if value.is_empty() {
                        Err("expected a non-empty path")
                    } else {
                        Ok(OnlyArgument::Path(value.into()))
                    }
                }))
                .help("Repeat for literal paths or subtrees, or omit the value to select in a terminal"),
        )
        .arg(
            Arg::new("overwrite")
                .long("overwrite")
                .action(ArgAction::SetTrue)
                .help("Approve replacing existing files or updating directory metadata"),
        )
        .arg(
            path("config")
                .conflicts_with("no-config")
                .help("Use this project configuration file"),
        )
        .arg(
            Arg::new("progress")
                .long("progress")
                .action(ArgAction::SetTrue)
                .help("Report progress before applying each selected entry"),
        )
        .arg(skip_project_config())
}

pub(crate) fn restore(mode: Mode, args: &ArgMatches) -> Result<CommandOutput, CommandError> {
    let selection = selection(mode, args)?;
    let reference = args.get_one::<String>("backup");
    if reference.is_none() && !mode.can_prompt() {
        return Err(missing("--backup <ID|PREFIX|latest>"));
    }

    let cwd = std::env::current_dir().map_err(|error| {
        CommandError::Usage(format!(
            "Could not determine the working directory: {error}"
        ))
    })?;
    let (project, project_dir) = project_config::load(
        &cwd,
        args.get_one::<PathBuf>("config").map(Path::new),
        args.get_flag("no-config"),
    )
    .map_err(CommandError::ProjectConfig)?;
    let target = args
        .get_one::<PathBuf>("target-path")
        .map(|path| cwd.join(path))
        .or_else(|| project.restore_target(&project_dir));
    if target.is_none() && !mode.can_prompt() {
        return Err(missing("--target-path <PATH>"));
    }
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
            "restore",
            "--storage <NAME>",
            registrations
                .iter()
                .map(|item| item.name().to_owned())
                .collect(),
        )?,
    };
    let key = match args
        .get_one::<RepositoryKey>("key")
        .or_else(|| project.key())
    {
        Some(key) => key.clone(),
        None => mode.resolve_text(None, "restore", "--key <KEY>", "Repository key", str::parse)?,
    };
    let storage = select_repository(&registrations, &name, &key)?;
    let access = repository_access(mode, args, &storage, false)?;
    let repository = run(async { Ok(Repository::open_with_access(storage, &access).await?) })?;
    drop(access);
    let reference = match reference {
        Some(reference) => reference.clone(),
        None => {
            let ids = run(repository.committed_snapshots())?;
            if ids.is_empty() {
                return Err(SnapshotError::SnapshotNotFound("latest".to_owned()).into());
            }
            mode.select(
                "Select snapshot (newest first)",
                "restore",
                "--backup <ID|PREFIX|latest>",
                ids,
            )?
            .to_string()
        }
    };
    let snapshot = run(RestoreSnapshot::open_with_repository(
        repository, &reference,
    ))?;

    let target = match target {
        Some(target) => target,
        None => cwd.join(mode.resolve_text(
            None,
            "restore",
            "--target-path <PATH>",
            "Restore destination",
            |input| {
                if input.is_empty() || input.contains('\0') {
                    Err("expected a non-empty path")
                } else {
                    Ok(PathBuf::from(input))
                }
            },
        )?),
    };
    let paths = match selection {
        Selection::Full => None,
        Selection::Paths(paths) => Some(paths),
        Selection::Selector => Some(crate::tui::restore::select(&snapshot)?),
    };
    let mut plan = run(snapshot.plan(target, paths))?;
    if mode.can_prompt() {
        review(&plan)?;
        plan = plan.with_overwrite();
    } else if args.get_flag("overwrite") {
        plan = plan.with_overwrite();
    }
    Ok(CommandOutput::SnapshotRestored(run(execute(
        mode,
        plan,
        args.get_flag("progress"),
    ))?))
}

async fn execute(
    mode: Mode,
    plan: RestorePlan,
    report: bool,
) -> Result<RestoreOutcome, SnapshotError> {
    let canceled = Cell::new(false);
    let restore = plan.execute_with_progress(|progress| {
        if canceled.get() {
            return ControlFlow::Break(());
        }
        if report {
            mode.present_restore_progress(progress);
        }
        ControlFlow::Continue(())
    });
    tokio::pin!(restore);
    tokio::select! {
        biased;
        signal = tokio::signal::ctrl_c() => {
            signal.map_err(|source| SnapshotError::Io {
                path: PathBuf::from("Restore interrupt handler"),
                source,
            })?;
            canceled.set(true);
            restore.await
        }
        result = &mut restore => result,
    }
}

fn selection(mode: Mode, args: &ArgMatches) -> Result<Selection, CommandError> {
    let Some(arguments) = args.get_many::<OnlyArgument>("only") else {
        return Ok(Selection::Full);
    };
    let mut paths = Vec::new();
    let mut bare = 0;
    for argument in arguments {
        match argument {
            OnlyArgument::Selector => bare += 1,
            OnlyArgument::Path(path) => paths.push(path.clone()),
        }
    }
    if bare == 0 {
        return Ok(Selection::Paths(paths));
    }
    if mode != Mode::Interactive || !terminal::interactive_output() {
        return Err(CommandError::Usage(
            "--only requires a path value without an interactive terminal".to_owned(),
        ));
    }
    if bare != 1 || !paths.is_empty() {
        return Err(CommandError::Usage("Use a single bare --only to open the path selector, or provide a path for every --only".to_owned()));
    }
    Ok(Selection::Selector)
}

fn review(plan: &RestorePlan) -> Result<(), CommandError> {
    let write_review = || -> io::Result<()> {
        let mut output = io::stderr().lock();
        writeln!(output, "Restore review")?;
        writeln!(output, "Snapshot  {}", plan.snapshot_id())?;
        writeln!(output, "Target    {}", display_path(plan.target()))?;
        match plan.selected_paths() {
            None => writeln!(output, "Selection  Entire snapshot")?,
            Some(paths) => {
                writeln!(output, "Selection  {} selected paths", paths.len())?;
                for path in paths {
                    writeln!(output, "  {}", display_path(path))?;
                }
            }
        }
        writeln!(output, "Collisions  {}", plan.collisions().len())?;
        for path in plan.collisions() {
            writeln!(output, "  {}", display_path(path))?;
        }
        Ok(())
    };
    write_review().map_err(CommandError::Terminal)?;
    let question = if plan.collisions().is_empty() {
        "Restore this selection?"
    } else {
        "Approve these collisions and restore?"
    };
    let approved = Confirm::new(question)
        .with_default(false)
        .with_render_config(terminal::prompt_render())
        .prompt()
        .map_err(CommandError::Prompt)?;
    if approved {
        Ok(())
    } else {
        Err(CommandError::Prompt(InquireError::OperationCanceled))
    }
}

fn missing(argument: &str) -> CommandError {
    CommandError::Usage(format!(
        "Specify {argument} when restoring without an interactive terminal"
    ))
}
