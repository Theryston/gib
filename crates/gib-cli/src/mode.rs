use std::ffi::OsString;
use std::fmt;
use std::io::{self, IsTerminal, Write};
use std::ops::Range;
use std::process::ExitCode;

use clap::builder::PossibleValuesParser;
use clap::error::ErrorKind;
use clap::{Arg, Error};
use gib_core::storage::{StorageRegistration, StorageRegistrationError, StorageSettings};
use gib_core::{BackupPhase, BackupProgress, PendingBackupStatus, RestoreProgress, SnapshotError};
use inquire::validator::Validation;
use inquire::{InquireError, Password, PasswordDisplayMode, Select, Text};
use serde_json::{Value, json};

use crate::command::{CommandError, CommandOutput};
use crate::terminal;

const INTERACTIVE: &str = "interactive";
const JSON: &str = "json";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Interactive,
    Json,
}

pub(crate) struct ModeSelection {
    pub mode: Mode,
    pub repeated: bool,
    pub argument: Option<Range<usize>>,
}

impl Mode {
    pub(crate) fn argument() -> Arg {
        Arg::new("mode")
            .long("mode")
            .global(true)
            .value_parser(PossibleValuesParser::new([INTERACTIVE, JSON]))
            .help("Select the CLI output mode (default: interactive)")
    }

    pub(crate) fn from_args(args: &[OsString]) -> ModeSelection {
        // Clap can exit early or accept repeated global arguments in different commands.
        let mut selection = ModeSelection {
            mode: Self::Interactive,
            repeated: false,
            argument: None,
        };
        let mut declarations = 0;
        for (index, arg) in args.iter().enumerate().skip(1) {
            let (value, width) = match arg.to_str() {
                Some("--") => break,
                Some("--mode") => (args.get(index + 1).and_then(|value| value.to_str()), 2),
                Some(arg) => {
                    let Some(value) = arg.strip_prefix("--mode=") else {
                        continue;
                    };
                    (Some(value), 1)
                }
                None => continue,
            };
            declarations += 1;
            if selection.argument.is_none() {
                selection.mode = match value {
                    Some(INTERACTIVE) => Self::Interactive,
                    Some(JSON) => Self::Json,
                    _ => continue,
                };
                selection.argument = Some(index..index + width);
            }
        }
        selection.repeated = declarations > 1;
        selection
    }

    pub(crate) fn present_parser_result(self, diagnostic: Error) -> ExitCode {
        match self {
            Self::Interactive => {
                let _ = diagnostic.print();
            }
            Self::Json => {
                let text = diagnostic.to_string();
                match diagnostic.kind() {
                    ErrorKind::DisplayHelp => self.present_help(&text),
                    ErrorKind::DisplayVersion => self.present_text("version", &text),
                    _ => self.present_error("cli_error", &text),
                }
            }
        }
        ExitCode::from(diagnostic.exit_code() as u8)
    }

    pub(crate) fn resolve_text<T, E: fmt::Display>(
        self,
        value: Option<&str>,
        command: &str,
        argument: &str,
        prompt: &str,
        validate: impl Fn(&str) -> Result<T, E> + Clone + 'static,
    ) -> Result<T, CommandError> {
        self.resolve_input(value, command, argument, prompt, validate, false)
    }

    pub(crate) fn resolve_secret<T, E: fmt::Display>(
        self,
        value: Option<&str>,
        command: &str,
        argument: &str,
        prompt: &str,
        validate: impl Fn(&str) -> Result<T, E> + Clone + 'static,
    ) -> Result<T, CommandError> {
        self.resolve_input(value, command, argument, prompt, validate, true)
    }

    pub(crate) fn can_prompt(self) -> bool {
        self == Self::Interactive
            && io::stdin().is_terminal()
            && io::stderr().is_terminal()
            && terminal::supports_ui()
    }

    pub(crate) fn select<T: fmt::Display>(
        self,
        prompt: &str,
        command: &str,
        argument: &str,
        choices: Vec<T>,
    ) -> Result<T, CommandError> {
        if !self.can_prompt() {
            return Err(missing_argument(command, argument));
        }
        match Select::new(prompt, choices)
            .with_help_message("↑/↓ to move · Type to filter · Enter to select · Esc to cancel")
            .with_render_config(terminal::prompt_render())
            .prompt()
        {
            Ok(choice) => Ok(choice),
            Err(InquireError::NotTTY) => Err(missing_argument(command, argument)),
            Err(error) => Err(CommandError::Prompt(error)),
        }
    }

