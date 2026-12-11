use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::sync::Arc;

use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_READ_ATTRIBUTES,
    FILE_SHARE_READ, FILE_TRAVERSE, FileBasicInfo, FileIdInfo, GetFileInformationByHandle,
    GetFileInformationByHandleEx,
};

use super::{
    Component, Directory, Identity, Info, Kind, OsStr, OsString, Path, PathBuf, Timestamp,
};

pub(super) struct DirectoryHandle {
    file: File,
    _parent: Option<Arc<Self>>,
}

impl Directory {
    pub(in crate::snapshot::source) fn root(path: &Path) -> io::Result<Self> {
        let mut components = path.components();
        let (Some(Component::Prefix(prefix)), Some(Component::RootDir)) =
            (components.next(), components.next())
        else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected an absolute source path",
            ));
        };
        let mut volume = PathBuf::from(prefix.as_os_str());
        volume.push(r"\");
        Self::pin(volume, None)?.open_relative(components.as_path())
    }

    fn pin(path: PathBuf, parent: Option<Arc<DirectoryHandle>>) -> io::Result<Self> {
        // Keep each ancestor open without write or delete sharing. Path-based
        // enumeration and read_link then run with that entire chain pinned.
        let file = metadata_options()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_TRAVERSE)
            .share_mode(FILE_SHARE_READ)
            .open(&path)?;
        let metadata = file.metadata()?;
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other("Source directory changed"));
        }
        Ok(Self {
            path,
            handle: Arc::new(DirectoryHandle {
                file,
                _parent: parent,
            }),
        })
    }

    pub(super) fn clone_handle(&self) -> io::Result<Self> {
        Ok(Self {
            path: self.path.clone(),
            handle: Arc::clone(&self.handle),
        })
    }

    pub(super) fn open_child(&self, name: &OsStr) -> io::Result<Self> {
        Self::pin(self.path.join(name), Some(Arc::clone(&self.handle)))
    }

    pub(in crate::snapshot::source) fn info(&self) -> io::Result<Info> {
        file_info(&self.handle.file)
    }

    pub(in crate::snapshot::source) fn entry_info(&self, name: &OsStr) -> io::Result<Info> {
        path_info(&self.path.join(name))
    }

    pub(in crate::snapshot::source) fn names(
        &self,
    ) -> io::Result<impl Iterator<Item = io::Result<OsString>> + use<>> {
        Ok(fs::read_dir(&self.path)?.map(|entry| entry.map(|entry| entry.file_name())))
    }

    pub(in crate::snapshot::source) fn open_file(&self, name: &OsStr) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.path.join(name))
    }

    pub(in crate::snapshot::source) fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
        fs::read_link(self.path.join(name))
    }
}

fn metadata_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    options
}

pub(in crate::snapshot::source) fn path_info(path: &Path) -> io::Result<Info> {
    file_info(&metadata_options().open(path)?)
}

pub(in crate::snapshot::source) fn file_info(file: &File) -> io::Result<Info> {
    let metadata = file.metadata()?;
    let reparse = metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    let mut info = super::platform_info(metadata);
    if reparse && !matches!(info.kind, Kind::Symlink { .. }) {
        info.kind = Kind::Unsupported(super::UnsupportedSourceType::Other);
    }
    let handle = file.as_raw_handle();
    let mut id = FILE_ID_INFO::default();
    // The structure and information class are the documented pair and the
    // File owns the handle for the duration of the query.
    if unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            std::ptr::from_mut(&mut id).cast(),
            std::mem::size_of_val(&id) as u32,
        )
    } != 0
    {
        let bytes = id.FileId.Identifier;
        let high = u64::from_le_bytes(bytes[8..].try_into().expect("eight ID bytes"));
        info.fingerprint.identity = Some(Identity {
            volume: id.VolumeSerialNumber,
            file: u64::from_le_bytes(bytes[..8].try_into().expect("eight ID bytes")),
            file_high: (high != 0).then_some(high),
        });
        info.fingerprint.changed = change_time(file);
    } else {
        let mut legacy = BY_HANDLE_FILE_INFORMATION::default();
        // Older filesystems may only implement the classic 64-bit identity.
        if unsafe { GetFileInformationByHandle(handle, &mut legacy) } == 0 {
            return Err(io::Error::last_os_error());
        }
        info.fingerprint.identity = Some(Identity {
            volume: u64::from(legacy.dwVolumeSerialNumber),
            file: u64::from(legacy.nFileIndexHigh) << 32 | u64::from(legacy.nFileIndexLow),
            file_high: None,
        });
        // Reuse requires the full identity and a real change time.
        info.fingerprint.changed = None;
    }
    info.fingerprint.identity = info
        .fingerprint
        .identity
        .filter(|identity| identity.file != 0 || identity.file_high.is_some());
    if info.kind == Kind::Directory && info.fingerprint.identity.is_none() {
        return Err(io::Error::other(
            "Windows source directory has no stable file identity",
        ));
    }
    Ok(info)
}

fn change_time(file: &File) -> Option<Timestamp> {
    let mut basic = FILE_BASIC_INFO::default();
    // The structure and information class are the documented pair.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileBasicInfo,
            std::ptr::from_mut(&mut basic).cast(),
            std::mem::size_of_val(&basic) as u32,
        )
    } == 0
        || basic.ChangeTime <= 0
    {
        return None;
    }

    const TICKS_PER_SECOND: i64 = 10_000_000;
    const UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;
    let ticks = basic.ChangeTime - UNIX_EPOCH_TICKS;
    Some(Timestamp {
        seconds: ticks.div_euclid(TICKS_PER_SECOND),
        nanos: ticks.rem_euclid(TICKS_PER_SECOND) as u32 * 100,
    })
}
