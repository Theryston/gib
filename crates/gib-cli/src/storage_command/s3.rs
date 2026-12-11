use clap::{Arg, ArgMatches};
use gib_core::storage::{S3Settings, ValidatedStorage};

use super::{SensitiveOption, argument, probe_with_retry, validate};
use crate::command::CommandError;
use crate::mode::Mode;

const ADD: &str = "storage add";

pub(super) fn arguments() -> [Arg; 5] {
    [
        Arg::new("region")
            .long("region")
            .short('r')
            .value_name("REGION")
            .help("S3 signing region"),
        Arg::new("bucket")
            .long("bucket")
            .short('b')
            .value_name("BUCKET")
            .help("S3 bucket name"),
        SensitiveOption::AccessKey
            .argument()
            .value_name("KEY")
            .help("S3 access key"),
        SensitiveOption::SecretKey
            .argument()
            .value_name("KEY")
            .help("S3 secret key"),
        SensitiveOption::Endpoint
            .argument()
            .value_name("URL")
            .help("Optional S3-compatible endpoint"),
    ]
}

pub(super) fn settings(mode: Mode, matches: &ArgMatches) -> Result<ValidatedStorage, CommandError> {
    let prompted = mode.can_prompt()
        && [
            argument(matches, "region"),
            argument(matches, "bucket"),
            SensitiveOption::AccessKey.value(matches),
            SensitiveOption::SecretKey.value(matches),
        ]
        .contains(&None);
    probe_with_retry(mode, prompted, || probe(mode, matches, prompted))
}

fn probe(
    mode: Mode,
    matches: &ArgMatches,
    prompted: bool,
) -> Result<ValidatedStorage, CommandError> {
    let region = mode.resolve_text(
        argument(matches, "region"),
        ADD,
        "--region <REGION>",
        "S3 region",
        |input| S3Settings::validate_region(input).map(|_| input.to_owned()),
    )?;
    let bucket = mode.resolve_text(
        argument(matches, "bucket"),
        ADD,
        "--bucket <BUCKET>",
        "S3 bucket",
        |input| S3Settings::validate_bucket(input).map(|_| input.to_owned()),
    )?;
    let access_key = mode.resolve_text(
        SensitiveOption::AccessKey.value(matches),
        ADD,
        "--access-key <KEY>",
        "S3 access key",
        |input| S3Settings::validate_access_key(input).map(|_| input.to_owned()),
    )?;
    let secret_key = mode.resolve_secret(
        SensitiveOption::SecretKey.value(matches),
        ADD,
        "--secret-key <KEY>",
        "S3 secret key",
        |input| S3Settings::validate_secret_key(input).map(|_| input.to_owned()),
    )?;
    let endpoint = SensitiveOption::Endpoint.value(matches);
    let use_default = endpoint.is_none();
    let endpoint = if !use_default || prompted {
        mode.resolve_text(
            endpoint,
            ADD,
            "--endpoint <URL>",
            "Custom S3 endpoint (leave blank for AWS)",
            move |input| {
                if use_default && input.is_empty() {
                    Ok(None)
                } else {
                    S3Settings::validate_endpoint(input).map(|_| Some(input.to_owned()))
                }
            },
        )?
    } else {
        None
    };
    let settings = S3Settings::new(
        &region,
        &bucket,
        &access_key,
        &secret_key,
        endpoint.as_deref(),
    )?;
    validate(ValidatedStorage::s3(settings))
}
