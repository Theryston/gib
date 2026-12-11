use std::ffi::OsString;
use std::fmt;
use std::io::{self, IsTerminal, Write};
use std::ops::Range;
use std::process::ExitCode;

use clap::builder::PossibleValuesParser;
use clap::error::ErrorKind;
use clap::{Arg, Error};
use gib_core::storage::{StorageRegistration, StorageRegistrationError, StorageSettings};
use inquire::ui::RenderConfig;
use inquire::validator::Validation;
use inquire::{InquireError, Password, PasswordDisplayMode, Text};
use serde_json::{Value, json};

use crate::command::{CommandError, CommandOutput};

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
            && std::env::var_os("TERM").is_none_or(|term| term != "dumb")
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

        let missing_argument = || {
            CommandError::Usage(format!(
                "the required argument {argument} was not provided\n\nUsage: gib {command} {argument}"
            ))
        };
        if !self.can_prompt() {
            return Err(missing_argument());
        }

        let render = if no_color() {
            RenderConfig::empty()
        } else {
            RenderConfig::default_colored()
        };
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
            Err(InquireError::NotTTY) => Err(missing_argument()),
            Err(error) => Err(CommandError::Prompt(error)),
        }
    }

    pub(crate) fn present_command_result(
        self,
        result: Result<CommandOutput, CommandError>,
    ) -> ExitCode {
        match result {
            Ok(output) => {
                self.present_output(output);
                ExitCode::SUCCESS
            }
            Err(error) => {
                self.present_error(error.code(), &error.to_string());
                error.exit_code()
            }
        }
    }

    fn present_output(self, output: CommandOutput) {
        let mut stdout = io::stdout().lock();
        match (self, output) {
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
                let _ = writeln!(stdout, "Registered storage {}", storage.name());
            }
            (Self::Interactive, CommandOutput::StorageList(storages)) => {
                if storages.is_empty() {
                    let _ = writeln!(stdout, "No storage destinations are registered.");
                }
                for storage in storages {
                    match storage.settings() {
                        StorageSettings::Local { path } => {
                            let _ = writeln!(stdout, "{}\tlocal\t{path}", storage.name());
                        }
                        StorageSettings::S3(settings) => {
                            let _ = write!(
                                stdout,
                                "{}\ts3\ts3://{} ({})",
                                storage.name(),
                                settings.bucket(),
                                settings.region(),
                            );
                            if let Some(endpoint) = settings.endpoint() {
                                let _ = write!(stdout, " {endpoint}");
                            }
                            let _ = writeln!(stdout);
                        }
                        StorageSettings::WebDav(settings) => {
                            let _ =
                                writeln!(stdout, "{}\twebdav\t{}", storage.name(), settings.url());
                        }
                    }
                }
            }
            (Self::Interactive, CommandOutput::StorageRemoved { name }) => {
                let _ = writeln!(stdout, "Removed storage registration {name}");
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
        let mut stderr = io::stderr().lock();
        match self {
            Self::Interactive => {
                let _ = writeln!(stderr, "error: {message}");
            }
            Self::Json => write_json(stderr, "error", json!({ "code": code, "message": message })),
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
