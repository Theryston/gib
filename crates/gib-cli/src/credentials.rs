use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use clap::ArgMatches;
use gib_core::{Repository, RepositoryAccess, RepositoryProtection, Storage};
use inquire::{Password, PasswordDisplayMode, validator::Validation};
use zeroize::Zeroizing;

use crate::command::CommandError;
use crate::mode::Mode;
use crate::snapshot_command::run;
use crate::terminal::prompt_render;

pub(crate) const PASSWORD_FILE: &str = "password-file";
const MAX_PASSWORD_SIZE: usize = RepositoryAccess::MAX_PASSWORD_BYTES;

pub(crate) fn repository_access(
    mode: Mode,
    args: &ArgMatches,
    storage: &Storage,
    encrypt: bool,
) -> Result<RepositoryAccess, CommandError> {
    let access = if encrypt {
        RepositoryAccess::default().encrypt_on_creation()
    } else {
        RepositoryAccess::default()
    };
    if let Some(path) = args.get_one::<PathBuf>(PASSWORD_FILE) {
        return Ok(access.with_password(read_password_file(path)?));
    }
    if !mode.can_prompt() {
        return Ok(access);
    }
    let protection = run(async { Ok(Repository::protection(storage).await?) })?;
    let creating = encrypt && protection == RepositoryProtection::Uninitialized;
    if !creating && protection != RepositoryProtection::Encrypted {
        return Ok(access);
    }
    let prompt = Password::new(if creating {
        "New repository password"
    } else {
        "Repository password"
    })
    .with_display_mode(PasswordDisplayMode::Hidden)
    .with_custom_confirmation_message("Confirm repository password")
    .with_render_config(prompt_render())
    .with_validator(|input: &str| {
        Ok(if valid_password_length(input.len()) {
            Validation::Valid
        } else {
            Validation::Invalid(password_length_error().into())
        })
    });
    let prompt = if creating {
        prompt
    } else {
        prompt.without_confirmation()
    };
    let password = prompt.prompt().map_err(CommandError::Prompt)?;
    Ok(access.with_password(password.into_bytes()))
}

pub(crate) fn read_password_file(path: &Path) -> Result<Vec<u8>, CommandError> {
    let mut bytes = Zeroizing::new(Vec::new());
    let unreadable = |_| CommandError::Usage("Could not read --password-file".into());
    let limit = (MAX_PASSWORD_SIZE + 3) as u64;
    if path.as_os_str() == "-" {
        io::stdin()
            .lock()
            .take(limit)
            .read_to_end(&mut bytes)
            .map_err(unreadable)?;
    } else {
        File::open(path)
            .map_err(unreadable)?
            .take(limit)
            .read_to_end(&mut bytes)
            .map_err(unreadable)?;
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    }
    if !valid_password_length(bytes.len()) {
        return Err(CommandError::Usage(password_length_error()));
    }
    Ok(std::mem::take(&mut bytes))
}

pub(crate) fn valid_password_length(length: usize) -> bool {
    (1..=MAX_PASSWORD_SIZE).contains(&length)
}

pub(crate) fn password_length_error() -> String {
    format!("A repository password must contain 1 to {MAX_PASSWORD_SIZE} bytes")
}
