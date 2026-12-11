use std::ffi::{OsStr, OsString};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use super::SnapshotError;

/// Keep the existing UTF-8 representation and tag native names which need it.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum NativeString {
    Text(String),
    Native(NativeEncoding),
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum NativeEncoding {
    UnixBytes(String),
    WindowsWide(Vec<u16>),
}

impl NativeString {
    pub(super) fn from_os(value: &OsStr) -> Self {
        if let Some(value) = value.to_str() {
            return Self::Text(value.to_owned());
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            Self::Native(NativeEncoding::UnixBytes(hex::encode(value.as_bytes())))
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            Self::Native(NativeEncoding::WindowsWide(value.encode_wide().collect()))
        }
        #[cfg(not(any(unix, windows)))]
        Self::Text(value.to_string_lossy().into_owned())
    }

    // A prefix key whose byte order matches the derived name order.
    pub(super) fn ordering_key(&self) -> Vec<u8> {
        match self {
            Self::Text(value) => [vec![0], value.as_bytes().to_vec()].concat(),
            Self::Native(NativeEncoding::UnixBytes(value)) => {
                [vec![1], value.as_bytes().to_vec()].concat()
            }
            Self::Native(NativeEncoding::WindowsWide(value)) => std::iter::once(2)
                .chain(value.iter().flat_map(|unit| unit.to_be_bytes()))
                .collect(),
        }
    }

    pub(super) fn to_os(&self) -> Result<OsString, SnapshotError> {
        let invalid = || SnapshotError::Integrity("unrepresentable native path".to_owned());
        match self {
            Self::Text(value) => Ok(value.into()),
            #[cfg(unix)]
            Self::Native(NativeEncoding::UnixBytes(value)) => {
                use std::os::unix::ffi::OsStringExt;
                Ok(OsString::from_vec(
                    hex::decode(value).map_err(|_| invalid())?,
                ))
            }
            #[cfg(windows)]
            Self::Native(NativeEncoding::WindowsWide(value)) => {
                use std::os::windows::ffi::OsStringExt;
                Ok(OsString::from_wide(value))
            }
            Self::Native(_) => Err(invalid()),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Timestamp {
    pub seconds: i64,
    pub nanos: u32,
}

impl Timestamp {
    #[cfg(not(unix))]
    pub(super) fn from_system(time: SystemTime) -> Option<Self> {
        let (seconds, nanos) = match time.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(duration) => (i128::from(duration.as_secs()), duration.subsec_nanos()),
            Err(error) => {
                let duration = error.duration();
                let nanos = duration.subsec_nanos();
                if nanos == 0 {
                    (-i128::from(duration.as_secs()), 0)
                } else {
                    (-i128::from(duration.as_secs()) - 1, 1_000_000_000 - nanos)
                }
            }
        };
        Some(Self {
            seconds: seconds.try_into().ok()?,
            nanos,
        })
    }

    pub(super) fn to_system(self) -> Option<SystemTime> {
        if self.nanos >= 1_000_000_000 {
            return None;
        }
        let time = if self.seconds >= 0 {
            SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(self.seconds as u64))
        } else {
            SystemTime::UNIX_EPOCH.checked_sub(Duration::from_secs(self.seconds.unsigned_abs()))
        }?;
        time.checked_add(Duration::from_nanos(u64::from(self.nanos)))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Permissions {
    Unix(u16),
    Windows { readonly: bool, executable: bool },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct EntryMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Permissions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<Timestamp>,
}

impl EntryMetadata {
    pub(super) fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}
