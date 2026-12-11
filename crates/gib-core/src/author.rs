use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};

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
/// The address must have a domain with at least two dot-separated labels or
/// a bracketed IPv4 or IPv6 address literal.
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
        allow_domain_literal: true,
        minimum_sub_domains: 2,
        ..Options::default()
    };
    let email =
        EmailAddress::parse_with_options(address, options).map_err(|_| AuthorError::Email)?;
    let domain = email.domain();
    let valid_domain = match domain
        .strip_prefix('[')
        .and_then(|part| part.strip_suffix(']'))
    {
        Some(literal) => is_address_literal(literal),
        None => domain
            .chars()
            .all(|character| character.is_alphanumeric() || matches!(character, '-' | '.')),
    };
    if !valid_domain {
        return Err(AuthorError::Email);
    }
    Ok(author)
}

fn is_address_literal(literal: &str) -> bool {
    let Some((tag, address)) = literal.split_once(':') else {
        return parse_ipv4_literal(literal).is_some();
    };
    if !tag.eq_ignore_ascii_case("IPv6") {
        return false;
    }
    if address.contains('.') {
        // Normalize the embedded IPv4 part for Rust's IPv6 parser.
        let Some((prefix, suffix)) = address.rsplit_once(':') else {
            return false;
        };
        return parse_ipv4_literal(suffix)
            .is_some_and(|ipv4| format!("{prefix}:{ipv4}").parse::<Ipv6Addr>().is_ok());
    }
    address.parse::<Ipv6Addr>().is_ok()
}

fn parse_ipv4_literal(address: &str) -> Option<Ipv4Addr> {
    // SMTP allows up to three decimal digits per octet, including leading zeros.
    let mut parts = address.split('.');
    let mut octets = [0; 4];
    for octet in &mut octets {
        let digits = parts.next()?;
        if digits.len() > 3 || !digits.bytes().all(|digit| digit.is_ascii_digit()) {
            return None;
        }
        *octet = digits.parse().ok()?;
    }
    parts.next().is_none().then(|| Ipv4Addr::from(octets))
}
