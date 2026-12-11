use std::ffi::OsString;
use std::io::{self, Write};
use std::process::ExitCode;

use clap::builder::PossibleValuesParser;
use clap::error::ErrorKind;
use clap::{Arg, Error};
use serde_json::{Value, json};

const INTERACTIVE: &str = "interactive";
const JSON: &str = "json";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Interactive,
    Json,
}

impl Mode {
    pub(crate) fn argument() -> Arg {
        Arg::new("mode")
            .long("mode")
            .global(true)
            .value_parser(PossibleValuesParser::new([INTERACTIVE, JSON]))
            .help("Select the CLI output mode (default: interactive)")
    }

    pub(crate) fn from_args(args: &[OsString]) -> (Self, bool) {
        // Clap can exit early or accept repeated global arguments in different commands.
        let mut selected = None;
        for (index, arg) in args.iter().enumerate().skip(1) {
            let value = match arg.to_str() {
                Some("--") => break,
                Some("--mode") => args.get(index + 1).and_then(|value| value.to_str()),
                Some(arg) => {
                    let Some(value) = arg.strip_prefix("--mode=") else {
                        continue;
                    };
                    Some(value)
                }
                None => continue,
            };
            if let Some(mode) = selected {
                return (mode, true);
            }
            selected = Some(Self::from_value(value));
        }
        (selected.unwrap_or(Self::Interactive), false)
    }

    fn from_value(value: Option<&str>) -> Self {
        if value == Some(JSON) {
            Self::Json
        } else {
            Self::Interactive
        }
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
                    _ => write_json(
                        io::stderr().lock(),
                        "error",
                        json!({
                            "message": text,
                            "code": "cli_error",
                        }),
                    ),
                }
            }
        }
        ExitCode::from(diagnostic.exit_code() as u8)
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
