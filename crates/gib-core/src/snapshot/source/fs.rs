use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::snapshot::UnsupportedSourceType;
use crate::snapshot::native::{EntryMetadata, Permissions, Timestamp};
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(super) use windows::{file_info, path_info};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(in crate::snapshot) struct Identity {
    volume: u64,
    file: u64,
    #[cfg(windows)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_high: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(in crate::snapshot) struct Fingerprint {
    pub identity: Option<Identity>,
    pub length: u64,
    pub modified: Option<Timestamp>,
    pub changed: Option<Timestamp>,
    pub readonly: bool,
    pub mode: Option<u16>,
}

impl Fingerprint {
    pub(in crate::snapshot) fn is_trustworthy(&self) -> bool {
        // A coarse change time cannot rule out two writes inside one timestamp tick.
        self.identity.is_some_and(|identity| {
            #[cfg(windows)]
            if identity.file_high.is_some() {
                return true;
            }
            identity.file != 0
        }) && self.modified.is_some()
            && self.changed.is_some_and(|changed| changed.nanos != 0)
    }

    pub(super) fn file_metadata(&self, _name: &OsStr) -> EntryMetadata {
        #[cfg(not(windows))]
        let permissions = self.mode.map(Permissions::Unix);
        #[cfg(windows)]
        let permissions = Some(Permissions::Windows {
            readonly: self.readonly,
            executable: Path::new(_name)
                .extension()
                .and_then(OsStr::to_str)
                .is_some_and(|ext| {
                    ["exe", "bat", "cmd", "com", "msi", "ps1"]
                        .iter()
                        .any(|known| ext.eq_ignore_ascii_case(known))
                }),
        });
        EntryMetadata {
            permissions,
            modified: self.modified,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Kind {
    Directory,
    Regular,
    Symlink { directory: bool },
    Unsupported(UnsupportedSourceType),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Info {
    pub kind: Kind,
    pub fingerprint: Fingerprint,
}

impl Info {
    pub(super) fn is_same_directory(self, other: Self) -> bool {
        self.kind == Kind::Directory
            && other.kind == Kind::Directory
            && self.fingerprint.identity == other.fingerprint.identity
    }
}

pub(super) struct Directory {
    #[cfg(unix)]
    handle: std::fs::File,
    #[cfg(not(any(unix, windows)))]
    path: PathBuf,
    #[cfg(windows)]
    handle: crate::windows_directory::PinnedDirectory,
}

impl Directory {
    #[cfg(not(windows))]
    pub(super) fn root(path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        {
            // The canonical pathname can still race before we get a handle.
            // Open each component without following a newly substituted link.
            Self {
                handle: open_directory(rustix::fs::CWD, "/")?,
            }
            .open_relative(path.strip_prefix("/").map_err(io::Error::other)?)
        }
        #[cfg(not(unix))]
        {
            if path.canonicalize()? != path || !std::fs::symlink_metadata(path)?.is_dir() {
                return Err(io::Error::other("Source root changed"));
            }
            Ok(Self {
                path: path.to_owned(),
            })
        }
    }

    pub(super) fn open_relative(&self, path: &Path) -> io::Result<Self> {
        let mut directory = self.clone_handle()?;
        for part in path.components() {
            let Component::Normal(name) = part else {
                return Err(io::Error::other("Invalid source directory component"));
            };
            directory = directory.open_child(name)?;
        }
        Ok(directory)
    }
}

#[cfg(unix)]
fn open_directory(
    parent: impl std::os::fd::AsFd,
    name: impl rustix::path::Arg,
) -> io::Result<std::fs::File> {
    use rustix::fs::{Mode, OFlags, openat};

    #[cfg(target_os = "linux")]
    let access = OFlags::PATH;
    #[cfg(not(target_os = "linux"))]
    let access = OFlags::RDONLY;
    Ok(openat(
        parent,
        name,
        access | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

#[cfg(unix)]
impl Directory {
    fn clone_handle(&self) -> io::Result<Self> {
        Ok(Self {
            handle: self.handle.try_clone()?,
        })
    }

    fn open_child(&self, name: &OsStr) -> io::Result<Self> {
        Ok(Self {
            handle: open_directory(&self.handle, name)?,
        })
    }

    pub(super) fn info(&self) -> io::Result<Info> {
        file_info(&self.handle)
    }

    pub(super) fn entry_info(&self, name: &OsStr) -> io::Result<Info> {
        use rustix::fs::{AtFlags, statat};
        Ok(unix_info(statat(
            &self.handle,
            name,
            AtFlags::SYMLINK_NOFOLLOW,
        )?))
    }

    pub(super) fn names(&self) -> io::Result<impl Iterator<Item = io::Result<OsString>> + use<>> {
        use rustix::fs::Dir;
        use std::os::unix::ffi::OsStringExt;
        #[cfg(target_os = "linux")]
        let entries = {
            use rustix::fs::{Mode, OFlags, openat};
            // A directory in the scan needs read access only when enumerated.
            Dir::new(openat(
                &self.handle,
                ".",
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?)?
        };
        #[cfg(not(target_os = "linux"))]
        let entries = Dir::read_from(&self.handle)?;
        Ok(entries.filter_map(|result| match result {
            Ok(entry) if matches!(entry.file_name().to_bytes(), b"." | b"..") => None,
            Ok(entry) => Some(Ok(OsString::from_vec(
                entry.file_name().to_bytes().to_vec(),
            ))),
            Err(error) => Some(Err(error.into())),
        }))
    }

    pub(super) fn open_file(&self, name: &OsStr) -> io::Result<std::fs::File> {
        use rustix::fs::{Mode, OFlags, openat};
        Ok(openat(
            &self.handle,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?
        .into())
    }

    pub(super) fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
        use std::os::unix::ffi::OsStringExt;
        let target = rustix::fs::readlinkat(&self.handle, name, Vec::new())?;
        Ok(OsString::from_vec(target.into_bytes()).into())
    }
}

#[cfg(unix)]
pub(super) fn path_info(path: &Path) -> io::Result<Info> {
    Ok(unix_info(rustix::fs::stat(path)?))
}

#[cfg(not(any(unix, windows)))]
pub(super) fn path_info(path: &Path) -> io::Result<Info> {
    Ok(platform_info(std::fs::metadata(path)?))
}

#[cfg(unix)]
pub(super) fn file_info(file: &std::fs::File) -> io::Result<Info> {
    Ok(unix_info(rustix::fs::fstat(file)?))
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // Stat field widths vary by Unix target.
fn unix_info(stat: rustix::fs::Stat) -> Info {
    use rustix::fs::FileType;
    let kind = match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => Kind::Directory,
        FileType::RegularFile => Kind::Regular,
        FileType::Symlink => Kind::Symlink { directory: false },
        FileType::Fifo => Kind::Unsupported(UnsupportedSourceType::Fifo),
        FileType::Socket => Kind::Unsupported(UnsupportedSourceType::Socket),
        FileType::CharacterDevice => Kind::Unsupported(UnsupportedSourceType::CharacterDevice),
        FileType::BlockDevice => Kind::Unsupported(UnsupportedSourceType::BlockDevice),
        _ => Kind::Unsupported(UnsupportedSourceType::Other),
    };
    let mode = (stat.st_mode & 0o777) as u16;
    Info {
        kind,
        fingerprint: Fingerprint {
            identity: Some(Identity {
                volume: stat.st_dev as u64,
                file: stat.st_ino as u64,
            }),
            length: stat.st_size as u64,
            modified: Some(Timestamp {
                seconds: stat.st_mtime as i64,
                nanos: stat.st_mtime_nsec as u32,
            }),
            changed: Some(Timestamp {
                seconds: stat.st_ctime as i64,
                nanos: stat.st_ctime_nsec as u32,
            }),
            readonly: mode & 0o222 == 0,
            mode: Some(mode),
        },
    }
}

#[cfg(not(any(unix, windows)))]
impl Directory {
    fn clone_handle(&self) -> io::Result<Self> {
        Self::root(&self.path)
    }

    fn open_child(&self, name: &OsStr) -> io::Result<Self> {
        Self::root(&self.path.join(name))
    }

    pub(super) fn info(&self) -> io::Result<Info> {
        Ok(platform_info(std::fs::symlink_metadata(&self.path)?))
    }

    pub(super) fn entry_info(&self, name: &OsStr) -> io::Result<Info> {
        Ok(platform_info(std::fs::symlink_metadata(
            self.path.join(name),
        )?))
    }

    pub(super) fn names(&self) -> io::Result<impl Iterator<Item = io::Result<OsString>> + use<>> {
        self.clone_handle()?;
        Ok(std::fs::read_dir(&self.path)?.map(|entry| entry.map(|entry| entry.file_name())))
    }

    pub(super) fn open_file(&self, name: &OsStr) -> io::Result<std::fs::File> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        self.clone_handle()?;
        let file = options.open(self.path.join(name))?;
        self.clone_handle()?;
        Ok(file)
    }

    pub(super) fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
        self.clone_handle()?;
        std::fs::read_link(self.path.join(name))
    }
}

#[cfg(not(any(unix, windows)))]
pub(super) fn file_info(file: &std::fs::File) -> io::Result<Info> {
    Ok(platform_info(file.metadata()?))
}

#[cfg(not(unix))]
fn platform_info(metadata: std::fs::Metadata) -> Info {
    let file_type = metadata.file_type();
    let kind = if file_type.is_symlink() {
        #[cfg(windows)]
        use std::os::windows::fs::FileTypeExt;
        Kind::Symlink {
            #[cfg(windows)]
            directory: file_type.is_symlink_dir(),
            #[cfg(not(windows))]
            directory: false,
        }
    } else if file_type.is_dir() {
        Kind::Directory
    } else if file_type.is_file() {
        Kind::Regular
    } else {
        Kind::Unsupported(UnsupportedSourceType::Other)
    };
    Info {
        kind,
        fingerprint: Fingerprint {
            // The portable metadata API doesn't expose a reliable file ID and change time.
            identity: None,
            length: metadata.len(),
            modified: metadata.modified().ok().and_then(Timestamp::from_system),
            changed: metadata.created().ok().and_then(Timestamp::from_system),
            readonly: metadata.permissions().readonly(),
            mode: None,
        },
    }
}