    fn resolve_input<T, E: fmt::Display>(
        self,
        value: Option<&str>,
        command: &str,
        argument: &str,
        prompt: &str,
        validate: impl Fn(&str) -> Result<T, E> + Clone + 'static,
        secret: bool,
    ) -> Result<T, CommandError> {
        let validate_value = |value| {
            validate(value).map_err(|error| {
                CommandError::Usage(format!("invalid value for {argument}: {error}"))
            })
        };
        if let Some(value) = value {
            return validate_value(value);
        }

        if !self.can_prompt() {
            return Err(missing_argument(command, argument));
        }

        let render = terminal::prompt_render();
        let help = "Enter to submit, Esc or Ctrl+C to cancel";
        let prompt_validate = validate.clone();
        let validator = move |input: &str| {
            Ok(match prompt_validate(input) {
                Ok(_) => Validation::Valid,
                Err(error) => Validation::Invalid(error.to_string().into()),
            })
        };
        let edited = if secret {
            Password::new(prompt)
                .with_display_mode(PasswordDisplayMode::Hidden)
                .without_confirmation()
                .with_help_message(help)
                .with_render_config(render)
                .with_validator(validator)
                .prompt()
        } else {
            Text::new(prompt)
                .with_help_message(help)
                .with_render_config(render)
                .with_validator(validator)
                .prompt()
        };
        match edited {
            Ok(value) => validate_value(&value),
            Err(InquireError::NotTTY) => Err(missing_argument(command, argument)),
            Err(error) => Err(CommandError::Prompt(error)),
        }
    }

    pub(crate) fn present_command_result(
        self,
        result: Result<CommandOutput, CommandError>,
    ) -> ExitCode {
        match result {
            Ok(CommandOutput::SnapshotRestored(outcome)) if outcome.canceled => {
                self.present_restore_failure(&outcome);
                ExitCode::from(130)
            }
            Ok(CommandOutput::SnapshotRestored(outcome)) if !outcome.failures.is_empty() => {
                self.present_restore_failure(&outcome);
                ExitCode::FAILURE
            }
            Ok(output) => {
                let partial = matches!(&output, CommandOutput::PendingBackups(backups) if backups.is_partial());
                self.present_output(output);
                if partial {
                    ExitCode::FAILURE
                } else {
                    ExitCode::SUCCESS
                }
            }
            Err(error) => {
                let message = error.to_string();
                let mut data = json!({ "code": error.code(), "message": message });
                if let CommandError::ProjectConfig(diagnostic) = &error {
                    diagnostic.add_location(data.as_object_mut().expect("error data is an object"));
                }
                if let CommandError::Snapshot(
                    SnapshotError::BackupCanceled {
                        operation_id: Some(id),
                    }
                    | SnapshotError::PublicationConflict { operation_id: id }
                    | SnapshotError::PublicationUncertain {
                        operation_id: id, ..
                    }
                    | SnapshotError::BackupBusy(id),
                ) = &error
                {
                    data["operation_id"] = json!(id);
                }
                self.present_error_data(data, &message);
                error.exit_code()
            }
        }
    }

    pub(crate) fn present_backup_progress(self, progress: BackupProgress, structured: bool) {
        match self {
            Self::Interactive => {
                let mut stdout = io::stdout().lock();
                let _ = match progress.phase {
                    BackupPhase::Preparing => {
                        writeln!(stdout, "Preparing backup {}", progress.operation_id)
                    }
                    BackupPhase::Scanning => writeln!(stdout, "Scanning source"),
                    BackupPhase::Storing => writeln!(
                        stdout,
                        "Storing data for {} files ({} logical bytes, {} uploaded)",
                        progress.file_count, progress.logical_bytes, progress.uploaded_bytes,
                    ),
                    BackupPhase::Publishing => writeln!(stdout, "Publishing snapshot"),
                };
            }
            Self::Json if structured => {
                write_json(io::stdout().lock(), "progress", json!(progress))
            }
            Self::Json => {}
        }
    }

    pub(crate) fn present_restore_progress(self, progress: RestoreProgress<'_>) {
        let mut stdout = io::stdout().lock();
        match self {
            Self::Interactive => {
                if let Some(path) = progress.path {
                    let _ = writeln!(stdout, "Restoring {}", path.display());
                } else {
                    let _ = writeln!(stdout, "Preparing restore");
                }
            }
            Self::Json => write_json(
                stdout,
                "progress",
                json!({
                    "phase": progress.phase,
                    "path": progress.path.map(|path| path.to_string_lossy()),
                    "file_count": progress.file_count,
                    "logical_bytes": progress.logical_bytes,
                }),
            ),
        }
    }

