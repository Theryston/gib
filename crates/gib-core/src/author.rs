use std::fmt;

use email_address::{EmailAddress, Options};

/// The reason an author did not have the expected name and email format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuthorError {
    /// The author was missing a display name or angle-bracket delimiters.
    Format,
    /// The author contained a control character or line break.
    ControlCharacter,
    /// The address or its domain was malformed.
    Email,
}

impl fmt::Display for AuthorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Format => "expected an author in the form Name <email>",
            Self::ControlCharacter => "the author cannot contain line breaks or control characters",
            Self::Email => "expected a valid email address inside the angle brackets",
        })
    }
}

impl std::error::Error for AuthorError {}

/// Validates a display name and address in the form `Name <email>`.
///
/// Returns the input with surrounding whitespace removed. The display name,
/// address and whitespace inside that boundary retain their original spelling.
/// The address must have a domain with at least two dot-separated labels.
///
/// # Errors
///
/// Returns an [`AuthorError`] for a missing name or delimiters, a malformed
/// address, or any line break or control character in the input.
pub fn validate_author(input: &str) -> Result<&str, AuthorError> {
    if input
        .chars()
        .any(|character| character.is_control() || matches!(character, '\u{2028}' | '\u{2029}'))
    {
        return Err(AuthorError::ControlCharacter);
    }

    let author = input.trim();
    let (name, address) = author
        .strip_suffix('>')
        .and_then(|author| author.split_once('<'))
        .ok_or(AuthorError::Format)?;
    if name.trim().is_empty() || name.contains('>') {
        return Err(AuthorError::Format);
    }

    let options = Options {
        allow_display_text: false,
        allow_domain_literal: false,
        minimum_sub_domains: 2,
        ..Options::default()
    };
    let email =
        EmailAddress::parse_with_options(address, options).map_err(|_| AuthorError::Email)?;
    if !email
        .domain()
        .chars()
        .all(|character| character.is_alphanumeric() || matches!(character, '-' | '.'))
    {
        return Err(AuthorError::Email);
    }
    Ok(author)
}
