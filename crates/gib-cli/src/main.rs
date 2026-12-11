mod command;
mod mode;
mod preferences;

use std::io::{self, IsTerminal};
use std::process::ExitCode;

use clap::error::ErrorKind;
use clap::{ArgMatches, ColorChoice, Command};
use mode::Mode;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().collect();
    let (mode, duplicate_mode) = Mode::from_args(&args);
    let mut cli = Command::new("gib")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Preserve and recover your file history")
        .arg_required_else_help(true)
        .arg(Mode::argument())
        .subcommand(command::config_command())
        .subcommand(command::whoami_command());
    if mode == Mode::Json
        || !io::stdout().is_terminal()
        || !io::stderr().is_terminal()
        || std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty())
    {
        cli = cli.color(ColorChoice::Never);
    }

    let parsed = cli.try_get_matches_from_mut(args);
    let has_argument_error = parsed.as_ref().is_err_and(clap::Error::use_stderr);
    if duplicate_mode && !has_argument_error {
        return mode.present_parser_result(cli.error(
            ErrorKind::ArgumentConflict,
            "the argument '--mode <mode>' cannot be used multiple times",
        ));
    }

    match parsed {
        Ok(matches) => dispatch(mode, matches, &mut cli),
        Err(diagnostic) => mode.present_parser_result(diagnostic),
    }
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