    fn present_output(self, output: CommandOutput) {
        if let CommandOutput::SnapshotCommitted(outcome) = &output {
            for warning in &outcome.warnings {
                self.present_backup_warning(warning);
            }
            for message in &outcome.cleanup_warnings {
                let mut stderr = io::stderr().lock();
                match self {
                    Self::Interactive => {
                        let _ = writeln!(stderr, "warning: {message}");
                    }
                    Self::Json => write_json(
                        stderr,
                        "warning",
                        json!({
                            "code": "pending_cleanup_failed", "message": message,
                        }),
                    ),
                }
            }
        }
        if let CommandOutput::SnapshotRestored(outcome) = &output {
            for warning in &outcome.warnings {
                self.present_restore_warning(warning);
            }
        }
        let mut stdout = io::stdout().lock();
        match (self, output) {
            (_, CommandOutput::TuiClosed) => {}
            (Self::Interactive, CommandOutput::SnapshotCommitted(outcome)) => {
                let _ = writeln!(
                    stdout,
                    "Committed snapshot {} in repository {} ({} files, {} logical bytes, {} reused, {} uploaded, {} ms, backup {})",
                    outcome.snapshot_id,
                    outcome.repository_id,
                    outcome.file_count,
                    outcome.logical_bytes,
                    outcome.reused_logical_bytes,
                    outcome.uploaded_bytes,
                    outcome.elapsed.as_millis(),
                    outcome.operation_id
                );
            }
            (Self::Interactive, CommandOutput::PendingBackups(backups)) => {
                if backups.entries.is_empty() {
                    let _ = writeln!(stdout, "No pending backups");
                }
                for entry in backups.entries {
                    let id = entry
                        .operation_id
                        .map_or_else(|| "unknown operation".into(), |id| id.to_string());
                    let status = match entry.status {
                        PendingBackupStatus::Active => "active",
                        PendingBackupStatus::Resumable => "resumable",
                        PendingBackupStatus::Invalid => "invalid",
                    };
                    let detail = entry
                        .error
                        .or_else(|| entry.source.map(|path| path.display().to_string()));
                    let _ = writeln!(
                        stdout,
                        "{id} {status} {}",
                        detail.as_deref().unwrap_or_default()
                    );
                }
            }
            (Self::Json, CommandOutput::PendingBackups(backups)) => {
                // Keep non-Unicode paths displayable in the machine-readable output too.
                write_json(
                    stdout,
                    "output",
                    json!({
                        "partial": backups.is_partial(),
                        "entries": backups.entries.iter().map(|entry| json!({
                            "operation_id": entry.operation_id,
                            "status": entry.status,
                            "source": entry.source.as_ref().map(|path| path.to_string_lossy()),
                            "error": entry.error,
                        })).collect::<Vec<_>>()
                    }),
                );
            }
            (Self::Interactive, CommandOutput::SnapshotRestored(outcome)) => {
                let _ = writeln!(
                    stdout,
                    "Restored {} files ({} bytes) from snapshot {} in repository {}",
                    outcome.file_count,
                    outcome.logical_bytes,
                    outcome.snapshot_id,
                    outcome.repository_id
                );
            }
            (Self::Json, CommandOutput::SnapshotCommitted(outcome)) => write_json(
                stdout,
                "output",
                json!({
                    "status": "committed",
                    "repository_id": outcome.repository_id,
                    "operation_id": outcome.operation_id,
                    "snapshot_id": outcome.snapshot_id,
                    "file_count": outcome.file_count,
                    "logical_bytes": outcome.logical_bytes,
                    "uploaded_bytes": outcome.uploaded_bytes,
                    "data_pack_bytes_uploaded": outcome.data_pack_bytes_uploaded,
                    "peak_reserved_bytes": outcome.peak_reserved_bytes,
                    "peak_processing_workers": outcome.peak_processing_workers,
                    "source_bytes_read": outcome.source_bytes_read,
                    "reused_logical_bytes": outcome.reused_logical_bytes,
                    "elapsed_ms": outcome.elapsed.as_millis(),
                }),
            ),
            (Self::Json, CommandOutput::SnapshotRestored(outcome)) => write_json(
                stdout,
                "output",
                json!({
                    "status": "restored",
                    "restored_paths": display_paths(&outcome.restored_paths),
                    "unchanged_paths": display_paths(&outcome.unchanged_paths),
                    "author": outcome.author,
                    "message": outcome.message,
                    "repository_id": outcome.repository_id,
                    "snapshot_id": outcome.snapshot_id,
                    "file_count": outcome.file_count,
                    "logical_bytes": outcome.logical_bytes,
                    "elapsed_ms": outcome.elapsed.as_millis(),
                }),
            ),
            (Self::Interactive, CommandOutput::AuthorSaved { author, path }) => {
                let _ = writeln!(stdout, "Saved author {author} in {}", path.display());
            }
            (Self::Interactive, CommandOutput::Author { author }) => {
                let _ = writeln!(
                    stdout,
                    "{}",
                    author
                        .as_deref()
                        .unwrap_or("Author is unset. Run `gib config --author` to set it.")
                );
            }
            (Self::Json, CommandOutput::AuthorSaved { author, path }) => write_json(
                stdout,
                "output",
                json!({ "author": author, "path": path.display().to_string() }),
            ),
            (Self::Json, CommandOutput::Author { author }) => {
                write_json(stdout, "output", json!({ "author": author }));
            }
            (Self::Interactive, CommandOutput::StorageAdded(storage)) => {
                let _ = terminal::storage_result(
                    stdout,
                    format_args!("Registered storage {}", storage.name()),
                    Some(&storage),
                );
            }
            (Self::Interactive, CommandOutput::StorageList(storages)) => {
                let _ = terminal::storage_list(stdout, &storages);
            }
            (Self::Interactive, CommandOutput::StorageRemoved { name }) => {
                let _ = terminal::storage_result(
                    stdout,
                    format_args!("Removed storage registration {name}"),
                    None,
                );
            }
            (Self::Json, CommandOutput::StorageAdded(storage)) => {
                write_json(stdout, "output", storage_json(&storage));
            }
            (Self::Json, CommandOutput::StorageList(storages)) => {
                write_json(
                    stdout,
                    "output",
                    Value::Array(storages.iter().map(storage_json).collect()),
                );
            }
            (Self::Json, CommandOutput::StorageRemoved { name }) => {
                write_json(stdout, "output", json!({ "name": name, "removed": true }));
            }
        }
    }

