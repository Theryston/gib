mod command;
mod mode;
mod preferences;
mod storage_command;

use std::ffi::OsString;
use std::io::{self, IsTerminal};
use std::process::ExitCode;

use clap::error::ErrorKind;
use clap::{ArgMatches, ColorChoice, Command};
use mode::{Mode, ModeSelection, no_color};

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().collect();
    let includes_sensitive_arguments = args.iter().skip(1).any(sensitive_argument);
    let ModeSelection {
        mode,
        repeated,
        argument,
    } = Mode::from_args(&args);
    let mut cli = Command::new("gib")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Preserve and recover your file history")
        .arg_required_else_help(true)
        .arg(Mode::argument())
        .subcommand(command::config_command())
        .subcommand(command::whoami_command())
        .subcommand(storage_command::command());
    if mode == Mode::Json
        || !io::stdin().is_terminal()
        || !io::stdout().is_terminal()
        || !io::stderr().is_terminal()
        || no_color()
    {
        cli = cli.color(ColorChoice::Never);
    }

    let mut parsed = cli.try_get_matches_from_mut(&args);
    if let Some(argument) = argument
        && !repeated
        && parsed
            .as_ref()
            .is_err_and(|error| error.kind() == ErrorKind::InvalidSubcommand)
    {
        // Clap's generated help command expects every following token to be a subcommand.
        // Retry with the global flag first, and only use the retry if it produced help.
        let mut reordered = args;
        reordered[1..argument.end].rotate_right(argument.len());
        let retry = cli.clone().try_get_matches_from_mut(reordered);
        if retry
            .as_ref()
            .is_err_and(|error| error.kind() == ErrorKind::DisplayHelp)
        {
            parsed = retry;
        }
    }
    let has_argument_error = parsed.as_ref().is_err_and(clap::Error::use_stderr);
    if repeated && !has_argument_error {
        return mode.present_parser_result(cli.error(
            ErrorKind::ArgumentConflict,
            "the argument '--mode <mode>' cannot be used multiple times",
        ));
    }

    match parsed {
        Ok(matches) => dispatch(mode, matches, &mut cli),
        Err(diagnostic) if includes_sensitive_arguments && diagnostic.use_stderr() => mode
            .present_command_result(Err(command::CommandError::Usage(
                "invalid command arguments. See 'gib storage add --help' for accepted options"
                    .to_owned(),
            ))),
        Err(diagnostic) => mode.present_parser_result(diagnostic),
    }
}

fn sensitive_argument(argument: &OsString) -> bool {
    let bytes = argument.as_encoded_bytes();
    let name = bytes.split(|byte| *byte == b'=').next().unwrap_or(bytes);
    matches!(
        name,
        b"--access-key"
            | b"--secret-key"
            | b"--username"
            | b"--password"
            | b"--endpoint"
            | b"--url"
    )
}

fn dispatch(mode: Mode, matches: ArgMatches, cli: &mut Command) -> ExitCode {
    match matches.subcommand() {
        Some((name, args)) => mode.present_command_result(command::run(mode, name, args)),
        None => {
            mode.present_help(&cli.render_long_help().to_string());
            ExitCode::SUCCESS
        }
    }
}
