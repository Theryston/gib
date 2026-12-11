use clap::{Arg, ArgMatches};
use gib_core::storage::{StorageSettings, WebDavSettings};

use super::{argument, validate};
use crate::command::CommandError;
use crate::mode::Mode;

pub(super) fn arguments() -> [Arg; 3] {
    [
        Arg::new("url")
            .long("url")
            .value_name("URL")
            .help("WebDAV collection URL"),
        Arg::new("username")
            .long("username")
            .value_name("USERNAME")
            .help("WebDAV username"),
        Arg::new("password")
            .long("password")
            .value_name("PASSWORD")
            .allow_hyphen_values(true)
            .help("WebDAV password"),
    ]
}

pub(super) fn settings(mode: Mode, matches: &ArgMatches) -> Result<StorageSettings, CommandError> {
    let url = mode.resolve_text(
        argument(matches, "url"),
        "storage add",
        "--url <URL>",
        "WebDAV collection URL",
        |input| WebDavSettings::validate_url(input).map(|_| input.to_owned()),
    )?;
    let username = mode.resolve_text(
        argument(matches, "username"),
        "storage add",
        "--username <USERNAME>",
        "WebDAV username",
        |input| WebDavSettings::validate_username(input).map(|_| input.to_owned()),
    )?;
    let password = mode.resolve_secret(
        argument(matches, "password"),
        "storage add",
        "--password <PASSWORD>",
        "WebDAV password",
        |input| WebDavSettings::validate_password(input).map(|_| input.to_owned()),
    )?;

    let settings = WebDavSettings::new(&url, &username, &password)?;
    validate(StorageSettings::webdav(settings))
}