    fn present_backup_warning(self, warning: &gib_core::BackupWarning) {
        let gib_core::BackupWarning::UnsupportedEntry { path, entry_type } = warning else {
            return;
        };
        let message = format!("Skipped unsupported {entry_type} {}", path.display());
        let mut stderr = io::stderr().lock();
        match self {
            Self::Interactive => {
                let _ = writeln!(stderr, "warning: {message}");
            }
            Self::Json => write_json(
                stderr,
                "warning",
                json!({
                    "code": "unsupported_source_entry", "message": message,
                    "path": path.to_string_lossy(), "entry_type": entry_type,
                }),
            ),
        }
    }

    fn present_restore_failure(self, outcome: &gib_core::RestoreOutcome) {
        let mut stderr = io::stderr().lock();
        match self {
            Self::Interactive => {
                if outcome.canceled {
                    let _ = writeln!(stderr, "Restore canceled");
                    for path in &outcome.created_directories {
                        let _ = writeln!(stderr, "Created directory {}", path.display());
                    }
                }
                for failure in &outcome.failures {
                    let _ = writeln!(
                        stderr,
                        "error: {}: {}",
                        failure.path.display(),
                        failure.error
                    );
                }
                for warning in &outcome.warnings {
                    let _ = writeln!(
                        stderr,
                        "warning: {}: {}",
                        warning.path.display(),
                        warning.kind
                    );
                }
                for path in &outcome.restored_paths {
                    let _ = writeln!(stderr, "Restored {}", path.display());
                }
            }
            Self::Json => {
                let status = if outcome.canceled {
                    "restore_canceled"
                } else {
                    "restore_failed"
                };
                let (code, message) = match outcome.failures.as_slice() {
                    _ if outcome.canceled => ("restore_canceled", "Restore canceled".to_owned()),
                    [failure] => (failure.error.code(), failure.error.to_string()),
                    failures => (
                        "restore_entries_failed",
                        format!("{} restore entries failed", failures.len()),
                    ),
                };
                let failures: Vec<_> = outcome
                    .failures
                    .iter()
                    .map(|failure| {
                        json!({
                            "path": failure.path.to_string_lossy(),
                            "code": failure.error.code(),
                            "message": failure.error.to_string(),
                        })
                    })
                    .collect();
                let warnings: Vec<_> = outcome.warnings.iter().map(restore_warning_json).collect();
                write_json(
                    stderr,
                    "error",
                    json!({
                        "code": code,
                        "message": message,
                        "status": status,
                        "repository_id": outcome.repository_id,
                        "snapshot_id": outcome.snapshot_id,
                        "restored_paths": display_paths(&outcome.restored_paths),
                        "created_directories": display_paths(&outcome.created_directories),
                        "unchanged_paths": display_paths(&outcome.unchanged_paths),
                        "failures": failures,
                        "warnings": warnings,
                    }),
                );
            }
        }
    }

