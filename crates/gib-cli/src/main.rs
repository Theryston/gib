mod mode;

use std::io::{self, IsTerminal};
use std::process::ExitCode;

use clap::{ArgMatches, ColorChoice, Command};
use mode::Mode;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().collect();
    let mode = Mode::from_args(&args);
    let mut cli = Command::new("gib")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Preserve and recover your file history")
        .arg_required_else_help(true)
        .arg(Mode::argument());
    if !io::stdout().is_terminal() || !io::stderr().is_terminal() {
        cli = cli.color(ColorChoice::Never);
    }

    match cli.try_get_matches_from_mut(args) {
        Ok(matches) => dispatch(mode, matches, &mut cli),
        Err(diagnostic) => mode.present_parser_result(diagnostic),
    }
}

fn dispatch(mode: Mode, _matches: ArgMatches, cli: &mut Command) -> ExitCode {
    mode.present_help(&cli.render_long_help().to_string());
    ExitCode::SUCCESS
}
