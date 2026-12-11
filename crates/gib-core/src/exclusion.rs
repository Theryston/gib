use std::borrow::Borrow;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::str::FromStr;

/// A literal entry name to omit at every depth below a backup source root.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct BackupExclusion(OsString);

impl Borrow<OsStr> for BackupExclusion {
    fn borrow(&self) -> &OsStr {
        &self.0
    }
}

impl FromStr for BackupExclusion {
    type Err = BackupExclusionError;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        if name.is_empty() || matches!(name, "." | "..") || name.contains(['/', '\\', '\0']) {
            return Err(BackupExclusionError);
        }
        Ok(Self(name.into()))
    }
}

/// An exclusion that is not a single literal entry name.
#[derive(Clone, Copy, Debug)]
pub struct BackupExclusionError;

impl fmt::Display for BackupExclusionError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str("expected a literal name without any path separators")
    }
}

impl std::error::Error for BackupExclusionError {}
