use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_TRAVERSE,
};

#[derive(Clone)]
pub(crate) struct PinnedDirectory {
    path: PathBuf,
    handle: Arc<DirectoryHandle>,
}

struct DirectoryHandle {
    file: File,
    _parent: Option<Arc<Self>>,
}

impl PinnedDirectory {
    pub(crate) fn volume(path: &Path) -> io::Result<(Self, &Path)> {
        let mut parts = path.components();
        let (Some(Component::Prefix(prefix)), Some(Component::RootDir)) =
            (parts.next(), parts.next())
        else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected an absolute Windows path",
            ));
        };
        let mut volume = PathBuf::from(prefix.as_os_str());
        volume.push(r"\");
        Ok((Self::pin(volume, None)?, parts.as_path()))
    }

    fn pin(path: PathBuf, parent: Option<Arc<DirectoryHandle>>) -> io::Result<Self> {
        // Retain the no-follow chain while a pathname must still be used.
        // FILE_TRAVERSE participates in the read sharing check.
        let file = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_TRAVERSE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ)
            .open(&path)?;
        let metadata = file.metadata()?;
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other(
                "Expected a directory without a reparse point",
            ));
        }
        Ok(Self {
            path,
            handle: Arc::new(DirectoryHandle {
                file,
                _parent: parent,
            }),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn file(&self) -> &File {
        &self.handle.file
    }

    pub(crate) fn child(&self, name: &OsStr) -> io::Result<Self> {
        let mut parts = Path::new(name).components();
        if !matches!(parts.next(), Some(Component::Normal(_))) || parts.next().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid Windows directory name",
            ));
        }
        Self::pin(self.path.join(name), Some(Arc::clone(&self.handle)))
    }
}