    fn present_restore_warning(self, warning: &gib_core::RestoreWarning) {
        let mut stderr = io::stderr().lock();
        match self {
            Self::Interactive => {
                let _ = writeln!(
                    stderr,
                    "warning: {}: {}",
                    warning.path.display(),
                    warning.kind
                );
            }
            Self::Json => write_json(stderr, "warning", restore_warning_json(warning)),
        }
    }

    pub(crate) fn present_replacement_warning(self, name: &str) {
        let mut stderr = io::stderr().lock();
        let message = format!("Replacing storage registration '{name}'");
        match self {
            Self::Interactive => {
                let _ = writeln!(stderr, "warning: {message}");
            }
            Self::Json => write_json(
                stderr,
                "warning",
                json!({ "code": "storage_replaced", "message": message, "name": name }),
            ),
        }
    }

    pub(crate) fn present_storage_retry(self, error: &StorageRegistrationError) {
        self.present_error("storage_error", &error.to_string());
        let _ = writeln!(
            io::stderr().lock(),
            "Re-enter the prompted storage settings."
        );
    }

    fn present_error(self, code: &str, message: &str) {
        self.present_error_data(json!({ "code": code, "message": message }), message);
    }

    fn present_error_data(self, data: Value, message: &str) {
        let mut stderr = io::stderr().lock();
        match self {
            Self::Interactive => {
                let _ = writeln!(stderr, "error: {message}");
            }
            Self::Json => write_json(stderr, "error", data),
        }
    }

    pub(crate) fn present_help(self, text: &str) {
        self.present_text("help", text);
    }

    fn present_text(self, kind: &str, text: &str) {
        let mut stdout = io::stdout().lock();
        match self {
            Self::Interactive => {
                let _ = write!(stdout, "{text}");
            }
            Self::Json => write_json(stdout, kind, json!({ "text": text })),
        }
    }
}

fn display_paths(paths: &[std::path::PathBuf]) -> Vec<std::borrow::Cow<'_, str>> {
    paths.iter().map(|path| path.to_string_lossy()).collect()
}

fn restore_warning_json(warning: &gib_core::RestoreWarning) -> Value {
    let mut data = json!({
        "code": warning.kind.code(),
        "message": warning.kind.to_string(),
        "path": warning.path.to_string_lossy(),
    });
    if let gib_core::RestoreWarningKind::TimestampPrecision { precision_nanos } = warning.kind {
        data["precision_nanos"] = json!(precision_nanos);
    }
    data
}

fn missing_argument(command: &str, argument: &str) -> CommandError {
    CommandError::Usage(format!(
        "the required argument {argument} was not provided\n\nUsage: gib {command} {argument}"
    ))
}

fn storage_json(storage: &StorageRegistration) -> Value {
    match storage.settings() {
        StorageSettings::Local { path } => json!({
            "name": storage.name(),
            "storage_type": "local",
            "path": path,
        }),
        StorageSettings::S3(settings) => {
            let mut destination = json!({
                "name": storage.name(),
                "storage_type": "s3",
                "region": settings.region(),
                "bucket": settings.bucket(),
            });
            if let Some(endpoint) = settings.endpoint() {
                destination["endpoint"] = json!(endpoint);
            }
            destination
        }
        StorageSettings::WebDav(settings) => json!({
            "name": storage.name(),
            "storage_type": "webdav",
            "url": settings.url(),
        }),
    }
}

fn write_json(mut stream: impl Write, kind: &str, data: Value) {
    let _ = writeln!(stream, "{}", json!({ "type": kind, "data": data }));
}

pub(crate) fn no_color() -> bool {
    std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty())
}
