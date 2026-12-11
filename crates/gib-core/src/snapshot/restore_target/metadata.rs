use std::fs::{File, Metadata, Permissions};
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use super::super::native::{EntryMetadata, Permissions as RecordedPermissions, Timestamp};
use super::super::{RestoreWarningKind, SnapshotError, at};

pub(super) struct Projection {
    #[cfg(unix)]
    mode: Option<u32>,
    #[cfg(windows)]
    readonly: Option<bool>,
    modified: Option<(Timestamp, SystemTime)>,
    pub(super) permissions_warning: Option<RestoreWarningKind>,
}

impl Projection {
    pub(super) fn new(
        path: &Path,
        metadata: EntryMetadata,
        directory: bool,
    ) -> Result<Self, SnapshotError> {
        if matches!(metadata.permissions, Some(RecordedPermissions::Unix(mode) | RecordedPermissions::Legacy(mode)) if mode > 0o777)
        {
            return Err(SnapshotError::Integrity(format!(
                "invalid permissions for {}",
                path.display()
            )));
        }
        let modified = metadata
            .modified
            .map(|timestamp| {
                timestamp
                    .to_system()
                    .map(|time| (timestamp, time))
                    .ok_or_else(|| {
                        SnapshotError::Integrity(format!(
                            "invalid modification time for {}",
                            path.display()
                        ))
                    })
            })
            .transpose()?;
        #[cfg(unix)]
        {
            let mode = metadata.permissions.map(|permissions| match permissions {
                RecordedPermissions::Unix(mode) | RecordedPermissions::Legacy(mode) => {
                    u32::from(mode)
                }
                RecordedPermissions::Windows {
                    readonly,
                    executable,
                } => (if readonly { 0o444 } else { 0o644 }) | if executable { 0o111 } else { 0 },
            });
            let _ = directory;
            Ok(Self {
                mode,
                modified,
                permissions_warning: None,
            })
        }
        #[cfg(windows)]
        {
            let mut permissions_warning = None;
            let readonly = if directory {
                None
            } else {
                metadata.permissions.map(|permissions| match permissions {
                    RecordedPermissions::Unix(mode) | RecordedPermissions::Legacy(mode) => {
                        permissions_warning = Some(RestoreWarningKind::ReadonlyProjection);
                        mode & 0o222 == 0
                    }
                    RecordedPermissions::Windows { readonly, .. } => readonly,
                })
            };
            Ok(Self {
                readonly,
                modified,
                permissions_warning,
            })
        }
    }

    pub(super) fn matches(&self, metadata: &Metadata) -> io::Result<bool> {
        if let Some((_, modified)) = self.modified
            && metadata.modified()? != modified
        {
            return Ok(false);
        }
        Ok(self.matches_permissions(&metadata.permissions()))
    }

    #[cfg(unix)]
    fn matches_permissions(&self, permissions: &Permissions) -> bool {
        use std::os::unix::fs::PermissionsExt;
        self.mode
            .is_none_or(|mode| permissions.mode() & 0o777 == mode)
    }

    #[cfg(windows)]
    fn matches_permissions(&self, permissions: &Permissions) -> bool {
        self.readonly
            .is_none_or(|readonly| permissions.readonly() == readonly)
    }

    pub(super) fn apply(
        &self,
        path: &Path,
        file: &File,
    ) -> Result<Option<RestoreWarningKind>, SnapshotError> {
        let mut permissions = at(path, file.metadata())?.permissions();
        if !self.matches_permissions(&permissions) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                permissions.set_mode(self.mode.expect("permission projection differs"));
            }
            #[cfg(windows)]
            permissions.set_readonly(self.readonly.expect("permission projection differs"));
            at(path, file.set_permissions(permissions))?;
        }
        if !self.matches_permissions(&at(path, file.metadata())?.permissions()) {
            return Err(SnapshotError::io(
                path,
                io::Error::other("Restored permissions could not be verified"),
            ));
        }
        self.modified
            .map(|(recorded, time)| at(path, set_modified(file, recorded, time)))
            .transpose()
            .map(Option::flatten)
    }
}

fn set_modified(
    file: &File,
    recorded: Timestamp,
    requested: SystemTime,
) -> io::Result<Option<RestoreWarningKind>> {
    let unverifiable = || io::Error::other("Restored modification time could not be verified");
    file.set_modified(requested)?;
    let actual = file.metadata()?.modified()?;
    let requested_nanos = timestamp_nanos(recorded);
    let actual_nanos = nanos_since_epoch(actual).ok_or_else(unverifiable)?;
    if actual_nanos == requested_nanos {
        return Ok(None);
    }
    let probe_delta = Duration::new(4, 137_729);
    let probe_nanos = u64::from(recorded.nanos) + probe_delta.as_nanos() as u64;
    let probe = Timestamp {
        seconds: recorded
            .seconds
            .checked_add((probe_nanos / 1_000_000_000) as i64)
            .ok_or_else(unverifiable)?,
        nanos: (probe_nanos % 1_000_000_000) as u32,
    }
    .to_system()
    .ok_or_else(unverifiable)?;
    // Check that a second, distinct value shows the same precision loss.
    // An unrelated or unchanged timestamp is a verification failure.
    let ticks = [
        100,
        1_000,
        10_000,
        100_000,
        1_000_000,
        10_000_000,
        100_000_000,
        1_000_000_000,
        2_000_000_000,
    ];
    if !ticks
        .iter()
        .any(|&tick| truncate(requested_nanos, tick) == actual_nanos)
    {
        return Err(unverifiable());
    }
    file.set_modified(probe)?;
    let probe_actual = nanos_since_epoch(file.metadata()?.modified()?).ok_or_else(unverifiable)?;
    let probe_requested = requested_nanos + probe_delta.as_nanos() as i128;
    let tick = ticks
        .into_iter()
        .find(|&tick| {
            truncate(requested_nanos, tick) == actual_nanos
                && truncate(probe_requested, tick) == probe_actual
        })
        .ok_or_else(unverifiable)?;
    file.set_modified(actual)?;
    if file.metadata()?.modified()? != actual {
        return Err(unverifiable());
    }
    Ok(Some(RestoreWarningKind::TimestampPrecision {
        precision_nanos: tick as u32,
    }))
}

fn nanos_since_epoch(time: SystemTime) -> Option<i128> {
    Timestamp::from_system(time).map(timestamp_nanos)
}

fn timestamp_nanos(timestamp: Timestamp) -> i128 {
    i128::from(timestamp.seconds) * 1_000_000_000 + i128::from(timestamp.nanos)
}

fn truncate(nanos: i128, tick: i128) -> i128 {
    nanos.div_euclid(tick) * tick
}
