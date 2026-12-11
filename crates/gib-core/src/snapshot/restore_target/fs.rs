use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};

pub(super) use platform::{Directory, Fingerprint, Temporary, fingerprint};

impl Directory {
    pub(super) fn root(path: &Path, create: bool) -> io::Result<Self> {
        let mut components = path.components().peekable();
        let mut base = PathBuf::new();
        while matches!(
            components.peek(),
            Some(Component::Prefix(_) | Component::RootDir)
        ) {
            base.push(components.next().expect("inspected component"));
        }
        if !base.has_root() {
            return Err(io::Error::other("Expected an absolute restore directory"));
        }
        let mut directory = Directory::open_root(&base)?;
        for part in components {
            let Component::Normal(name) = part else {
                return Err(io::Error::other("Invalid restore directory"));
            };
            directory = if create {
                directory.ensure_child(name)?.0
            } else {
                directory.open_child(name)?
            };
        }
        Ok(directory)
    }

    pub(super) fn open_relative(&self, path: &Path) -> io::Result<Self> {
        let mut directory = self.try_clone()?;
        for part in path.components() {
            let Component::Normal(name) = part else {
                return Err(io::Error::other("Invalid restore directory"));
            };
            directory = directory.open_child(name)?;
        }
        Ok(directory)
    }

    pub(super) fn ensure_child(&self, name: &OsStr) -> io::Result<(Self, bool)> {
        let created = match self.mkdir(name) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
            Err(error) => return Err(error),
        };
        Ok((self.open_child(name)?, created))
    }

    pub(super) fn verify_location(&self, root_path: &Path, relative: &Path) -> io::Result<()> {
        let current = Self::root(root_path, false)?.open_relative(relative)?;
        if current.id()? == self.id()? {
            Ok(())
        } else {
            Err(changed())
        }
    }
}

pub(super) fn changed() -> io::Error {
    io::Error::other("Restore destination changed during verification")
}

fn temporary_name() -> io::Result<String> {
    let mut random = [0; 16];
    getrandom::fill(&mut random).map_err(io::Error::other)?;
    Ok(format!(".gib-restore-{}", hex::encode(random)))
}

fn wrong_type() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "Restore destination is not a regular file",
    )
}

