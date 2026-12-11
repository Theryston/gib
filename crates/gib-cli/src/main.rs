use clap::Command;

fn main() {
    Command::new("gib")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Preserve and recover your file history")
        .arg_required_else_help(true)
        .get_matches();
}
