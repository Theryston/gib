use std::ffi::OsString;
use std::fmt;
use std::io::{self, IsTerminal, Write};
use std::ops::Range;
use std::process::ExitCode;

use clap::builder::PossibleValuesParser;
use clap::error::ErrorKind;
use clap::{Arg, Error};
use inquire::ui::RenderConfig;
use inquire::validator::Validation;
use inquire::{InquireError, Text};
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

    pub(crate) fn resolve_text<E: fmt::Display>(
        self,
        value: Option<&str>,
        command: &str,
        argument: &str,
        prompt: &str,
        validate: impl Fn(&str) -> Result<String, E>,
    ) -> Result<String, CommandError> {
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
        if self == Self::Json
            || !io::stdin().is_terminal()
            || !io::stderr().is_terminal()
            || std::env::var_os("TERM").is_some_and(|term| term == "dumb")
        {
            return Err(missing_argument());
        }

        let render = if no_color() {
            RenderConfig::empty()
        } else {
            RenderConfig::default_colored()
        };
        let edited = Text::new(prompt)
            .with_help_message("Enter to submit, Esc or Ctrl+C to cancel")
            .with_render_config(render)
            .with_validator(|input: &str| {
                Ok(match validate(input) {
                    Ok(_) => Validation::Valid,
                    Err(error) => Validation::Invalid(error.to_string().into()),
                })
            })
            .prompt();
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
        }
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

fn write_json(mut stream: impl Write, kind: &str, data: Value) {
    let _ = writeln!(stream, "{}", json!({ "type": kind, "data": data }));
}

pub(crate) fn no_color() -> bool {
    std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty())
}
