use clap::{Arg, ArgMatches};
use gib_core::storage::{ValidatedStorage, WebDavSettings};

use super::{SensitiveOption, probe_with_retry, validate};
use crate::command::CommandError;
use crate::mode::Mode;

pub(super) fn arguments() -> [Arg; 3] {
    [
        SensitiveOption::Url
            .argument()
            .value_name("URL")
            .help("WebDAV collection URL (created if missing)"),
        SensitiveOption::Username
            .argument()
            .value_name("USERNAME")
            .help("WebDAV username"),
        SensitiveOption::Password
            .argument()
            .value_name("PASSWORD")
            .help("WebDAV password"),
    ]
}

pub(super) fn settings(mode: Mode, matches: &ArgMatches) -> Result<ValidatedStorage, CommandError> {
    let prompted = mode.can_prompt()
        && [
            SensitiveOption::Url.value(matches),
            SensitiveOption::Username.value(matches),
            SensitiveOption::Password.value(matches),
        ]
        .contains(&None);
    probe_with_retry(mode, prompted, || probe(mode, matches))
}

fn probe(mode: Mode, matches: &ArgMatches) -> Result<ValidatedStorage, CommandError> {
    let url = mode.resolve_text(
        SensitiveOption::Url.value(matches),
        "storage add",
        "--url <URL>",
        "WebDAV collection URL",
        |input| WebDavSettings::validate_url(input).map(|_| input.to_owned()),
    )?;
    let username = mode.resolve_text(
        SensitiveOption::Username.value(matches),
        "storage add",
        "--username <USERNAME>",
        "WebDAV username",
        |input| WebDavSettings::validate_username(input).map(|_| input.to_owned()),
    )?;
    let password = mode.resolve_secret(
        SensitiveOption::Password.value(matches),
        "storage add",
        "--password <PASSWORD>",
        "WebDAV password",
        |input| WebDavSettings::validate_password(input).map(|_| input.to_owned()),
    )?;

    let settings = WebDavSettings::new(&url, &username, &password)?;
    validate(ValidatedStorage::prepare_webdav(settings))
}