#[cfg(unix)]
mod platform {
    use super::*;
    use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, Stat};

    pub(in super::super) struct Directory(File);

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(in super::super) struct Fingerprint {
        id: (u64, u64),
        pub length: u64,
        modified: (i64, i64),
        changed: (i64, i64),
        mode: u32,
    }

    impl Directory {
        pub(super) fn open_root(path: &Path) -> io::Result<Self> {
            Self::open(fs::CWD, path)
        }

        pub(super) fn open_child(&self, name: &OsStr) -> io::Result<Self> {
            Self::open(&self.0, name)
        }

        fn open(parent: impl std::os::fd::AsFd, name: impl rustix::path::Arg) -> io::Result<Self> {
            let handle = fs::openat(
                parent,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            Ok(Self(handle.into()))
        }

        pub(super) fn try_clone(&self) -> io::Result<Self> {
            Ok(Self(self.0.try_clone()?))
        }

        pub(in super::super) fn file(&self) -> &File {
            &self.0
        }

        pub(in super::super) fn id(&self) -> io::Result<(u64, u64)> {
            Ok(id(fs::fstat(&self.0)?))
        }

        pub(super) fn mkdir(&self, name: &OsStr) -> io::Result<()> {
            fs::mkdirat(&self.0, name, Mode::from_bits_truncate(0o777)).map_err(Into::into)
        }

        pub(in super::super) fn existing_file(
            &self,
            name: &OsStr,
        ) -> io::Result<Option<Fingerprint>> {
            let stat = match fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(rustix::io::Errno::NOENT) => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            Ok(Some(regular(stat)?))
        }

        pub(in super::super) fn open_file(&self, name: &OsStr) -> io::Result<File> {
            let handle = fs::openat(
                &self.0,
                name,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            Ok(handle.into())
        }

        pub(in super::super) fn link_target(&self, name: &OsStr) -> io::Result<Option<PathBuf>> {
            use std::os::unix::ffi::OsStringExt;
            match fs::readlinkat(&self.0, name, Vec::new()) {
                Ok(path) => Ok(Some(std::ffi::OsString::from_vec(path.into_bytes()).into())),
                Err(rustix::io::Errno::INVAL) => Ok(None),
                Err(error) => Err(error.into()),
            }
        }

        pub(in super::super) fn symlink(
            &self,
            name: &OsStr,
            target: &Path,
            _directory: bool,
        ) -> io::Result<()> {
            fs::symlinkat(target, &self.0, name).map_err(Into::into)
        }
    }

    #[allow(clippy::unnecessary_cast)] // Stat field widths vary by Unix platform.
    fn id(stat: Stat) -> (u64, u64) {
        (stat.st_dev as u64, stat.st_ino as u64)
    }

    #[allow(clippy::unnecessary_cast)] // Stat field widths vary by Unix platform.
    fn regular(stat: Stat) -> io::Result<Fingerprint> {
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(wrong_type());
        }
        Ok(Fingerprint {
            id: id(stat),
            length: stat.st_size as u64,
            modified: (stat.st_mtime as i64, stat.st_mtime_nsec as i64),
            changed: (stat.st_ctime as i64, stat.st_ctime_nsec as i64),
            mode: stat.st_mode as u32,
        })
    }

    pub(in super::super) fn fingerprint(file: &File) -> io::Result<Fingerprint> {
        regular(fs::fstat(file)?)
    }

    pub(in super::super) struct Temporary<'a> {
        parent: &'a Directory,
        name: String,
        file: File,
        remove: bool,
    }

    impl<'a> Temporary<'a> {
        pub(in super::super) fn new(parent: &'a Directory) -> io::Result<Self> {
            loop {
                let name = temporary_name()?;
                match fs::openat(
                    &parent.0,
                    &name,
                    OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
                    Mode::from_bits_truncate(0o600),
                ) {
                    Ok(handle) => {
                        return Ok(Self {
                            parent,
                            name,
                            file: handle.into(),
                            remove: true,
                        });
                    }
                    Err(rustix::io::Errno::EXIST) => continue,
                    Err(error) => return Err(error.into()),
                }
            }
        }

        pub(in super::super) fn file(&self) -> &File {
            &self.file
        }

        pub(in super::super) fn install(
            mut self,
            name: &OsStr,
            expected: Option<Fingerprint>,
        ) -> io::Result<()> {
            let parent = &self.parent.0;
            if self.parent.existing_file(OsStr::new(&self.name))? != Some(fingerprint(&self.file)?)
            {
                return Err(changed());
            }
            if self.parent.existing_file(name)? != expected {
                return Err(changed());
            }
            if expected.is_some() {
                fs::renameat(parent, &self.name, parent, name)?;
                self.remove = false;
                return Ok(());
            }
            #[cfg(any(
                target_os = "linux",
                target_os = "android",
                target_vendor = "apple",
                target_os = "redox"
            ))]
            match fs::renameat_with(parent, &self.name, parent, name, fs::RenameFlags::NOREPLACE) {
                Ok(()) => {
                    self.remove = false;
                    return Ok(());
                }
                Err(
                    rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::NOTSUP,
                ) => {}
                Err(error) => return Err(error.into()),
            }
            fs::linkat(parent, &self.name, parent, name, AtFlags::empty())?;
            Ok(())
        }
    }

    impl Drop for Temporary<'_> {
        fn drop(&mut self) {
            if self.remove
                && let Ok(open) = fingerprint(&self.file)
                && self
                    .parent
                    .existing_file(OsStr::new(&self.name))
                    .is_ok_and(|named| named == Some(open))
            {
                let _ = fs::unlinkat(&self.parent.0, &self.name, AtFlags::empty());
            }
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt, symlink_dir, symlink_file};
    use std::os::windows::io::AsRawHandle;
    use std::sync::Arc;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FileBasicInfo, GetFileInformationByHandle,
        GetFileInformationByHandleEx, MOVEFILE_REPLACE_EXISTING, MoveFileExW,
    };

    #[derive(Clone)]
    pub(in super::super) struct Directory {
        path: PathBuf,
        // Omitting delete sharing pins each component while using its pathname.
        handle: Arc<File>,
        parents: Vec<Arc<File>>,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(in super::super) struct Fingerprint {
        id: (u64, u64),
        pub length: u64,
        modified: i64,
        changed: i64,
        attributes: u32,
    }

    impl Directory {
        pub(super) fn open_root(path: &Path) -> io::Result<Self> {
            Self::open(path.to_owned(), Vec::new())
        }

        pub(super) fn open_child(&self, name: &OsStr) -> io::Result<Self> {
            let mut parents = self.parents.clone();
            parents.push(self.handle.clone());
            Self::open(self.path.join(name), parents)
        }

        fn open(path: PathBuf, parents: Vec<Arc<File>>) -> io::Result<Self> {
            let handle = OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
                .open(&path)?;
            let metadata = handle.metadata()?;
            if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    "Restore destination component is not an ordinary directory",
                ));
            }
            Ok(Self {
                path,
                handle: Arc::new(handle),
                parents,
            })
        }

        pub(super) fn try_clone(&self) -> io::Result<Self> {
            Ok(self.clone())
        }

        pub(in super::super) fn file(&self) -> &File {
            &self.handle
        }

        pub(in super::super) fn id(&self) -> io::Result<(u64, u64)> {
            identity(&self.handle)
        }

        pub(super) fn mkdir(&self, name: &OsStr) -> io::Result<()> {
            fs::create_dir(self.path.join(name))
        }

        pub(in super::super) fn existing_file(
            &self,
            name: &OsStr,
        ) -> io::Result<Option<Fingerprint>> {
            let handle = match OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
                .open(self.path.join(name))
            {
                Ok(handle) => handle,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            };
            Ok(Some(fingerprint(&handle)?))
        }

        pub(in super::super) fn open_file(&self, name: &OsStr) -> io::Result<File> {
            OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(self.path.join(name))
        }

        pub(in super::super) fn link_target(&self, name: &OsStr) -> io::Result<Option<PathBuf>> {
            let path = self.path.join(name);
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.is_symlink() {
                return Ok(Some(fs::read_link(path)?));
            }
            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(io::Error::other(
                    "Unsupported restore destination reparse point",
                ));
            }
            Ok(None)
        }

        pub(in super::super) fn symlink(
            &self,
            name: &OsStr,
            target: &Path,
            directory: bool,
        ) -> io::Result<()> {
            if directory {
                symlink_dir(target, self.path.join(name))
            } else {
                symlink_file(target, self.path.join(name))
            }
        }
    }

    fn identity(file: &File) -> io::Result<(u64, u64)> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: The live handle is borrowed and info is a writable buffer of the required type.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let id = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        if id == 0 {
            return Err(io::Error::other(
                "Restore destination file identity is unavailable",
            ));
        }
        Ok((u64::from(info.dwVolumeSerialNumber), id))
    }

    pub(in super::super) fn fingerprint(file: &File) -> io::Result<Fingerprint> {
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(wrong_type());
        }
        let mut info = FILE_BASIC_INFO::default();
        // SAFETY: The live handle is borrowed and info has the size and layout of FileBasicInfo.
        if unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileBasicInfo,
                (&mut info as *mut FILE_BASIC_INFO).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Fingerprint {
            id: identity(file)?,
            length: metadata.len(),
            modified: info.LastWriteTime,
            changed: info.ChangeTime,
            attributes: info.FileAttributes,
        })
    }

    pub(in super::super) struct Temporary<'a> {
        parent: &'a Directory,
        name: String,
        file: File,
        remove: bool,
    }

    impl<'a> Temporary<'a> {
        pub(in super::super) fn new(parent: &'a Directory) -> io::Result<Self> {
            loop {
                let name = temporary_name()?;
                match File::options()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(parent.path.join(&name))
                {
                    Ok(file) => {
                        return Ok(Self {
                            parent,
                            name,
                            file,
                            remove: true,
                        });
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(error),
                }
            }
        }

        pub(in super::super) fn file(&self) -> &File {
            &self.file
        }

        pub(in super::super) fn install(
            mut self,
            name: &OsStr,
            expected: Option<Fingerprint>,
        ) -> io::Result<()> {
            if self.parent.existing_file(OsStr::new(&self.name))? != Some(fingerprint(&self.file)?)
            {
                return Err(changed());
            }
            let wide = |name: &OsStr| {
                self.parent
                    .path
                    .join(name)
                    .as_os_str()
                    .encode_wide()
                    .chain([0])
                    .collect::<Vec<_>>()
            };
            let source = wide(OsStr::new(&self.name));
            let destination = wide(name);
            if self.parent.existing_file(name)? != expected {
                return Err(changed());
            }
            let flags = if expected.is_some() {
                MOVEFILE_REPLACE_EXISTING
            } else {
                0
            };
            // SAFETY: Both paths are live NUL-terminated UTF-16 buffers.
            // A same-directory move preserves the verified attributes. The move
            // may fail if Windows cannot atomically replace a read-only target.
            if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), flags) } == 0 {
                return Err(io::Error::last_os_error());
            }
            self.remove = false;
            Ok(())
        }
    }

    impl Drop for Temporary<'_> {
        fn drop(&mut self) {
            if self.remove
                && let Ok(open) = fingerprint(&self.file)
                && self
                    .parent
                    .existing_file(OsStr::new(&self.name))
                    .is_ok_and(|named| named == Some(open))
                && let Ok(metadata) = self.file.metadata()
            {
                let mut permissions = metadata.permissions();
                if permissions.readonly() {
                    permissions.set_readonly(false);
                    let _ = self.file.set_permissions(permissions);
                }
                let _ = fs::remove_file(self.parent.path.join(&self.name));
            }
        }
    }
}
