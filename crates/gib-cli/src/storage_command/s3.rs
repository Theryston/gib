use clap::{Arg, ArgMatches};
use gib_core::storage::{S3Settings, StorageSettings};

use super::{argument, validate};
use crate::command::CommandError;
use crate::mode::Mode;

const ADD: &str = "storage add";

pub(super) fn arguments() -> [Arg; 5] {
    [
        Arg::new("region")
            .long("region")
            .value_name("REGION")
            .help("S3 signing region"),
        Arg::new("bucket")
            .long("bucket")
            .value_name("BUCKET")
            .help("S3 bucket name"),
        Arg::new("access-key")
            .long("access-key")
            .value_name("KEY")
            .help("S3 access key"),
        Arg::new("secret-key")
            .long("secret-key")
            .value_name("KEY")
            .help("S3 secret key"),
        Arg::new("endpoint")
            .long("endpoint")
            .value_name("URL")
            .help("Optional S3-compatible endpoint"),
    ]
}

pub(super) fn settings(mode: Mode, matches: &ArgMatches) -> Result<StorageSettings, CommandError> {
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
        argument(matches, "access-key"),
        ADD,
        "--access-key <KEY>",
        "S3 access key",
        |input| S3Settings::validate_access_key(input).map(|_| input.to_owned()),
    )?;
    let secret_key = mode.resolve_secret(
        argument(matches, "secret-key"),
        ADD,
        "--secret-key <KEY>",
        "S3 secret key",
        |input| S3Settings::validate_secret_key(input).map(|_| input.to_owned()),
    )?;
    let endpoint = argument(matches, "endpoint");
    let use_default = endpoint.is_none();
    let endpoint = if !use_default || mode.can_prompt() {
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
    validate(StorageSettings::s3(settings))
}
